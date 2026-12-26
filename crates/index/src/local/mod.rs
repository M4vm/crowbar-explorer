//! The file-name index of a Linux computer: every file and folder on the
//! disks built into it, with sizes and folder totals, for instant search.
//!
//! Linux has nothing like the MFT and the USN journal that a normal user may
//! read, so this index lives in the app's own process and is made by looking:
//!
//! - **First**, every folder is read once, on two threads of the lowest
//!   priority. Which mounts: see [`IndexMounts`].
//! - **At the next start** the saved index answers at once. Then every folder
//!   is asked when it last changed (its ctime, which no program can set
//!   back), and only those that changed are read again.
//! - **While running**, inotify watches the user's own folders (home first,
//!   not `.cache`, `node_modules` and the like), at most a quarter of the
//!   watches the user's programs may have: changes there are in the index
//!   within a second. Every [`RESCAN`] all folders are asked again.
//!   [`LocalEngine::folder_sizes`] has the folder it is asked about looked at
//!   as well.
//!
//! How old an answer can be: names, a second in watched folders, else up to
//! [`RESCAN`]. Sizes the same, but for one case: a file rewritten in place in
//! a folder that is not watched does not change its folder's time. For those
//! all folders are read again once every [`FULL`].

mod file;
mod noise;
mod scan;
mod tree;
mod watch;

use crate::map::MapItem;
use crate::proto::{Item, RecentChange, VolumeState, VolumeStatus};
use crate::store::Slot;
use crate::{Badge, Query};
use crowbar_fs_engine::IndexMounts;
use scan::{Job, Pool, Read};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime};
use tree::{Applied, Renewed, Tree};
use watch::{Added, Event, Wake, Watches};

/// How long after one look at every folder's time the next one starts (more
/// where that takes long: at most a twentieth of the time goes into it).
pub const RESCAN: Duration = Duration::from_secs(20 * 60);
/// How often every folder is read again, changed or not.
pub const FULL: Duration = Duration::from_secs(24 * 60 * 60);
/// A changed index is saved this often at most: it is some 100 MB, and what
/// is not saved is only looked up again at the next start.
const SAVE_EVERY: Duration = Duration::from_secs(4 * 60 * 60);
/// Changes are gathered this long, then looked at together.
const SETTLE: Duration = Duration::from_millis(300);
/// The least time between two looks at the same folder; more where a look
/// takes long, so that at most a hundredth of the time goes into it.
const LOOK_AGAIN: Duration = Duration::from_secs(10);
const LOOK_SHARE: u32 = 100;
/// After lost events all folders are looked at, but not all the time.
const AFTER_LOSS: Duration = Duration::from_secs(2 * 60);
/// How long shutting down waits for the threads: one can hang in the file
/// system.
const LAST_WAIT: Duration = Duration::from_millis(500);
/// Folders a thread gets at once: to read, and to only ask for their time.
const READ_CHUNK: usize = 16;
const ASK_CHUNK: usize = 128;
/// The best results, looked at before they are shown: they can be gone.
const CHECKED: usize = 256;

type Notify = Box<dyn Fn() + Send + Sync>;

/// What to index and where to keep it.
#[derive(Debug, Clone)]
pub struct Options {
    /// The folder everything is below: `/`.
    pub root: PathBuf,
    /// The user's home, watched before anything else.
    pub home: Option<PathBuf>,
    /// The saved index. None keeps it in memory only.
    pub file: Option<PathBuf>,
    /// Threads that read folders.
    pub threads: usize,
    /// The most inotify watches; 0 for none.
    pub watches: usize,
    /// Which mounts to read; none for this computer's, followed as they
    /// come and go.
    pub mounts: Option<IndexMounts>,
    /// See [`RESCAN`].
    pub rescan: Duration,
}

impl Options {
    /// This computer's disks, kept in `file`.
    pub fn everything(file: Option<PathBuf>) -> Self {
        Self {
            root: PathBuf::from("/"),
            home: std::env::var_os("HOME").map(PathBuf::from),
            file,
            threads: 2,
            watches: watch::budget(),
            mounts: None,
            rescan: RESCAN,
        }
    }
}

