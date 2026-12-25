//! The indexes of every volume, loaded, followed, saved and searched together:
//! what the helper service runs, and the app runs itself when elevated.
//!
//! Each volume gets a thread that loads its saved index (or reads the volume
//! when there is none or it is unusable), follows the journal, saves every
//! [`SAVE_EVERY`] when something changed, and saves once more on shutdown.

use crate::journal::{read, Shared};
use crate::map::MapItem;
use crate::mft::read_volume_sized_until;
use crate::proto::{FolderSize, Item, RecentChange, Scope, VolumeState, VolumeStatus};
use crate::{follow, load, search, FollowEvent, Query, VolumeIndex};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often a changed index is saved.
pub const SAVE_EVERY: Duration = Duration::from_secs(10 * 60);
/// The most bytes of folder names one `Sizes` answer carries (half the
/// response cap): 250,000 folders of 20-character names.
pub const MAX_SIZE_BYTES: usize = crate::proto::MAX_RESPONSE / 2;
/// How often a volume thread looks at the stop flag while idle.
const TICK: Duration = Duration::from_millis(250);

type Notify = Arc<dyn Fn() + Send + Sync>;

/// What a volume's thread asks of the drive; tests put their own here.
trait Drive: Send + Sync {
    /// Reads the volume at `root`; fails once `stop` is set.
    fn read(&self, root: &str, stop: &AtomicBool) -> io::Result<VolumeIndex>;
}

/// The drives Windows has.
struct Ntfs;

impl Drive for Ntfs {
    fn read(&self, root: &str, stop: &AtomicBool) -> io::Result<VolumeIndex> {
        read_volume_sized_until(root, stop)
    }
}

struct Volume {
    root: String,
    /// Where it is saved; `None` keeps it in memory only.
    file: Option<PathBuf>,
    /// `None` until loaded or read.
    index: RwLock<Option<Shared>>,
    status: Mutex<(VolumeState, String)>,
}

impl Volume {
    fn new(root: String, file: Option<PathBuf>) -> Self {
        Self {
            root,
            file,
            index: RwLock::new(None),
            status: Mutex::new((VolumeState::Loading, String::new())),
        }
    }

    fn set(&self, state: VolumeState, detail: impl Into<String>, notify: &Notify) {
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = (state, detail.into());
        notify();
    }

