//! What the app keeps between runs (the tabs, the settings): read on a
//! thread while the window opens ([`Load`]), written on a thread of its own,
//! the newest state only, as it changes ([`Saver`]). Each kept thing is a
//! small text file in `%LOCALAPPDATA%\Crowbar Explorer`, written through a
//! temporary file and a rename, so a crash leaves the old file or the new.

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Changes this close together are written once.
const SETTLE: Duration = Duration::from_millis(500);
/// How long closing the app waits for the last write.
const LAST_WRITE: Duration = Duration::from_secs(1);

/// A thing kept in a text file.
pub trait Kept: Clone + PartialEq + Send + 'static {
    /// Its file's name, and the name of its threads.
    const NAME: &'static str;
    /// The file's text.
    fn format(&self) -> String;
    /// What `text` holds; none if it is not ours or holds nothing usable.
    fn parse(text: &str) -> Option<Self>;
}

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
    loaded: Receiver<Option<T>>,
}

impl<T: Kept> Load<T> {
    /// Starts reading `file` on a thread. Call it first thing, so the read
    /// overlaps opening the window.
    pub fn spawn(file: PathBuf) -> Load<T> {
        let (send, loaded) = crossbeam_channel::bounded(1);
        let _ = std::thread::Builder::new()
            .name(format!("crowbar-{}-read", T::NAME))
            .spawn(move || {
                let _ = send.send(read::<T>(&file));
            });
        Load { loaded }
    }

    /// What was read, waiting at most `wait`; none if the file is missing,
    /// not ours, empty, or not read in time.
    pub fn take(self, wait: Duration) -> Option<T> {
        self.loaded.recv_timeout(wait).ok().flatten()
    }
}

/// Writes a kept thing as it changes, on a thread.
pub struct Saver<T> {
    write: Option<Sender<T>>,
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
        let (write, writes) = crossbeam_channel::unbounded::<T>();
        let (done_tx, done) = crossbeam_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name(format!("crowbar-{}-write", T::NAME))
            .spawn(move || {
                while let Ok(mut kept) = writes.recv() {
                    // Let a burst of changes (a few tabs opened) settle.
                    loop {
                        match writes.recv_timeout(SETTLE) {
                            Ok(newer) => kept = newer,
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    if let Err(e) = write_file(&file, &kept.format()) {
                        eprintln!("{}: {}: {e}", T::NAME, file.display());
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
            let _ = write.send(kept.clone());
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

// On a "crowbar-*-read" thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn read<T: Kept>(file: &Path) -> Option<T> {
    T::parse(&std::fs::read_to_string(file).ok()?)
}

// On a "crowbar-*-write" thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn write_file(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut temp = file.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let mut f = std::fs::File::create(&temp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&temp, file)
}