/// Why the index has no answer: the caller walks the folder instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    /// The first read is not done.
    NotReady,
    /// The folder is not on an indexed disk, or cannot be read.
    NotCovered,
}

/// A folder's total and those of the folders in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sizes {
    pub total: u64,
    /// Name, total (none: it could not be read, or is not indexed) and what
    /// kind of project it is.
    pub folders: Vec<(OsString, Option<u64>, Option<Badge>)>,
}

/// The index, kept current on threads of its own until dropped.
pub struct LocalEngine {
    shared: Arc<Shared>,
    /// Closes when the thread ends.
    done: crossbeam_channel::Receiver<()>,
}

struct Shared {
    tree: RwLock<Tree>,
    /// The first read is done (or a saved index loaded).
    ready: AtomicBool,
    /// Files and folders read so far, until then.
    seen: AtomicU64,
    status: Mutex<(VolumeState, String)>,
    stop: Arc<AtomicBool>,
    wake: Wake,
    /// A folder someone is looking at.
    look: Mutex<Option<PathBuf>>,
    notify: Notify,
}

impl Shared {
    fn read(&self) -> RwLockReadGuard<'_, Tree> {
        self.tree.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Tree> {
        self.tree.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// The tree, once there is something in it.
    fn ready(&self) -> Result<RwLockReadGuard<'_, Tree>, Miss> {
        if self.ready.load(Ordering::Acquire) {
            Ok(self.read())
        } else {
            Err(Miss::NotReady)
        }
    }

    fn set(&self, state: VolumeState, detail: impl Into<String>) {
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = (state, detail.into());
        (self.notify)();
    }