    fn index(&self) -> Option<Shared> {
        self.index
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Several volumes' indexes. Dropping it stops following and saves.
pub struct Engine {
    volumes: Vec<Arc<Volume>>,
    stop: Arc<AtomicBool>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Engine {
    /// Starts indexing `roots` (`C:\`), keeping the files in `dir` (created if
    /// missing; `None` keeps everything in memory). `notify` runs whenever a
    /// volume's status changes.
    pub fn start(
        dir: Option<&Path>,
        roots: Vec<String>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::start_on(Arc::new(Ntfs), dir, roots, Arc::new(notify))
    }

    fn start_on(
        drive: Arc<dyn Drive>,
        dir: Option<&Path>,
        roots: Vec<String>,
        notify: Notify,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut volumes = Vec::new();
        let mut threads = Vec::new();
        for root in roots {
            let file = dir.map(|d| crate::index_file(d, &root));
            let volume = Arc::new(Volume::new(root, file));
            let (v, s, n) = (Arc::clone(&volume), Arc::clone(&stop), Arc::clone(&notify));
            let d = Arc::clone(&drive);
            let spawned = std::thread::Builder::new()
                .name("crowbar-volume".into())
                .spawn(move || run_volume(&v, &*d, &s, &n));
            match spawned {
                Ok(handle) => threads.push(handle),
                Err(e) => volume.set(VolumeState::Stopped, e.to_string(), &notify),
            }
            volumes.push(volume);
        }
        Self {
            volumes,
            stop,
            threads: Mutex::new(threads),
        }
    }

    /// Indexes that are already built, not followed or saved (tests, tools).
    pub fn with_indexes(indexes: Vec<VolumeIndex>) -> Self {
        let volumes = indexes
            .into_iter()
            .map(|ix| {
                let volume = Volume::new(ix.root().to_owned(), None);
                *volume.status.lock().unwrap_or_else(PoisonError::into_inner) =
                    (VolumeState::Ready, String::new());
                *volume.index.write().unwrap_or_else(PoisonError::into_inner) =
                    Some(Arc::new(RwLock::new(ix)));
                Arc::new(volume)
            })
            .collect();
        Self {
            volumes,
            stop: Arc::new(AtomicBool::new(false)),
            threads: Mutex::new(Vec::new()),
        }
    }

    pub fn status(&self) -> Vec<VolumeStatus> {
        self.volumes
            .iter()
            .map(|v| {
                let (state, detail) = v
                    .status
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let (records, memory) = v.index().map_or((0, 0), |ix| {
                    let ix = read(&ix);
                    (ix.len() as u64, ix.memory_bytes() as u64)
                });
                VolumeStatus {
                    root: v.root.clone(),
                    state,
                    records,
                    memory,
                    detail,
                }
            })
            .collect()
    }

    /// Searches every loaded volume (or the scope's), merging by rank:
    /// `Ok(None)` if `cancel` was set meanwhile, `Err` with a message for the
    /// user if the scope cannot be searched.
    pub fn search(
        &self,
        query: &Query,
        scope: Option<Scope>,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Option<(u64, Vec<Item>)>, String> {
        let mut total = 0u64;
        let mut items = Vec::new();
        let (mut searched, mut sizeless) = (false, false);
        for volume in &self.volumes {
            let drive = volume.root.as_bytes().first().map(u8::to_ascii_uppercase);
            if scope.is_some_and(|s| Some(s.drive.to_ascii_uppercase()) != drive) {
                continue;
            }
            let Some(index) = volume.index() else {
                continue;
            };
            let ix = read(&index);
            if query.filter().size.is_some() && !ix.has_sizes() {
                sizeless = true;
                continue;
            }
            let slot = match scope {
                None => None,
                Some(s) => Some(
                    ix.slot_of(s.frn)
                        .ok_or("That folder is not in the index (yet).")?,
                ),
            };
            let Some(hits) = search(&ix, query, slot, limit, cancel) else {
                return Ok(None);
            };
            searched = true;
            total += hits.total as u64;
            items.extend(hits.hits.into_iter().filter_map(|hit| {
                Some(Item {
                    rank: hit.rank,
                    attributes: ix.attributes(hit.slot)?,
                    path: ix.path_wtf8(hit.slot)?,
                })
            }));
        }
        if sizeless && !searched {
            return Err("There are no file sizes in the index yet.".into());
        }
        if let (Some(s), false) = (scope, searched) {
            return Err(format!("Drive {}: is not indexed.", s.drive as char));
        }
        items.sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| a.path.cmp(&b.path)));
        items.truncate(limit);
        Ok(Some((total, items)))
    }

    /// Drive `drive`'s index once it knows sizes, or a message for the user.
    fn sized_index(&self, drive: u8) -> Result<Shared, String> {
        let drive = drive.to_ascii_uppercase();
        let volume = self
            .volumes
            .iter()
            .find(|v| v.root.as_bytes().first().map(u8::to_ascii_uppercase) == Some(drive))
            .ok_or_else(|| format!("Drive {}: is not indexed.", drive as char))?;
        let index = volume
            .index()
            .ok_or_else(|| format!("Drive {}: is still being read.", drive as char))?;
        if !read(&index).has_sizes() {
            return Err(format!("Drive {}: has no sizes yet.", drive as char));
        }
        Ok(index)
    }

    /// The largest files and folders below `folder` ([`crate::map`]), or a
    /// message for the user saying why there is no map.
    pub fn size_map(&self, folder: Scope, limit: usize) -> Result<Vec<MapItem>, String> {
        let index = self.sized_index(folder.drive)?;
        let ix = read(&index);
        let slot = ix
            .slot_of(folder.frn)
            .ok_or("That folder is not in the index (yet).")?;
        Ok(ix.size_map(slot, limit))
    }

    /// The total size of `folder` and of each folder in it, or a message for
    /// the user saying why there is none. At most [`MAX_SIZE_BYTES`] of names.
    pub fn folder_sizes(&self, folder: Scope) -> Result<(u64, Vec<FolderSize>), String> {
        let index = self.sized_index(folder.drive)?;
        let ix = read(&index);
        let slot = ix
            .slot_of(folder.frn)
            .ok_or("That folder is not in the index (yet).")?;
        let total = ix.size(slot).unwrap_or(0);
        let children = ix.child_folders(slot);
        let badges = ix.marks_in(&children, crate::Badge::of_name);
        let mut bytes = 0;
        let folders = children
            .into_iter()
            .filter_map(|s| {
                Some(FolderSize {
                    name: ix.name(s)?.to_vec(),
                    size: ix.size(s)?,
                    badge: badges.get(&s).copied(),
                })
            })
            .take_while(|f| {
                bytes += 13 + f.name.len();
                bytes <= MAX_SIZE_BYTES
            })
            .collect();
        Ok((total, folders))
    }

    /// Files changed lately on every indexed drive, newest first, at most
    /// `limit` (and [`MAX_RECENT`]). What people do not mean by "recent
    /// changes" is left out: see [`noise`].
    pub fn recent_changes(&self, limit: usize) -> Vec<RecentChange> {
        let limit = limit.min(MAX_RECENT);
        let mut all = Vec::new();
        for volume in &self.volumes {
            let Some(index) = volume.index() else {
                continue;
            };
            let ix = read(&index);
            let found = ix
                .recent()
                .filter(|&(slot, _)| !ix.under_hidden(slot))
                .filter_map(|(slot, time)| Some((ix.path_wtf8(slot)?, time)))
                .filter(|(path, _)| !noise(path))
                .take(limit)
                .map(|(path, time)| RecentChange { path, time });
            all.extend(found);
        }
        all.sort_by_key(|c| std::cmp::Reverse(c.time));
        all.truncate(limit);
        all
    }

    /// Stops following and saves every changed index, waiting for that. A
    /// drive that is still being read is given up and not saved.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let threads =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(PoisonError::into_inner));
        for t in threads {
            let _ = t.join();
        }
    }
}

/// Most changes [`Engine::recent_changes`] answers.
pub const MAX_RECENT: usize = 64;

/// Changes the system and programs make all the time, which would hide the
/// user's own: Windows and the program folders, folders whose names start
/// with a dot (`.git`, `.vscode`: programs' data), build output, logs,
/// temporary and lock files. (Hidden folders such as AppData
/// are left out by the caller.) `path` is WTF-8 with `\` separators.
pub fn noise(path: &[u8]) -> bool {
    const TOP: [&[u8]; 12] = [
        b"windows",
        b"program files",
        b"program files (x86)",
        b"programdata",
        b"$recycle.bin",
        b"system volume information",
        b"recovery",
        b"perflogs",
        b"msocache",
        b"intel",
        b"nvidia",
        b"amd",
    ];
    const ANYWHERE: [&[u8]; 5] = [
        b"node_modules",
        b"target",
        b"obj",
        b"__pycache__",
        b"appdata",
    ];
    const ENDINGS: [&[u8]; 12] = [
        b".tmp",
        b".temp",
        b".log",
        b".etl",
        b".lock",
        b".pf",
        b".db-journal",
        b".db-wal",
        b".db-shm",
        b".ldb",
        b".crdownload",
        b".partial",
    ];
    let lower = path.to_ascii_lowercase();
    let parts: Vec<&[u8]> = lower
        .split(|&b| b == b'\\')
        .filter(|p| !p.is_empty())
        .collect();
    let Some((name, folders)) = parts.split_last() else {
        return true;
    };
    // parts[0] is the drive ("c:").
    if folders.get(1).is_some_and(|top| TOP.contains(top)) {
        return true;
    }
    if folders
        .iter()
        .skip(1)
        .any(|f| f.starts_with(b".") || ANYWHERE.contains(f))
    {
        return true;
    }
    name.starts_with(b"~") || ENDINGS.iter().any(|e| name.ends_with(e))
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_volume(volume: &Volume, drive: &dyn Drive, stop: &AtomicBool, notify: &Notify) {
    let start = Instant::now();
    let (index, how) = match volume.file.as_deref().map(load) {
        Some(Ok(ix)) if ix.root().eq_ignore_ascii_case(&volume.root) => (ix, "loaded"),
        loaded => {
            if let Some(Err(e)) = &loaded {
                if e.kind() != io::ErrorKind::NotFound {
                    volume.set(
                        VolumeState::Loading,
                        format!("reading the drive ({e})"),
                        notify,
                    );
                }
            }
            match drive.read(&volume.root, stop) {
                Ok(ix) => (ix, "read"),
                // Not all of it: nothing to keep or to save.
                Err(_) if stop.load(Ordering::Relaxed) => return,
                Err(e) => return volume.set(VolumeState::Stopped, e.to_string(), notify),
            }
        }
    };
    let opened = format!("{how} in {:.1} s", start.elapsed().as_secs_f64());
    let notify_follow = Arc::clone(notify);
    let follower = match follow(index, move || notify_follow()) {
        Ok(f) => f,
        Err(e) => return volume.set(VolumeState::Stopped, e.to_string(), notify),
    };
    let shared = Arc::clone(follower.index());
    *volume.index.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&shared));
    volume.set(
        VolumeState::Loading,
        format!("{opened}, catching up"),
        notify,
    );
    // A fresh read is saved at once, so the next start loads it.
    let mut dirty = how == "read";
    let mut last_save = Instant::now() - SAVE_EVERY;
    let mut following = true;
    while !stop.load(Ordering::Relaxed) {
        if dirty && last_save.elapsed() >= SAVE_EVERY {
            save(volume, &shared);
            (dirty, last_save) = (false, Instant::now());
        }
        if !following {
            std::thread::sleep(TICK);
            continue;
        }
        match follower.events().recv_timeout(TICK) {
            Ok(FollowEvent::CaughtUp { took, .. }) => {
                let detail = format!("{opened}, caught up in {} ms", took.as_millis());
                volume.set(VolumeState::Ready, detail, notify);
            }
            Ok(FollowEvent::Applied { .. }) => dirty = true,
            Ok(FollowEvent::Rebuilding(why)) => volume.set(VolumeState::Rebuilding, why, notify),
            Ok(FollowEvent::Rebuilt { took }) => {
                dirty = true;
                let detail = format!("read again in {:.1} s, catching up", took.as_secs_f64());
                volume.set(VolumeState::Loading, detail, notify);
            }
            Ok(FollowEvent::Stopped(e)) => {
                following = false;
                volume.set(
                    VolumeState::Stopped,
                    format!("not following changes: {e}"),
                    notify,
                );
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => following = false,
        }
    }
    if dirty {
        save(volume, &shared);
    }
}

fn save(volume: &Volume, index: &Shared) {
    let Some(file) = &volume.file else { return };
    let saved = read(index).to_saved();
    let result = saved.and_then(|s| {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::persist::write_saved(&s, file)
    });
    if let Err(e) = result {
        // Keep following; the next save tries again. The status says why.
        let mut status = volume.status.lock().unwrap_or_else(PoisonError::into_inner);
        status.1 = format!("{} (could not save: {e})", status.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Builder, JournalPos};

    fn volume(root: &str, names: &[(u64, u64, u32, &str)]) -> VolumeIndex {
        let mut b = Builder::new(root);
        for &(frn, parent, attrs, name) in names {
            b.add(frn, parent, attrs, name.encode_utf16()).unwrap();
        }
        b.finish(JournalPos::default())
    }

    fn engine() -> Engine {
        let f = |r: u64| 1 << 48 | r;
        let root = 5 | 5 << 48;
        Engine::with_indexes(vec![
            volume(
                r"C:\",
                &[
                    (f(20), root, 0x10, "Docs"),
                    (f(21), f(20), 0x20, "notes.txt"),
                    (f(22), root, 0, "note"),
                ],
            ),
            volume(
                r"D:\",
                &[(f(20), root, 0, "keynote.txt"), (f(21), root, 0, "x")],
            ),
        ])
    }

    fn paths(items: &[Item]) -> Vec<String> {
        items
            .iter()
            .map(|i| String::from_utf8(i.path.clone()).unwrap())
            .collect()
    }

    #[test]
    fn noise_is_left_out_of_recent_changes() {
        for path in [
            r"C:\Windows\System32\x.dll",
            r"C:\Program Files\App\app.exe",
            r"C:\ProgramData\x.db",
            r"E:\project\crowbar\target\release\crowbar.exe",
            r"E:\project\site\node_modules\a\index.js",
            r"E:\project\.git\index",
            r"C:\Users\me\.claude\projects\a.jsonl",
            r"C:\Users\me\AppData\Local\x.dat",
            r"C:\Users\me\Documents\~$report.docx",
            r"C:\Users\me\Documents\server.log",
            r"C:\Users\me\Downloads\film.mkv.crdownload",
        ] {
            assert!(noise(path.as_bytes()), "{path}");
        }
        for path in [
            r"C:\Users\me\Documents\report.docx",
            r"E:\project\crowbar\src\main.rs",
            r"C:\Users\me\Downloads\windows.iso",
            r"D:\Targets\list.txt",
        ] {
            assert!(!noise(path.as_bytes()), "{path}");
        }
    }

    #[test]
    fn recent_changes_merge_every_drive_newest_first() {
        const CREATE_CLOSE: u32 = 0x100 | 0x8000_0000;
        let f = |r: u64| 1 << 48 | r;
        let root = 5 | 5 << 48;
        let change =
            |ix: &mut VolumeIndex, time: i64, frn: u64, parent: u64, attrs: u32, name: &str| {
                let buf = crate::record::build::v2(frn, parent, time, CREATE_CLOSE, attrs, name);
                let record = crate::record::Records::new(&buf).next().unwrap().unwrap();
                ix.apply(&record).unwrap();
            };
        let mut c = volume(
            r"C:\",
            &[(f(20), root, 0x10, "Docs"), (f(21), root, 0x12, "Hidden")],
        );
        change(&mut c, 30, f(40), f(20), 0x20, "c.txt");
        change(&mut c, 10, f(41), f(20), 0x20, "a.txt");
        change(&mut c, 50, f(42), f(21), 0x20, "secret.txt");
        change(&mut c, 60, f(43), f(20), 0x20, "build.log");
        let mut d = volume(r"D:\", &[]);
        change(&mut d, 20, f(40), root, 0x20, "b.txt");
        let engine = Engine::with_indexes(vec![c, d]);
        let got: Vec<(String, i64)> = engine
            .recent_changes(10)
            .into_iter()
            .map(|r| (String::from_utf8(r.path).unwrap(), r.time))
            .collect();
        let want = [
            (r"C:\Docs\c.txt", 30),
            (r"D:\b.txt", 20),
            (r"C:\Docs\a.txt", 10),
        ];
        let want: Vec<(String, i64)> = want.iter().map(|&(p, t)| (p.to_owned(), t)).collect();
        assert_eq!(got, want);
        assert_eq!(engine.recent_changes(1).len(), 1);
    }

    #[test]
    fn all_drives_merge_by_rank() {
        let e = engine();
        let (total, items) = e
            .search(&Query::parse("note"), None, 10, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(
            paths(&items),
            [r"C:\note", r"C:\Docs\notes.txt", r"D:\keynote.txt"]
        );
        assert_eq!(items[1].attributes, 0x20);
        let (total, items) = e
            .search(&Query::parse("note"), None, 2, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!((total, items.len()), (3, 2));
    }

    #[test]
    fn a_scope_searches_one_drive_below_one_folder() {
        let e = engine();
        let docs = Scope {
            drive: b'c',
            frn: 1 << 48 | 20,
        };
        let (total, items) = e
            .search(
                &Query::parse("note"),
                Some(docs),
                10,
                &AtomicBool::new(false),
            )
            .unwrap()
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(paths(&items), [r"C:\Docs\notes.txt"]);
        let missing = Scope {
            drive: b'C',
            frn: 1 << 48 | 99,
        };
        assert!(e
            .search(
                &Query::parse("note"),
                Some(missing),
                10,
                &AtomicBool::new(false)
            )
            .is_err());
        let other = Scope {
            drive: b'Q',
            frn: 1 << 48 | 20,
        };
        let err = e
            .search(
                &Query::parse("note"),
                Some(other),
                10,
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(err.contains("Q:"), "{err}");
    }

    #[test]
    fn subfolders_get_the_badge_of_what_they_hold() {
        let f = |r: u64| 1 << 48 | r;
        let root = 5 | 5 << 48;
        let mut ix = volume(
            r"C:\",
            &[
                (f(20), root, 0x10, "code"),
                (f(30), f(20), 0x10, "crowbar"),
                (f(31), f(30), 0x20, "Cargo.toml"),
                (f(32), f(30), 0x12, ".git"),
                (f(40), f(20), 0x10, "game"),
                (f(41), f(40), 0x20, "Game.sln"),
                (f(42), f(40), 0x10, "ProjectSettings"),
                (f(50), f(20), 0x10, "notes"),
                (f(51), f(50), 0x20, "todo.txt"),
                // Deeper down does not count, nor the open folder's own names.
                (f(60), f(20), 0x10, "deep"),
                (f(61), f(60), 0x10, "inner"),
                (f(62), f(61), 0x20, "package.json"),
                (f(70), f(20), 0x20, "go.mod"),
            ],
        );
        ix.set_file_sizes(|_| Some(1));
        let engine = Engine::with_indexes(vec![ix]);
        let code = Scope {
            drive: b'C',
            frn: f(20),
        };
        let (_, folders) = engine.folder_sizes(code).unwrap();
        let mut got: Vec<(String, Option<crate::Badge>)> = folders
            .into_iter()
            .map(|f| (String::from_utf8(f.name).unwrap(), f.badge))
            .collect();
        got.sort();
        assert_eq!(
            got,
            [
                ("crowbar".to_owned(), Some(crate::Badge::Rust)),
                ("deep".to_owned(), None),
                ("game".to_owned(), Some(crate::Badge::Unity)),
                ("notes".to_owned(), None),
            ]
        );
    }

    #[test]
    fn cancel_and_status() {
        let e = engine();
        assert_eq!(
            e.search(&Query::parse("note"), None, 10, &AtomicBool::new(true)),
            Ok(None)
        );
        let status = e.status();
        assert_eq!(status.len(), 2);
        assert_eq!(status[0].root, r"C:\");
        assert_eq!(
            (status[0].state, status[0].records),
            (VolumeState::Ready, 3)
        );
        assert!(status[1].memory > 0);
    }

    /// A new folder of its own, deleted on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("crowbar-engine-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn shutdown_gives_up_a_read_and_saves_nothing_of_it() {
        /// Reads until told to stop, saying once that it began.
        struct Slow(crossbeam_channel::Sender<()>);
        impl Drive for Slow {
            fn read(&self, _root: &str, stop: &AtomicBool) -> io::Result<VolumeIndex> {
                self.0.send(()).unwrap();
                let begun = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    assert!(begun.elapsed() < Duration::from_secs(60), "never stopped");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(crate::mft::stopped())
            }
        }
        let dir = Temp::new("stop");
        let (tx, begun) = crossbeam_channel::unbounded();
        let e = Engine::start_on(
            Arc::new(Slow(tx)),
            Some(&dir.0),
            vec![r"C:\".into()],
            Arc::new(|| {}),
        );
        begun.recv().unwrap();
        e.shutdown();
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
        // Not an error to report.
        assert_eq!(e.status()[0].state, VolumeState::Loading);
    }

    #[test]
    #[cfg(not(windows))]
    fn without_windows_a_volume_stops_with_the_reason() {
        let e = Engine::start(None, vec![r"C:\".into()], || {});
        let deadline = Instant::now() + Duration::from_secs(5);
        while e.status()[0].state == VolumeState::Loading {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(e.status()[0].state, VolumeState::Stopped);
    }
}
