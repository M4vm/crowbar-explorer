//! What the app keeps between runs (the tabs, the settings): read on a
//! thread while the window opens ([`Load`]), written on a thread of its own,
//! the newest state only, as it changes ([`Saver`]). Each kept thing is a
//! small text file in `%LOCALAPPDATA%\Crowbar Explorer`, written through a
//! temporary file and a rename, so a crash leaves the old file or the new.
//!
//! Several windows (processes) keep the same files. Each write goes through
//! [`update`]: under a lock, what this window changed is put into what the
//! file holds by then. A file that is there but cannot be read is left alone.

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Changes this close together are written once.
const SETTLE: Duration = Duration::from_millis(500);
/// How long closing the app waits for the last write.
const LAST_WRITE: Duration = Duration::from_secs(1);
/// How long a write waits for another window's.
const LOCK_WAIT: Duration = Duration::from_millis(500);

/// A thing kept in a text file.
pub trait Kept: Clone + PartialEq + Send + 'static {
    /// Its file's name, and the name of its threads.
    const NAME: &'static str;
    /// The file's text.
    fn format(&self) -> String;
    /// What `text` holds; none if it is not ours or holds nothing usable.
    fn parse(text: &str) -> Option<Self>;
    /// The text to write when the file holds `file` by now, and this window
    /// went from `base` (none: not known) to this state. The newest whole
    /// state wins unless a kept thing can do better.
    fn merged(&self, base: Option<&Self>, file: &str) -> String {
        let _ = (base, file);
        self.format()
    }
}

/// A kept file is there, but could not be read (in time): nothing may be
/// written over it as if it were empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unread;

/// Where `name` is kept; none without a folder for it.
pub fn file_of(name: &str) -> Option<PathBuf> {
    data_dir().map(|d| d.join(format!("{name}.txt")))
}

/// The user's own folder for Crowbar: `%LOCALAPPDATA%\Crowbar Explorer` on
/// Windows; elsewhere `$XDG_DATA_HOME/crowbar-explorer`, or
/// `~/.local/share/crowbar-explorer`.
pub fn data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Crowbar Explorer"))
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
            })?;
        Some(base.join("crowbar-explorer"))
    }
}

/// A file being read.
pub struct Load<T> {
    loaded: Receiver<io::Result<Option<T>>>,
}

impl<T: Kept> Load<T> {
    /// Starts reading `file` on a thread. Call it first thing, so the read
    /// overlaps opening the window.
    pub fn spawn(file: PathBuf) -> Load<T> {
        let (send, loaded) = crossbeam_channel::bounded(1);
        let _ = std::thread::Builder::new()
            .name(format!("crowbar-{}-read", T::NAME))
            .spawn(move || {
                let _ = send.send(read(&file).map(|text| T::parse(&text?)));
            });
        Load { loaded }
    }

    /// What was read, waiting at most `wait`; none if the file is missing,
    /// not ours or empty.
    pub fn take(self, wait: Duration) -> Result<Option<T>, Unread> {
        match self.loaded.recv_timeout(wait) {
            Ok(Ok(kept)) => Ok(kept),
            Ok(Err(_)) | Err(_) => Err(Unread),
        }
    }
}

/// Writes a kept thing as it changes, on a thread.
pub struct Saver<T> {
    /// The state before a change, and after it.
    write: Option<Sender<(Option<T>, T)>>,
    done: Option<Receiver<()>>,
    last: Option<T>,
}