    fn is_up_to_date(&self) -> bool {
        self.status.lock().unwrap_or_else(PoisonError::into_inner).0 == VolumeState::Ready
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

impl LocalEngine {
    /// Starts reading (or loading what was saved). `notify` runs whenever
    /// [`Self::status`] changes.
    pub fn start(
        options: Options,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let keeper = Keeper::new(options, Box::new(notify))?;
        let shared = Arc::clone(&keeper.shared);
        let (open, done) = crossbeam_channel::bounded::<()>(0);
        std::thread::Builder::new()
            .name("crowbar-index".into())
            .spawn(move || {
                let _open = open;
                keeper.run();
            })?;
        Ok(Self { shared, done })
    }

    /// One line for the status bar, as the drives have on Windows.
    pub fn status(&self) -> Vec<VolumeStatus> {
        let (state, detail) = self
            .shared
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (root, records, memory) = match self.shared.ready() {
            Ok(tree) => (
                tree.ix.root().to_owned(),
                tree.ix.len() as u64,
                tree.memory() as u64,
            ),
            Err(_) => ("/".to_owned(), self.shared.seen.load(Ordering::Relaxed), 0),
        };
        vec![VolumeStatus {
            root,
            state,
            records,
            memory,
            detail,
        }]
    }

    /// Finds `folder` in the index. A path through links is looked up by
    /// where it really is, which is returned as well.
    fn resolve(
        &self,
        folder: &Path,
    ) -> Result<(RwLockReadGuard<'_, Tree>, Slot, Option<PathBuf>), Miss> {
        let find = |path: &Path| {
            let tree = self.shared.ready()?;
            let slot = tree.slot_of(path).filter(|&s| tree.is_folder(s));
            slot.map(|s| (tree, s)).ok_or(Miss::NotCovered)
        };
        let (found, real) = match find(folder) {
            Err(Miss::NotCovered) => {
                // Asks the disk: the lock is not held.
                let real = std::fs::canonicalize(folder).map_err(|_| Miss::NotCovered)?;
                (find(&real)?, Some(real))
            }
            found => (found?, None),
        };
        let (tree, slot) = found;
        if !tree.is_read(slot) {
            return Err(Miss::NotCovered);
        }
        Ok((tree, slot, real))
    }

    /// Searches everything, or what is below `scope`: how many match, and
    /// the best `limit`. `Ok(None)` if `cancel` was set meanwhile.
    pub fn search(
        &self,
        query: &Query,
        scope: Option<&Path>,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Option<(u64, Vec<Item>)>, Miss> {
        let (tree, slot, real) = match scope {
            Some(folder) => {
                let (tree, slot, real) = self.resolve(folder)?;
                (tree, Some(slot), real)
            }
            None => (self.shared.ready()?, None, None),
        };
        let Some(hits) = crate::search(&tree.ix, query, slot, limit, cancel) else {
            return Ok(None);
        };
        // Just loaded, it can be days old: until every folder was looked at,
        // the caller asks the disk for every size and date.
        let looked = self.shared.is_up_to_date();
        let mut items: Vec<Item> = hits
            .hits
            .into_iter()
            .filter_map(|hit| {
                Some(Item {
                    rank: hit.rank,
                    // UNREAD is ours alone.
                    attributes: tree.ix.attributes(hit.slot)? & !tree::UNREAD,
                    details: tree.ix.details(hit.slot).filter(|_| looked),
                    path: tree.ix.path_wtf8(hit.slot)?,
                })
            })
            .collect();
        drop(tree);
        // Shown below the folder that was asked for, not where links lead.
        if let (Some(real), Some(folder)) = (real, scope) {
            for item in &mut items {
                let path = PathBuf::from(OsString::from_vec(std::mem::take(&mut item.path)));
                let below = path.strip_prefix(&real).unwrap_or(&path);
                item.path = folder.join(below).into_os_string().into_vec();
            }
        }
        // Deleted since the last look: not shown, where it matters most.
        let mut total = hits.total as u64;
        let mut at = 0;
        items.retain(|item| {
            at += 1;
            let there = at > CHECKED || is_there(&item.path);
            total -= u64::from(!there);
            there
        });
        Ok(Some((total, items)))
    }

    /// The total size of `folder` and of each folder in it. Also has the
    /// folder looked at, so that the next answer is newer.
    pub fn folder_sizes(&self, folder: &Path) -> Result<Sizes, Miss> {
        let (tree, slot, _) = self.resolve(folder)?;
        let sizes = Sizes {
            total: tree.ix.size(slot).unwrap_or(0),
            folders: tree
                .folders(slot)
                .filter_map(|s| {
                    let badge = tree
                        .children(s)
                        .filter_map(|c| Badge::of_name(tree.ix.name(c)?))
                        .max();
                    let name = OsString::from_vec(tree.ix.name(s)?.to_vec());
                    let size = tree.ix.size(s).filter(|_| tree.is_read(s));
                    Some((name, size, badge))
                })
                .collect(),
        };
        let path = tree.path(slot);
        drop(tree);
        *self
            .shared
            .look
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = path;
        self.shared.wake.wake();
        Ok(sizes)
    }

    /// The largest files and folders below `folder` ([`crate::map`]), on the
    /// disk it is on.
    pub fn size_map(&self, folder: &Path, limit: usize) -> Result<Vec<MapItem>, Miss> {
        let (tree, slot, real) = self.resolve(folder)?;
        let others = crowbar_fs_engine::other_disks(real.as_deref().unwrap_or(folder));
        let others = others.iter().filter_map(|path| tree.slot_of(path));
        Ok(tree.ix.size_map_without(slot, limit, &others.collect()))
    }

    /// The user's files changed lately, newest first, at most `limit`.
    /// Programs' own files are left out.
    pub fn recent_changes(&self, limit: usize) -> Vec<RecentChange> {
        let Ok(tree) = self.shared.ready() else {
            return Vec::new();
        };
        let recent: Vec<RecentChange> = tree
            .recent()
            .take(limit * 2)
            .filter_map(|(slot, time)| {
                Some(RecentChange {
                    path: tree.ix.path_wtf8(slot)?,
                    time,
                })
            })
            .collect();
        drop(tree);
        recent
            .into_iter()
            .filter(|r| is_there(&r.path))
            .take(limit)
            .collect()
    }

    /// Stops reading and following, at once; what a thread is waiting for is
    /// waited for half a second at most.
    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.wake.wake();
        let _ = self.done.recv_timeout(LAST_WAIT);
    }
}

impl Drop for LocalEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Removes the saved index: it holds the names of all the user's files, and
/// they turned it off.
pub fn forget(file: &Path) -> std::io::Result<()> {
    file::remove(file)
}

fn is_there(path: &[u8]) -> bool {
    std::fs::symlink_metadata(std::ffi::OsStr::from_bytes(path)).is_ok()
}

/// Why folders are being looked at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    /// The first read.
    Build,
    /// After loading, or in between.
    Rescan,
    /// Someone looks at that folder.
    Look,
}

/// A look at many folders.
struct Sweep {
    why: Why,
    left: std::vec::IntoIter<Slot>,
    /// Reads every folder, changed or not.
    full: bool,
    started: Instant,
    started_at: i64,
}

/// A folder handed out to be read, and the names in it that changed in the
/// tree since: what the readers bring can be older than that.
#[derive(Default)]
struct Asked {
    /// How many answers are still to come.
    out: usize,
    names: HashSet<Vec<u8>>,
}

/// The thread that changes the tree: hands folders to the readers, takes
/// their answers, follows inotify, saves.
struct Keeper {
    shared: Arc<Shared>,
    options: Options,
    pool: Pool,
    mounts: Arc<IndexMounts>,
    watches: Watches,
    /// Folders to look at next (true: to read whatever their time says).
    queue: Vec<(Slot, bool)>,
    sweep: Option<Sweep>,
    /// Chunks handed out and not answered.
    out: usize,
    /// The folders in those chunks.
    asked: HashMap<Slot, Asked>,
    /// Mount points that are another disk since the last look: watched once
    /// they are read.
    mounted: Vec<PathBuf>,
    /// Names that changed in watched folders, and whether they arrived.
    pending: HashMap<Slot, HashMap<Vec<u8>, bool>>,
    pending_since: Option<Instant>,
    next_sweep: Instant,
    /// The folder last looked at, and when it may be again.
    looked: Option<(PathBuf, Instant)>,
    dirty: bool,
    saved_at: Option<Instant>,
    /// How the index was made, for the status.
    made: String,
}

impl Keeper {
    fn new(options: Options, notify: Notify) -> std::io::Result<Self> {
        let mut root = options.root.clone().into_os_string();
        if !root.as_bytes().ends_with(b"/") {
            root.push("/");
        }
        let root = root
            .into_string()
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let shared = Arc::new(Shared {
            tree: RwLock::new(Tree::new(root)?),
            ready: AtomicBool::new(false),
            seen: AtomicU64::new(0),
            status: Mutex::new((VolumeState::Loading, String::new())),
            stop: Arc::new(AtomicBool::new(false)),
            wake: Wake::new()?,
            look: Mutex::new(None),
            notify,
        });
        Ok(Self {
            pool: Pool::start(options.threads.max(1), &shared.stop)?,
            mounts: Arc::new(options.mounts.clone().unwrap_or_default()),
            watches: Watches::new(options.watches),
            shared,
            options,
            queue: Vec::new(),
            sweep: None,
            out: 0,
            asked: HashMap::new(),
            mounted: Vec::new(),
            pending: HashMap::new(),
            pending_since: None,
            next_sweep: Instant::now(),
            looked: None,
            dirty: false,
            saved_at: None,
            made: String::new(),
        })
    }

