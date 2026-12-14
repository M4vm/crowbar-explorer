//! The indexes of every volume, loaded, followed, saved and searched together:
//! what the helper service runs, and the app runs itself when elevated.
//!
//! Each volume gets a thread that loads its saved index (or reads the volume
//! when there is none or it is unusable), follows the journal, saves every
//! [`SAVE_EVERY`] when something changed, and saves once more on shutdown.

use crate::journal::{read, Shared};
use crate::proto::{FolderSize, Item, Scope, VolumeState, VolumeStatus};
use crate::{follow, load, read_volume_sized, search, FollowEvent, Query, VolumeIndex};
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
        let notify: Notify = Arc::new(notify);
        let stop = Arc::new(AtomicBool::new(false));
        let mut volumes = Vec::new();
        let mut threads = Vec::new();
        for root in roots {
            let file = dir.map(|d| crate::index_file(d, &root));
            let volume = Arc::new(Volume::new(root, file));
            let (v, s, n) = (Arc::clone(&volume), Arc::clone(&stop), Arc::clone(&notify));
            let spawned = std::thread::Builder::new()
                .name("crowbar-volume".into())
                .spawn(move || run_volume(&v, &s, &n));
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
        text: &str,
        scope: Option<Scope>,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Option<(u64, Vec<Item>)>, String> {
        let query = Query::parse(text);
        let mut total = 0u64;
        let mut items = Vec::new();
        let mut searched = false;
        for volume in &self.volumes {
            let drive = volume.root.as_bytes().first().map(u8::to_ascii_uppercase);
            if scope.is_some_and(|s| Some(s.drive.to_ascii_uppercase()) != drive) {
                continue;
            }
            let Some(index) = volume.index() else {
                continue;
            };
            let ix = read(&index);
            let slot = match scope {
                None => None,
                Some(s) => Some(
                    ix.slot_of(s.frn)
                        .ok_or("That folder is not in the index (yet).")?,
                ),
            };
            let Some(hits) = search(&ix, &query, slot, limit, cancel) else {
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
        if let (Some(s), false) = (scope, searched) {
            return Err(format!("Drive {}: is not indexed.", s.drive as char));
        }
        items.sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| a.path.cmp(&b.path)));
        items.truncate(limit);
        Ok(Some((total, items)))
    }

    /// The total size of `folder` and of each folder in it, or a message for
    /// the user saying why there is none. At most [`MAX_SIZE_BYTES`] of names.
    pub fn folder_sizes(&self, folder: Scope) -> Result<(u64, Vec<FolderSize>), String> {
        let drive = folder.drive.to_ascii_uppercase();
        let volume = self
            .volumes
            .iter()
            .find(|v| v.root.as_bytes().first().map(u8::to_ascii_uppercase) == Some(drive))
            .ok_or_else(|| format!("Drive {}: is not indexed.", drive as char))?;
        let index = volume
            .index()
            .ok_or_else(|| format!("Drive {}: is still being read.", drive as char))?;
        let ix = read(&index);
        if !ix.has_sizes() {
            return Err(format!("Drive {}: has no sizes yet.", drive as char));
        }
        let slot = ix
            .slot_of(folder.frn)
            .ok_or("That folder is not in the index (yet).")?;
        let total = ix.size(slot).unwrap_or(0);
        let mut bytes = 0;
        let folders = ix
            .child_folders(slot)
            .into_iter()
            .filter_map(|s| {
                Some(FolderSize {
                    name: ix.name(s)?.to_vec(),
                    size: ix.size(s)?,
                })
            })
            .take_while(|f| {
                bytes += 12 + f.name.len();
                bytes <= MAX_SIZE_BYTES
            })
            .collect();
        Ok((total, folders))
    }

    /// Stops following and saves every changed index, waiting for that.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let threads =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(PoisonError::into_inner));
        for t in threads {
            let _ = t.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_volume(volume: &Volume, stop: &AtomicBool, notify: &Notify) {
    let start = Instant::now();
    let (index, how) = match volume.file.as_deref().map(load) {
        Some(Ok(ix)) if ix.root().eq_ignore_ascii_case(&volume.root) => (ix, "loaded"),
        loaded => {
            if let Some(Err(e)) = &loaded {
                if e.kind() != std::io::ErrorKind::NotFound {
                    volume.set(
                        VolumeState::Loading,
                        format!("reading the drive ({e})"),
                        notify,
                    );
                }
            }
            match read_volume_sized(&volume.root) {
                Ok(ix) => (ix, "read"),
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
    fn all_drives_merge_by_rank() {
        let e = engine();
        let (total, items) = e
            .search("note", None, 10, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(
            paths(&items),
            [r"C:\note", r"C:\Docs\notes.txt", r"D:\keynote.txt"]
        );
        assert_eq!(items[1].attributes, 0x20);
        let (total, items) = e
            .search("note", None, 2, &AtomicBool::new(false))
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
            .search("note", Some(docs), 10, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(paths(&items), [r"C:\Docs\notes.txt"]);
        let missing = Scope {
            drive: b'C',
            frn: 1 << 48 | 99,
        };
        assert!(e
            .search("note", Some(missing), 10, &AtomicBool::new(false))
            .is_err());
        let other = Scope {
            drive: b'Q',
            frn: 1 << 48 | 20,
        };
        let err = e
            .search("note", Some(other), 10, &AtomicBool::new(false))
            .unwrap_err();
        assert!(err.contains("Q:"), "{err}");
    }

    #[test]
    fn cancel_and_status() {
        let e = engine();
        assert_eq!(e.search("note", None, 10, &AtomicBool::new(true)), Ok(None));
        let status = e.status();
        assert_eq!(status.len(), 2);
        assert_eq!(status[0].root, r"C:\");
        assert_eq!(
            (status[0].state, status[0].records),
            (VolumeState::Ready, 3)
        );
        assert!(status[1].memory > 0);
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