impl<T: Kept> Saver<T> {
    /// Writes to `file` (none: nothing is kept).
    pub fn start(file: Option<PathBuf>) -> Saver<T> {
        let off = Saver {
            write: None,
            done: None,
            last: None,
        };
        let Some(file) = file else {
            return off;
        };
        let (write, writes) = crossbeam_channel::unbounded::<(Option<T>, T)>();
        let (done_tx, done) = crossbeam_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name(format!("crowbar-{}-write", T::NAME))
            .spawn(move || {
                // The state before the changes a failed write still owes.
                let mut owed: Option<Option<T>> = None;
                while let Ok((before, mut kept)) = writes.recv() {
                    let base = owed.take().unwrap_or(before);
                    // Let a burst of changes (a few tabs opened) settle.
                    loop {
                        match writes.recv_timeout(SETTLE) {
                            Ok((_, newer)) => kept = newer,
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    let written = update(&file, |text| match text {
                        Some(text) => kept.merged(base.as_ref(), text),
                        None => kept.format(),
                    });
                    if let Err(e) = written {
                        eprintln!("{}: {}: {e}", T::NAME, file.display());
                        owed = Some(base);
                    }
                }
                let _ = done_tx.send(());
            });
        match spawned {
            Ok(_) => Saver {
                write: Some(write),
                done: Some(done),
                last: None,
            },
            Err(_) => off,
        }
    }

    /// Whether anything is kept (a file, and a thread writing it).
    pub fn is_on(&self) -> bool {
        self.write.is_some()
    }

    /// The state as it was read: not written again until it changes.
    pub fn known(&mut self, kept: T) {
        self.last = Some(kept);
    }

    /// What was kept last.
    pub fn last(&self) -> Option<&T> {
        self.last.as_ref()
    }

    /// Keeps `kept` unless it is what was kept last.
    pub fn save(&mut self, kept: T) {
        if self.last.as_ref() == Some(&kept) {
            return;
        }
        if let Some(write) = &self.write {
            let _ = write.send((self.last.clone(), kept.clone()));
        }
        self.last = Some(kept);
    }

    /// Closing: writes the last change now and waits (at most a second)
    /// for it. Nothing is kept after this.
    pub fn finish(&mut self) {
        self.write = None;
        if let Some(done) = self.done.take() {
            let _ = done.recv_timeout(LAST_WRITE);
        }
    }
}

impl<T> Drop for Saver<T> {
    fn drop(&mut self) {
        self.write = None;
        if let Some(done) = self.done.take() {
            let _ = done.recv_timeout(LAST_WRITE);
        }
    }
}

/// The file's text; none if there is no file. Anything that is not text is
/// replaced: the line it is on is then skipped, not the file.
// On a reading or writing thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
pub fn read(file: &Path) -> io::Result<Option<String>> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Gives `change` the file's text (none: there is no file) and writes what
/// it returns, with no other window's write in between. If the file cannot
/// be read, nothing is written.
pub fn update(file: &Path, change: impl FnOnce(Option<&str>) -> String) -> io::Result<()> {
    update_within(file, LOCK_WAIT, change)
}

/// [`update`], waiting at most `wait` for another window's write.
// On a writing thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn update_within(
    file: &Path,
    wait: Duration,
    change: impl FnOnce(Option<&str>) -> String,
) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _lock = lock(file, wait);
    let old = read(file)?;
    let new = change(old.as_deref());
    if old.as_ref() == Some(&new) {
        return Ok(());
    }
    // A name of its own: another window's, or another write's, is not torn.
    static WRITES: AtomicU32 = AtomicU32::new(0);
    let temp = beside(
        file,
        &format!(
            ".{}-{}.tmp",
            std::process::id(),
            WRITES.fetch_add(1, Ordering::Relaxed)
        ),
    );
    let written = write_synced(&temp, &new).and_then(|()| std::fs::rename(&temp, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

#[allow(clippy::disallowed_methods)] // For `update` only.
fn write_synced(file: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(file)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// Keeps other windows from writing `file` while the result lives; the
/// system lets go of it however we end. None where files cannot be locked,
/// or when another window hangs: writing then beats losing the change.
#[allow(clippy::disallowed_methods)] // For `update` only.
fn lock(file: &Path, wait: Duration) -> Option<std::fs::File> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(beside(file, ".lock"))
        .ok()?;
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Some(lock),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < wait => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

/// `file` with `end` after its whole name.
fn beside(file: &Path, end: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(end);
    PathBuf::from(name)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Files in a temporary folder of its own.
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-keep-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_at_once_lose_nothing_and_leave_nothing_behind() {
        let dir = folder("many");
        let file = dir.join("list.txt");
        // Eight writers at a slow disk wait for each other longer than two
        // windows do.
        let wait = Duration::from_secs(60);
        std::thread::scope(|s| {
            for n in 0..8 {
                let file = &file;
                s.spawn(move || {
                    for i in 0..5 {
                        update_within(file, wait, |old| format!("{}{n}.{i}\n", old.unwrap_or("")))
                            .unwrap();
                    }
                });
            }
        });
        let text = read(&file).unwrap().unwrap();
        assert_eq!(text.lines().count(), 40, "{text}");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = folder("unread");
        let file = dir.join("settings.txt");
        std::fs::write(&file, "crowbar-settings 1\ntheme\tdark\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway.
        if std::fs::read(&file).is_err() {
            let load = Load::<crate::settings::Settings>::spawn(file.clone());
            assert_eq!(load.take(Duration::from_secs(5)), Err(Unread));
            assert!(update(&file, |_| "lost".into()).is_err());
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let text = read(&file).unwrap().unwrap();
        assert!(text.contains("dark"), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