    fn run(mut self) {
        // Answers promptly, but leaves the user's own work first.
        scan::step_back(5, false);
        if self.options.mounts.is_none() {
            self.mounts = Arc::new(IndexMounts::read_now());
        }
        let started = Instant::now();
        if self.load() {
            self.made = format!("loaded in {:.1} s", started.elapsed().as_secs_f64());
            let detail = format!("{}, looking for changes", self.made);
            self.shared.set(VolumeState::Rebuilding, detail);
            self.place_watches();
            self.start_rescan();
        } else {
            self.shared.set(VolumeState::Loading, "the first read");
            let root = self.shared.read().ix.root_slot();
            self.start(Why::Build, vec![root], true);
        }
        let mut told = Instant::now();
        while !self.shared.stopped() {
            if !self.work() {
                self.idle();
            }
            if !self.is_ready() && told.elapsed() > Duration::from_millis(500) {
                told = Instant::now();
                (self.shared.notify)();
            }
        }
    }

    /// One step of what there is to do. False: nothing is left.
    fn work(&mut self) -> bool {
        self.hand_out();
        if self.out > 0 {
            if let Ok(answers) = self.pool.answers.recv_timeout(Duration::from_millis(50)) {
                self.out -= 1;
                self.take(answers);
            }
            self.follow();
            return true;
        }
        if self.queue.is_empty() {
            if let Some(sweep) = self.sweep.take() {
                self.finish(sweep);
                return true;
            }
            if !self.mounted.is_empty() {
                self.watch_mounted();
                return true;
            }
        }
        self.follow();
        !self.queue.is_empty() || self.sweep.is_some()
    }

    fn is_ready(&self) -> bool {
        self.shared.ready.load(Ordering::Relaxed)
    }

    /// Loads the saved index. False: there is none that can be used.
    fn load(&mut self) -> bool {
        let Some(path) = &self.options.file else {
            return false;
        };
        file::clean_up(path);
        let tree = match file::read(path) {
            Ok(tree) if tree.ix.root() == self.shared.read().ix.root() => tree,
            _ => return false,
        };
        // How long ago that was, as far as this clock goes back.
        self.saved_at = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| Instant::now().checked_sub(at.elapsed().ok()?));
        *self.shared.write() = tree;
        self.shared.ready.store(true, Ordering::Release);
        give_back_memory();
        true
    }

    fn start(&mut self, why: Why, folders: Vec<Slot>, full: bool) {
        self.sweep = Some(Sweep {
            why,
            left: folders.into_iter(),
            full,
            started: Instant::now(),
            started_at: scan::file_time_now(),
        });
    }

    fn start_rescan(&mut self) {
        let tree = self.shared.read();
        let full = seconds_now().saturating_sub(tree.full_at) >= FULL.as_secs();
        let folders = tree.all_folders();
        drop(tree);
        self.start(Why::Rescan, folders, full);
    }

    /// Keeps the readers busy: new folders first, then the sweep's.
    fn hand_out(&mut self) {
        while self.out < self.options.threads.max(1) * 4 {
            let mut jobs = Vec::new();
            let tree = self.shared.read();
            let mut add = |slot: Slot, force: bool| {
                // Gone meanwhile: nothing to do.
                if let (Some(stamp), Some(path)) = (tree.stamp(slot), tree.path(slot)) {
                    let stamp = if force { 0 } else { stamp };
                    jobs.push(Job { slot, path, stamp });
                }
            };
            if self.queue.is_empty() {
                let Some(sweep) = &mut self.sweep else { return };
                let chunk = if sweep.full { READ_CHUNK } else { ASK_CHUNK };
                for slot in sweep.left.by_ref().take(chunk) {
                    add(slot, sweep.full);
                }
                if jobs.is_empty() && sweep.left.len() == 0 {
                    return;
                }
            } else {
                let from = self.queue.len().saturating_sub(READ_CHUNK);
                for (slot, force) in self.queue.drain(from..) {
                    add(slot, force);
                }
            }
            drop(tree);
            if jobs.is_empty() {
                continue;
            }
            for job in &jobs {
                self.asked.entry(job.slot).or_default().out += 1;
            }
            if self
                .pool
                .jobs
                .send((Arc::clone(&self.mounts), jobs))
                .is_err()
            {
                return;
            }
            self.out += 1;
        }
    }

    /// Puts what the readers found into the tree.
    fn take(&mut self, answers: Vec<(Slot, Read)>) {
        for (slot, mut read) in answers {
            let newer = self.newer_names(slot);
            if let (Read::Listed { listing, .. }, false) = (&mut read, newer.is_empty()) {
                *listing = listing.renewed(&self.look_at(slot, newer));
            }
            let mut tree = self.shared.write();
            let applied = match read {
                Read::Same | Read::Failed => continue,
                Read::Listed { stamp, listing } => tree.apply(slot, stamp, &listing),
                Read::Unread { stamp, listing } => tree.apply_unread(slot, stamp, &listing),
                Read::Gone => {
                    let (Some(parent), Some(name)) = (tree.ix.parent(slot), tree.ix.name(slot))
                    else {
                        continue;
                    };
                    let name = name.to_vec();
                    drop(tree);
                    // It can have been made again since.
                    let now = self.look_at(parent, [name]);
                    tree = self.shared.write();
                    // What else its folder holds is seen by its own time.
                    tree.apply_names(parent, &now)
                }
            };
            drop(tree);
            self.settle(slot, applied);
        }
    }

    /// The names in `folder` that changed in the tree since it was handed out
    /// for the answer that came now.
    fn newer_names(&mut self, folder: Slot) -> HashSet<Vec<u8>> {
        let Some(asked) = self.asked.get_mut(&folder) else {
            return HashSet::new();
        };
        asked.out -= 1;
        if asked.out > 0 {
            return asked.names.clone();
        }
        self.asked.remove(&folder).unwrap_or_default().names
    }

    /// What is on the disk under these names in `folder` now.
    fn look_at(&self, folder: Slot, names: impl IntoIterator<Item = Vec<u8>>) -> Vec<Renewed> {
        let Some(path) = self.shared.read().path(folder) else {
            return Vec::new();
        };
        names
            .into_iter()
            .map(|name| {
                let at = path.join(std::ffi::OsStr::from_bytes(&name));
                Renewed {
                    found: scan::look_at(&at, &name, &self.mounts),
                    arrived: None,
                    name,
                }
            })
            .collect()
    }

    /// After a change in `folder`: its new folders are read, and watched if
    /// it is.
    fn settle(&mut self, folder: Slot, applied: Applied) {
        if applied.changes > 0 {
            self.dirty = true;
        }
        if !self.is_ready() {
            self.shared
                .seen
                .fetch_add(applied.changes as u64, Ordering::Relaxed);
        }
        for slot in applied.gone {
            self.watches.remove(slot);
        }
        let watched = self.watches.has(folder);
        for slot in applied.new {
            if watched && self.watches.has_room() {
                let tree = self.shared.read();
                let path = self.watched_path(&tree, slot);
                drop(tree);
                if let Some(path) = path {
                    self.watch(slot, &path);
                }
            }
            // Watched before it is read: nothing slips through between.
            self.queue.push((slot, true));
        }
    }

    /// `slot`'s path if it is a folder worth a watch.
    fn watched_path(&self, tree: &Tree, slot: Slot) -> Option<PathBuf> {
        if !tree.is_read(slot) || noise::is_busy_folder(tree.ix.name(slot)?) {
            return None;
        }
        if noise::is_system(&tree.path_below(slot)?) {
            return None;
        }
        // Our own folder changes when the index is saved.
        let path = tree.path(slot)?;
        let own = self.options.file.as_deref().and_then(Path::parent);
        (own != Some(path.as_path()) && !self.mounts.skips(&path)).then_some(path)
    }

    /// False: no watches are left.
    fn watch(&mut self, slot: Slot, path: &Path) -> bool {
        match self.watches.add(slot, path) {
            Added::Yes | Added::No => true,
            Added::Full => {
                if self.watches.has_room() {
                    // Not ours, the user's: other programs need some too.
                    self.watches.give_back(self.watches.len() / 2);
                }
                false
            }
        }
    }

    /// Watches the folders most likely to matter, nearest first: the home
    /// folder's, then other disks', then hidden ones in the home folder.
    fn place_watches(&mut self) {
        let tree = self.shared.read();
        let home = self.options.home.as_deref().and_then(|h| {
            tree.slot_of(h)
                .or_else(|| tree.slot_of(&std::fs::canonicalize(h).ok()?))
        });
        let starts = [home, Some(tree.ix.root_slot())];
        let starts = starts.into_iter().flatten().collect();
        drop(tree);
        self.watch_below(starts);
    }

    /// Watches the folders of disks that were mounted while running, as far
    /// as there are watches left.
    fn watch_mounted(&mut self) {
        let tree = self.shared.read();
        let starts = std::mem::take(&mut self.mounted)
            .iter()
            .filter_map(|place| tree.slot_of(place))
            .collect();
        drop(tree);
        self.watch_below(starts);
    }

    /// Watches the folders `starts` and those below them, one start after
    /// the other, nearest first, hidden ones last.
    fn watch_below(&mut self, starts: Vec<Slot>) {
        let tree = self.shared.read();
        let mut wanted: Vec<(Slot, PathBuf)> = Vec::new();
        let mut hidden = Vec::new();
        let mut seen = HashSet::new();
        for start in starts {
            self.pick(
                &tree,
                vec![start],
                &mut wanted,
                &mut seen,
                Some(&mut hidden),
            );
        }
        self.pick(&tree, hidden, &mut wanted, &mut seen, None);
        drop(tree);
        for (slot, path) in wanted {
            if self.shared.stopped() || !self.watch(slot, &path) {
                break;
            }
            // Changed since it was read: that was before the watch.
            let now = std::fs::symlink_metadata(&path).map(|m| scan::stamp_of(&m));
            let read = self.shared.read().stamp(slot);
            if now.ok() != read {
                self.queue.push((slot, true));
            }
        }
    }

    /// Adds `at` and what is below, level by level, up to the budget.
    /// Hidden folders go to `hidden` if there is one, for later.
    fn pick(
        &self,
        tree: &Tree,
        mut at: Vec<Slot>,
        wanted: &mut Vec<(Slot, PathBuf)>,
        seen: &mut HashSet<Slot>,
        mut hidden: Option<&mut Vec<Slot>>,
    ) {
        while !at.is_empty() {
            let mut below = Vec::new();
            for slot in at {
                if wanted.len() >= self.watches.budget {
                    return;
                }
                if seen.contains(&slot) {
                    continue;
                }
                if !tree.is_read(slot) {
                    // `/run`, say, on the way to a disk below it.
                    below.extend(tree.folders(slot));
                    continue;
                }
                let Some(path) = self.watched_path(tree, slot) else {
                    continue;
                };
                seen.insert(slot);
                wanted.push((slot, path));
                for folder in tree.folders(slot) {
                    let dotted = tree.ix.name(folder).is_some_and(|n| n.starts_with(b"."));
                    match &mut hidden {
                        Some(later) if dotted => later.push(folder),
                        _ => below.push(folder),
                    }
                }
            }
            at = below;
        }
    }

    /// Takes inotify's events, and looks at what changed once it settled.
    fn follow(&mut self) {
        for event in self.watches.events() {
            match event {
                Event::Name {
                    folder,
                    name,
                    arrived,
                } => {
                    self.pending_since.get_or_insert_with(Instant::now);
                    let names = self.pending.entry(folder).or_default();
                    *names.entry(name).or_default() |= arrived;
                }
                Event::Lost => {
                    let soon = Instant::now() + SETTLE;
                    let last = self.next_sweep.checked_sub(self.options.rescan);
                    let least = last.map_or(soon, |l| l + AFTER_LOSS.min(self.options.rescan));
                    self.next_sweep = self.next_sweep.min(least.max(soon));
                }
            }
        }
        let settled = |since: Instant| since.elapsed() >= SETTLE;
        if !self.pending_since.is_some_and(settled) {
            return;
        }
        self.pending_since = None;
        let now = scan::file_time_now();
        for (folder, names) in std::mem::take(&mut self.pending) {
            if self.shared.stopped() {
                return;
            }
            if let Some(asked) = self.asked.get_mut(&folder) {
                asked.names.extend(names.keys().cloned());
            }
            // None: it is gone, which its own folder tells.
            let mut found = self.look_at(folder, names.keys().cloned());
            for renewed in &mut found {
                let arrived = names.get(&renewed.name).copied().unwrap_or_default();
                renewed.arrived = arrived.then_some(now);
            }
            let applied = self.shared.write().apply_names(folder, &found);
            self.settle(folder, applied);
        }
    }

    /// Every folder of a sweep was looked at.
    fn finish(&mut self, sweep: Sweep) {
        let took = sweep.started.elapsed();
        if sweep.why == Why::Look {
            if let Some((_, again)) = &mut self.looked {
                *again = Instant::now() + LOOK_AGAIN.max(took * LOOK_SHARE);
            }
            return;
        }
        {
            let mut tree = self.shared.write();
            tree.news_since = sweep.started_at;
            if sweep.full {
                tree.full_at = seconds_now();
            }
            if sweep.why == Why::Build {
                tree.ix.start_totals();
            }
        }
        self.next_sweep = Instant::now() + self.options.rescan.max(took * 20);
        if sweep.why == Why::Build {
            self.shared.ready.store(true, Ordering::Release);
            self.made = format!("read in {:.1} s", took.as_secs_f64());
            self.place_watches();
            self.dirty = true;
            self.saved_at = None;
        }
        let due = self.saved_at.is_none_or(|at| at.elapsed() >= SAVE_EVERY);
        let detail = match (self.dirty && due).then(|| self.save()) {
            Some(Err(e)) => format!("{} (could not save: {e})", self.made),
            _ => self.made.clone(),
        };
        give_back_memory();
        self.shared.set(VolumeState::Ready, detail);
    }

    fn save(&mut self) -> std::io::Result<()> {
        let Some(path) = self.options.file.clone() else {
            return Ok(());
        };
        // Not again at once if it fails (a full disk).
        self.saved_at = Some(Instant::now());
        let saved = self.shared.read().to_saved()?;
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        file::write(&saved, &path, &self.shared.stop)?;
        self.dirty = false;
        Ok(())
    }

    /// Nothing to do: tidies up, then waits for something.
    fn idle(&mut self) {
        if self.shared.read().is_wasteful() {
            // No slot is held anywhere now but in the watches and `pending`.
            if let Ok(moved) = self.shared.write().compact() {
                self.watches.renumber(&moved);
                self.pending = std::mem::take(&mut self.pending)
                    .into_iter()
                    .filter_map(|(s, names)| {
                        let to = *moved.get(s as usize)?;
                        (to != tree::NONE).then_some((to, names))
                    })
                    .collect();
            }
            give_back_memory();
        }
        let now = Instant::now();
        if now >= self.next_sweep {
            return self.start_rescan();
        }
        let look = self
            .shared
            .look
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(path) = look {
            if self.start_look(path) {
                return;
            }
        }
        let mut wait = self.next_sweep - now;
        if let Some(since) = self.pending_since {
            wait = wait.min(SETTLE.saturating_sub(since.elapsed()));
        }
        // While changes gather, more of them need not wake us.
        let gathering = self.pending_since.is_some();
        // Rounded up: poll counts whole milliseconds.
        let wait = wait + Duration::from_millis(1);
        if self.watches.wait(&self.shared.wake, wait, !gathering) && self.options.mounts.is_none() {
            self.mounts_changed();
        }
    }

    /// Looks at the folders below `path` that are not watched, unless it was
    /// done a moment ago.
    fn start_look(&mut self, path: PathBuf) -> bool {
        let now = Instant::now();
        if let Some((last, again)) = &self.looked {
            // Going from folder to folder waits less.
            let early = if *last == path {
                Duration::ZERO
            } else {
                LOOK_AGAIN * 3
            };
            if now + early < *again {
                return false;
            }
        }
        let tree = self.shared.read();
        let Some(slot) = tree.slot_of(&path) else {
            return false;
        };
        let mut folders = tree.folders_below(slot);
        drop(tree);
        folders.retain(|s| !self.watches.has(*s));
        if folders.is_empty() {
            return false;
        }
        self.looked = Some((path, now + LOOK_AGAIN));
        self.start(Why::Look, folders, false);
        true
    }

    /// A disk or a share came or went: what is there now is read, or left
    /// out.
    fn mounts_changed(&mut self) {
        self.set_mounts(IndexMounts::read_now());
    }

    fn set_mounts(&mut self, new: IndexMounts) {
        let places = new.changed_from(&self.mounts);
        self.mounts = Arc::new(new);
        let tree = self.shared.read();
        for place in places {
            // Its nearest folder that is known.
            if let Some(slot) = place.ancestors().find_map(|p| tree.slot_of(p)) {
                self.queue.push((slot, true));
            }
            // The watches there are on the folders of the disk before.
            if let Some(slot) = tree.slot_of(&place) {
                for folder in tree.folders_below(slot) {
                    self.watches.remove(folder);
                }
            }
            self.mounted.push(place);
        }
    }
}

fn seconds_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Reading and loading leave much free memory behind that glibc would keep.
fn give_back_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: frees unused pages; safe to call at any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests;
