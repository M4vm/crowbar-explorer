//! The indexes of every volume, loaded, followed, saved and searched together:
//! what the helper service runs, and the app runs itself when elevated.
//!
//! Each volume gets a thread that loads its saved index (or reads the volume
//! when there is none or it is unusable), reads the file sizes if it has none
//! yet, follows the journal, saves when enough changed ([`Saved`]), and saves
//! once more on shutdown.
//! What fails is tried again, after a pause that grows ([`Pause`]).

use crate::journal::{follow_shared, read, Follower, Notify, Shared};
use crate::map::MapItem;
use crate::mft::{read_volume_until, DEFAULT_BUFFER};
use crate::proto::{FolderSize, Item, RecentChange, Scope, VolumeState, VolumeStatus};
use crate::removal::Removal;
use crate::store::JournalPos;
use crate::{load, search, FollowEvent, Query, VolumeIndex};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often a changed index is saved: seldom, as it is some 100 MB. What was
/// not saved is read from the drive's journal at the next start.
pub const SAVE_EVERY: Duration = Duration::from_secs(4 * 60 * 60);
/// The least time between two saves, when the journal does not wait.
const SAVE_AGAIN: Duration = Duration::from_secs(10 * 60);
/// So many bytes of journal are read again at the next start at most. Windows'
/// own journals hold 32 MB: what falls out of one before it was saved means
/// reading the whole drive again.
const SAVE_AFTER: i64 = 8 << 20;
/// The most bytes of folder names one `Sizes` answer carries (half the
/// response cap): 250,000 folders of 20-character names.
pub const MAX_SIZE_BYTES: usize = crate::proto::MAX_RESPONSE / 2;
/// How often a volume thread looks at the stop flag while idle.
const TICK: Duration = Duration::from_millis(250);
/// How long Windows is kept waiting for a drive to be let go of when it is to
/// be removed. It takes [`TICK`] and a batch, or a save.
const LET_GO: Duration = Duration::from_secs(10);

/// How long the engine waits for what; tests wait less.
#[derive(Clone, Copy)]
struct Times {
    /// Between two saves, and between two that cannot wait so long.
    save: Duration,
    again: Duration,
    /// Before a drive that failed is tried again: the first pause, and the
    /// longest one.
    first: Duration,
    most: Duration,
    /// Between two looks for drives that came.
    look: Duration,
}

const TIMES: Times = Times {
    save: SAVE_EVERY,
    again: SAVE_AGAIN,
    first: Duration::from_secs(5),
    most: Duration::from_secs(30 * 60),
    look: Duration::from_secs(60),
};

/// How long to wait before something that failed is tried again: twice as long
/// after each failure.
#[derive(Default)]
struct Pause {
    failed: u32,
}

impl Pause {
    /// The wait after a failure. What had `worked` for longer than the longest
    /// pause starts from the shortest one again.
    fn next(&mut self, times: &Times, worked: Duration) -> Duration {
        if worked >= times.most {
            self.failed = 0;
        }
        let wait = times.first.saturating_mul(1 << self.failed.min(16));
        self.failed = self.failed.saturating_add(1);
        wait.min(times.most)
    }
}

/// The last save of an index, which says when the next one is due.
struct Saved {
    /// None: it was never saved, and is at once.
    at: Option<Instant>,
    /// Where the journal stood.
    journal: JournalPos,
    /// It failed, or the drive was read again since.
    soon: bool,
}

impl Saved {
    /// How long a changed index that stands at `journal` waits.
    fn due_in(&self, times: &Times, journal: JournalPos) -> Duration {
        let Some(at) = self.at else {
            return Duration::ZERO;
        };
        let moved = journal.next_usn.saturating_sub(self.journal.next_usn);
        let far = journal.id != self.journal.id || !(0..SAVE_AFTER).contains(&moved);
        let wait = if self.soon || far {
            times.again
        } else {
            times.save
        };
        wait.saturating_sub(at.elapsed())
    }
}

/// Stops the engine's threads, and wakes those that wait.
#[derive(Default)]
struct Signal {
    stop: AtomicBool,
    lock: Mutex<()>,
    waiting: Condvar,
}

impl Signal {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Everyone who waits looks again.
    fn wake(&self) {
        // Taken once, so that nobody is between looking and waiting.
        drop(self.lock.lock().unwrap_or_else(PoisonError::into_inner));
        self.waiting.notify_all();
    }

    /// Waits for `time`, less when stopped or once `enough`.
    fn wait(&self, time: Duration, enough: impl Fn() -> bool) {
        let lock = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self
            .waiting
            .wait_timeout_while(lock, time, |()| !self.stopped() && !enough());
    }
}

/// What a volume's thread asks of the drive; tests put their own here.
trait Drive: Send + Sync {
    /// Reads the names on the volume at `root`; fails once `stop` is set.
    fn read(&self, root: &str, stop: &AtomicBool) -> io::Result<VolumeIndex>;
    /// Reads the sizes of the files in `index`; fails once `stop` is set.
    fn sizes(&self, index: &Shared, stop: &AtomicBool) -> io::Result<()>;
    /// Follows the volume's changes from where `index` stands.
    fn follow(&self, index: Shared, notify: Notify) -> io::Result<Follower>;
    /// Calls `tell` when the drive is to be removed, until the result is
    /// dropped. `None` if nothing will be told.
    fn watch(&self, root: &str, tell: Tell) -> Option<Watch>;
}

type Tell = Box<dyn Fn(Removal) + Send + Sync>;
type Watch = Box<dyn std::any::Any>;

/// The drives Windows has.
struct Ntfs;

impl Drive for Ntfs {
    fn read(&self, root: &str, stop: &AtomicBool) -> io::Result<VolumeIndex> {
        read_volume_until(root, DEFAULT_BUFFER, stop)
    }

    fn sizes(&self, index: &Shared, stop: &AtomicBool) -> io::Result<()> {
        crate::sizes::fill_shared(index, stop)
    }

    fn follow(&self, index: Shared, notify: Notify) -> io::Result<Follower> {
        follow_shared(index, notify)
    }

    #[cfg(windows)]
    fn watch(&self, root: &str, tell: Tell) -> Option<Watch> {
        Some(Box::new(crate::removal::Watch::new(root, tell).ok()?))
    }

    #[cfg(not(windows))]
    fn watch(&self, _root: &str, _tell: Tell) -> Option<Watch> {
        None
    }
}

/// What a volume says about itself.
#[derive(Clone, PartialEq)]
struct Status {
    state: VolumeState,
    detail: String,
    /// Why there are no file sizes, or the last save failed. Beside the
    /// detail, which goes on changing; gone once it works.
    no_sizes: Option<String>,
    unsaved: Option<String>,
}

impl Status {
    fn new(state: VolumeState) -> Self {
        Self {
            state,
            detail: String::new(),
            no_sizes: None,
            unsaved: None,
        }
    }

    fn text(&self) -> String {
        let mut text = self.detail.clone();
        if let Some(why) = &self.no_sizes {
            text.push_str(&format!(" (no file sizes: {why})"));
        }
        if let Some(why) = &self.unsaved {
            text.push_str(&format!(" (could not save: {why})"));
        }
        text
    }
}

struct Volume {
    root: String,
    /// Where it is saved; `None` keeps it in memory only.
    file: Option<PathBuf>,
    /// `None` until loaded or read.
    index: RwLock<Option<Shared>>,
    status: Mutex<Status>,
    /// It failed and waits to be tried again.
    resting: AtomicBool,
    /// The drive was gone and is there again: no need to wait any longer.
    back: AtomicBool,
    /// It came while the engine ran. What is saved for its letter can be
    /// another disk's.
    late: bool,
    /// Gives up what is being read of the drive: the engine stops, or the
    /// drive is to be removed.
    stop: AtomicBool,
    hold: Mutex<Hold>,
    let_go: Condvar,
}

/// Who has the drive.
#[derive(Default)]
struct Hold {
    /// Its thread has it open.
    open: bool,
    /// It is to be removed, and must not be opened.
    asked: bool,
    /// It has been.
    gone: bool,
}

impl Volume {
    fn new(root: String, file: Option<PathBuf>, late: bool) -> Self {
        Self {
            root,
            file,
            index: RwLock::new(None),
            status: Mutex::new(Status::new(VolumeState::Loading)),
            resting: AtomicBool::new(false),
            back: AtomicBool::new(false),
            late,
            stop: AtomicBool::new(false),
            hold: Mutex::default(),
            let_go: Condvar::new(),
        }
    }

    fn hold(&self) -> MutexGuard<'_, Hold> {
        self.hold.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_asked(&self) -> bool {
        self.hold().asked
    }

    fn is_gone(&self) -> bool {
        self.hold().gone
    }

    /// Its thread has nothing open on the drive any more.
    fn released(&self) {
        self.hold().open = false;
        self.let_go.notify_all();
    }

    /// Windows says something about removing the drive. When it is asked for,
    /// returns once the drive's thread let go of it, or after [`LET_GO`].
    fn removal(&self, what: Removal, signal: &Signal) {
        {
            let mut hold = self.hold();
            match what {
                Removal::Asked | Removal::Gone => {
                    hold.asked = true;
                    hold.gone |= what == Removal::Gone;
                    self.stop.store(true, Ordering::Relaxed);
                }
                Removal::Refused if hold.asked && !hold.gone => {
                    self.back.store(true, Ordering::Relaxed);
                }
                Removal::Refused => return,
            }
        }
        signal.wake();
        if what == Removal::Asked {
            let hold = self.hold();
            let _ = self
                .let_go
                .wait_timeout_while(hold, LET_GO, |hold| hold.open);
        }
    }

    fn set(&self, state: VolumeState, detail: impl Into<String>, notify: &Notify) {
        let detail = detail.into();
        self.change(notify, |s| (s.state, s.detail) = (state, detail));
    }

    fn change(&self, notify: &Notify, change: impl FnOnce(&mut Status)) {
        let changed = {
            let mut status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
            let old = status.clone();
            change(&mut status);
            *status != old
        };
        // A drive that stays away says so once, not each time it is tried.
        if changed {
            notify();
        }
    }

    fn is_ready(&self) -> bool {
        let status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        status.state == VolumeState::Ready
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
    inner: Arc<Inner>,
}

/// What the engine's threads share.
struct Inner {
    volumes: RwLock<Vec<Arc<Volume>>>,
    drive: Box<dyn Drive>,
    /// Where the indexes are saved, if they are.
    dir: Option<PathBuf>,
    notify: Notify,
    times: Times,
    signal: Signal,
    /// Somebody looks for new drives ([`Engine::watch_drives`]).
    looking: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Inner {
    fn volumes(&self) -> Vec<Arc<Volume>> {
        self.volumes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Starts indexing the drive at `root`; `late`: it came just now.
    fn add(self: &Arc<Self>, root: String, late: bool) {
        let file = self.dir.as_ref().map(|d| crate::index_file(d, &root));
        let volume = Arc::new(Volume::new(root, file, late));
        self.volumes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&volume));
        // Stopped just now: that may have missed this one.
        if self.signal.stopped() {
            volume.stop.store(true, Ordering::Relaxed);
        }
        let (inner, v) = (Arc::clone(self), Arc::clone(&volume));
        if let Err(e) = self.spawn("crowbar-volume", move || run_volume(&inner, &v)) {
            volume.set(VolumeState::Stopped, e.to_string(), &self.notify);
        }
    }

    fn spawn(&self, name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let thread = std::thread::Builder::new().name(name.into()).spawn(run)?;
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        // Those of drives that were removed.
        threads.retain(|t| !t.is_finished());
        threads.push(thread);
        Ok(())
    }

    /// Opens the drive to its thread, and has it told when the drive is to be
    /// removed. False if it is to be removed now.
    fn take_up(self: &Arc<Self>, volume: &Arc<Volume>, watch: &mut Option<Watch>) -> bool {
        // Ending it waits for what it is telling, which waits for this thread
        // only while that has the drive open.
        *watch = None;
        let (inner, told) = (Arc::downgrade(self), Arc::clone(volume));
        *watch = self.drive.watch(
            &volume.root,
            Box::new(move |what| {
                if let Some(inner) = inner.upgrade() {
                    told.removal(what, &inner.signal);
                }
            }),
        );
        let mut hold = volume.hold();
        hold.open = !hold.asked;
        hold.open
    }

    /// The drive is to be removed, and its thread has let go of it: waits for
    /// what comes of that. False if it was removed.
    fn away(&self, volume: &Volume) -> bool {
        volume.set(
            VolumeState::Stopped,
            "the drive is being removed",
            &self.notify,
        );
        // Not told how it ended: tried again after a while.
        self.signal.wait(self.times.look, || {
            volume.back.load(Ordering::Relaxed) || volume.is_gone()
        });
        if volume.is_gone() && self.looking.load(Ordering::Relaxed) {
            return false;
        }
        volume.back.store(false, Ordering::Relaxed);
        let mut hold = volume.hold();
        (hold.asked, hold.gone) = (false, false);
        volume.stop.store(false, Ordering::Relaxed);
        if self.signal.stopped() {
            volume.stop.store(true, Ordering::Relaxed);
        }
        true
    }

    /// Waits before a drive that failed is tried again; true if it was gone
    /// and came back meanwhile.
    fn rest(&self, volume: &Volume, time: Duration) -> bool {
        volume.resting.store(true, Ordering::Relaxed);
        self.signal.wait(time, || {
            volume.back.load(Ordering::Relaxed) || volume.is_asked()
        });
        volume.resting.store(false, Ordering::Relaxed);
        volume.back.swap(false, Ordering::Relaxed)
    }

    /// Adds the drives that `find` finds and are not indexed yet, and wakes
    /// those that were gone at the last look (not in `there`) and are back.
    fn look(self: &Arc<Self>, find: &dyn Fn(&[String]) -> Vec<String>, there: &mut Vec<String>) {
        let volumes = self.volumes();
        let mut known: Vec<String> = volumes
            .iter()
            .filter(|v| !v.resting.load(Ordering::Relaxed))
            .map(|v| v.root.clone())
            .collect();
        let found = find(&known);
        for root in &found {
            match volumes.iter().find(|v| v.root.eq_ignore_ascii_case(root)) {
                None => self.add(root.clone(), true),
                Some(volume) if !there.contains(root) => {
                    volume.back.store(true, Ordering::Relaxed);
                    self.signal.wake();
                }
                Some(_) => {}
            }
        }
        known.extend(found);
        *there = known;
    }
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
        Self::start_on(Box::new(Ntfs), TIMES, dir, roots, Arc::new(notify))
    }

    fn start_on(
        drive: Box<dyn Drive>,
        times: Times,
        dir: Option<&Path>,
        roots: Vec<String>,
        notify: Notify,
    ) -> Self {
        let inner = Arc::new(Inner {
            volumes: RwLock::new(Vec::new()),
            drive,
            dir: dir.map(Path::to_owned),
            notify,
            times,
            signal: Signal::default(),
            looking: AtomicBool::new(false),
            threads: Mutex::new(Vec::new()),
        });
        for root in roots {
            inner.add(root, false);
        }
        Self { inner }
    }

    /// Looks once a minute for drives plugged in or unlocked since, and indexes
    /// them too. `find` gives the drives to index other than the ones it is
    /// told: those are followed, and need no asking.
    pub fn watch_drives(&self, find: impl Fn(&[String]) -> Vec<String> + Send + 'static) {
        let inner = Arc::clone(&self.inner);
        // Without a thread to spare, the drives there are now have to do.
        let looking = self.inner.spawn("crowbar-drives", move || {
            let mut there = Vec::new();
            loop {
                inner.signal.wait(inner.times.look, || false);
                if inner.signal.stopped() {
                    break;
                }
                inner.look(&find, &mut there);
            }
        });
        self.inner.looking.store(looking.is_ok(), Ordering::Relaxed);
    }

    /// Indexes that are already built, not followed or saved (tests, tools).
    pub fn with_indexes(indexes: Vec<VolumeIndex>) -> Self {
        let engine = Self::start(None, Vec::new(), || {});
        let volumes = indexes.into_iter().map(|ix| {
            let volume = Volume::new(ix.root().to_owned(), None, false);
            *volume.status.lock().unwrap_or_else(PoisonError::into_inner) =
                Status::new(VolumeState::Ready);
            *volume.index.write().unwrap_or_else(PoisonError::into_inner) =
                Some(Arc::new(RwLock::new(ix)));
            Arc::new(volume)
        });
        engine
            .inner
            .volumes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(volumes);
        engine
    }

    pub fn status(&self) -> Vec<VolumeStatus> {
        self.inner
            .volumes()
            .iter()
            .map(|v| {
                let status = v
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
                    state: status.state,
                    records,
                    memory,
                    detail: status.text(),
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
        for volume in self.inner.volumes() {
            let drive = volume.root.as_bytes().first().map(u8::to_ascii_uppercase);
            if scope.is_some_and(|s| Some(s.drive.to_ascii_uppercase()) != drive) {
                continue;
            }
            let Some(index) = volume.index() else {
                continue;
            };
            // Not following its drive just now, it can be far behind: then the
            // app asks the disk for every size and date.
            let follows = volume.is_ready();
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
                    details: ix.details(hit.slot).filter(|_| follows),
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
            .inner
            .volumes()
            .into_iter()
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
        for volume in self.inner.volumes() {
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
        self.inner.signal.stop.store(true, Ordering::Relaxed);
        for volume in self.inner.volumes() {
            volume.stop.store(true, Ordering::Relaxed);
        }
        self.inner.signal.wake();
        // Again and again: the last look for drives may have started another.
        loop {
            let mut threads = self
                .inner
                .threads
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(thread) = threads.pop() else { break };
            drop(threads);
            let _ = thread.join();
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

/// The index of `volume`, loaded or read, and how; `None` once told to stop,
/// or if the drive was removed.
fn open(
    engine: &Arc<Inner>,
    volume: &Arc<Volume>,
    watch: &mut Option<Watch>,
) -> Option<(VolumeIndex, &'static str, Duration)> {
    let start = Instant::now();
    match volume.file.as_deref().map(load) {
        Some(Ok(ix)) if ix.root().eq_ignore_ascii_case(&volume.root) => {
            return Some((ix, "loaded", start.elapsed()));
        }
        Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => {
            let detail = format!("reading the drive ({e})");
            volume.set(VolumeState::Loading, detail, &engine.notify);
        }
        _ => {}
    }
    let mut pause = Pause::default();
    while !engine.signal.stopped() {
        if volume.is_asked() {
            if !engine.away(volume) {
                return None;
            }
            volume.set(VolumeState::Loading, "reading the drive", &engine.notify);
        }
        if !engine.take_up(volume, watch) {
            continue;
        }
        let start = Instant::now();
        let result = engine.drive.read(&volume.root, &volume.stop);
        volume.released();
        match result {
            Ok(ix) => return Some((ix, "read", start.elapsed())),
            // Not all of it: nothing to keep or to save.
            Err(_) if engine.signal.stopped() => return None,
            Err(_) if volume.is_asked() => continue,
            Err(e) => volume.set(VolumeState::Stopped, e.to_string(), &engine.notify),
        }
        if engine.rest(volume, pause.next(&engine.times, Duration::ZERO)) {
            pause = Pause::default();
            volume.set(VolumeState::Loading, "reading the drive", &engine.notify);
        }
    }
    None
}

/// A volume's thread. A drive that was removed is forgotten at the end: the
/// next look for drives finds it when it is back.
fn run_volume(engine: &Arc<Inner>, volume: &Arc<Volume>) {
    let mut watch = None;
    keep_volume(engine, volume, &mut watch);
    volume.released();
    drop(watch);
    if volume.is_gone() && !engine.signal.stopped() {
        engine
            .volumes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|v| !Arc::ptr_eq(v, volume));
        (engine.notify)();
    }
}

/// Stops following, and tells whether that had changed the index.
fn end(follower: Follower) -> bool {
    let events = follower.events().clone();
    follower.end();
    let changed = events
        .try_iter()
        .any(|e| matches!(e, FollowEvent::Applied { .. } | FollowEvent::Rebuilt { .. }));
    changed
}

/// Opens the index of `volume` and keeps it current until told to stop, or
/// until the drive is removed.
fn keep_volume(engine: &Arc<Inner>, volume: &Arc<Volume>, watch: &mut Option<Watch>) {
    let (times, notify) = (&engine.times, &engine.notify);
    let Some((index, how, took)) = open(engine, volume, watch) else {
        return;
    };
    let opened = format!("{how} in {:.1} s", took.as_secs_f64());
    let shared = Arc::new(RwLock::new(index));
    let show =
        || *volume.index.write().unwrap_or_else(PoisonError::into_inner) = Some(shared.clone());
    // Another disk with that letter: its journal tells, and it is read anew.
    if !(volume.late && how == "loaded") {
        show();
    }
    // A fresh read is saved at once, so the next start loads it.
    let mut dirty = how == "read";
    let mut saved = Saved {
        at: (!dirty).then(Instant::now),
        journal: read(&shared).journal(),
        soon: false,
    };
    // Whether it is still to be saved.
    let save_now = |saved: &mut Saved| {
        let journal = read(&shared).journal();
        let failed = !save(volume, &shared, notify);
        *saved = Saved {
            at: Some(Instant::now()),
            journal: if failed { saved.journal } else { journal },
            soon: failed,
        };
        failed
    };
    let to_save = |saved: &Saved| saved.due_in(times, read(&shared).journal());
    // When to read the sizes: now if there are none (also in the saved index,
    // when they could not be read before).
    let mut sizes_at = (!read(&shared).has_sizes()).then(Instant::now);
    let mut sizes_pause = Pause::default();
    if sizes_at.is_some() {
        let detail = format!("{opened}, reading sizes");
        volume.set(VolumeState::Loading, detail, notify);
    }
    let mut follower: Option<Follower> = None;
    let mut starting = true;
    let mut begun = Instant::now();
    let mut next_try = begun;
    let mut pause = Pause::default();
    while !engine.signal.stopped() {
        if volume.is_asked() {
            if let Some(f) = follower.take() {
                dirty |= end(f);
            }
            volume.released();
            if dirty {
                // It may be away for long.
                dirty = save_now(&mut saved);
            }
            if !engine.away(volume) {
                return;
            }
            (pause, next_try) = (Pause::default(), Instant::now());
            starting = true;
            continue;
        }
        let now = Instant::now();
        if sizes_at.is_some_and(|at| now >= at) {
            // Nobody else may write to the index meanwhile. What changes on
            // the drive waits in the journal.
            if let Some(f) = follower.take() {
                dirty |= end(f);
                volume.released();
                next_try = now;
            }
            if !engine.take_up(volume, watch) {
                continue;
            }
            let result = engine.drive.sizes(&shared, &volume.stop);
            volume.released();
            let no_sizes = match result {
                Ok(()) => {
                    (sizes_at, sizes_pause) = (None, Pause::default());
                    (dirty, saved.soon) = (true, true);
                    None
                }
                Err(_) if engine.signal.stopped() => break,
                Err(_) if volume.is_asked() => continue,
                Err(e) => {
                    let wait = sizes_pause.next(times, Duration::ZERO);
                    sizes_at = Some(Instant::now() + wait);
                    Some(e.to_string())
                }
            };
            volume.change(notify, |s| s.no_sizes = no_sizes);
            continue;
        }
        if dirty && to_save(&saved).is_zero() {
            // Not tried again at once if it fails (a full disk).
            dirty = save_now(&mut saved);
        }
        let Some(following) = &follower else {
            let mut wait = next_try.saturating_duration_since(now);
            if !wait.is_zero() {
                if dirty {
                    wait = wait.min(to_save(&saved));
                }
                if let Some(at) = sizes_at {
                    wait = wait.min(at.saturating_duration_since(now));
                }
                if engine.rest(volume, wait) {
                    (pause, next_try) = (Pause::default(), Instant::now());
                    starting = true;
                }
                continue;
            }
            if std::mem::take(&mut starting) {
                let detail = format!("{opened}, catching up");
                volume.set(VolumeState::Loading, detail, notify);
            }
            if !engine.take_up(volume, watch) {
                starting = true;
                continue;
            }
            begun = Instant::now();
            match engine.drive.follow(Arc::clone(&shared), Arc::clone(notify)) {
                Ok(f) => follower = Some(f),
                Err(e) => {
                    volume.released();
                    next_try = begun + pause.next(times, Duration::ZERO);
                    volume.set(VolumeState::Stopped, e.to_string(), notify);
                }
            }
            continue;
        };
        let stopped = match following.events().recv_timeout(TICK) {
            Ok(FollowEvent::CaughtUp { took, .. }) => {
                show();
                let detail = format!("{opened}, caught up in {} ms", took.as_millis());
                volume.set(VolumeState::Ready, detail, notify);
                continue;
            }
            Ok(FollowEvent::Applied { .. }) => {
                dirty = true;
                continue;
            }
            Ok(FollowEvent::Rebuilding(why)) => {
                volume.set(VolumeState::Rebuilding, why, notify);
                continue;
            }
            Ok(FollowEvent::Rebuilt { took }) => {
                show();
                (dirty, saved.soon) = (true, true);
                sizes_at = if read(&shared).has_sizes() {
                    volume.change(notify, |s| s.no_sizes = None);
                    None
                } else {
                    Some(Instant::now() + sizes_pause.next(times, Duration::ZERO))
                };
                let detail = format!("read again in {:.1} s, catching up", took.as_secs_f64());
                volume.set(VolumeState::Loading, detail, notify);
                continue;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Ok(FollowEvent::Stopped(e)) => e.to_string(),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => "its thread ended".into(),
        };
        if let Some(f) = follower.take() {
            f.end();
        }
        volume.released();
        next_try = Instant::now() + pause.next(times, begun.elapsed());
        let detail = format!("not following changes: {stopped}");
        volume.set(VolumeState::Stopped, detail, notify);
    }
    if let Some(f) = follower.take() {
        dirty |= end(f);
    }
    // Without sizes too, if it was stopped while it read them: the next start
    // reads them then.
    if dirty {
        save(volume, &shared, notify);
    }
}

/// Saves the index; false if it failed, and the status says why.
fn save(volume: &Volume, index: &Shared, notify: &Notify) -> bool {
    let Some(file) = &volume.file else {
        return true;
    };
    let saved = read(index).to_saved();
    let result = saved.and_then(|s| {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::persist::write_saved(&s, file)
    });
    let unsaved = result.err().map(|e| e.to_string());
    let worked = unsaved.is_none();
    volume.change(notify, |s| s.unsaved = unsaved);
    worked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Builder;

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
    fn details_come_only_from_an_index_that_follows_its_drive() {
        const DAY: i64 = 864_000_000_000;
        let root = 5 | 5 << 48;
        let mut ix = volume(
            r"C:\",
            &[
                (1 << 48 | 20, root, 0x10, "one"),
                (1 << 48 | 21, root, 0, "one.txt"),
            ],
        );
        ix.set_file_facts(|_| Some((9, 150_000 * DAY)));
        let engine = Engine::with_indexes(vec![ix]);
        let sizes = || {
            let never = AtomicBool::new(false);
            let found = engine.search(&Query::parse("one"), None, 9, &never);
            let (_, items) = found.unwrap().unwrap();
            let of = |i: &Item| (i.attributes, i.details.map(|d| d.size));
            items.iter().map(of).collect::<Vec<_>>()
        };
        assert_eq!(sizes(), [(0x10, None), (0, Some(9))]);
        // Following ended: from now on it can be wrong for long.
        let volume = engine.inner.volumes().remove(0);
        volume.set(VolumeState::Stopped, "", &engine.inner.notify);
        assert_eq!(sizes(), [(0x10, None), (0, None)]);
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

            fn sizes(&self, _index: &Shared, _stop: &AtomicBool) -> io::Result<()> {
                panic!("nothing to size")
            }

            fn follow(&self, _index: Shared, _notify: Notify) -> io::Result<Follower> {
                panic!("nothing to follow")
            }

            fn watch(&self, _root: &str, _tell: Tell) -> Option<Watch> {
                None
            }
        }
        let dir = Temp::new("stop");
        let (tx, begun) = crossbeam_channel::unbounded();
        let e = Engine::start_on(
            Box::new(Slow(tx)),
            TIMES,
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

    /// Drives that fail as often as told, then work.
    #[derive(Clone, Default)]
    struct Fake {
        /// How often to fail still: reading names and sizes, following.
        bad_reads: Arc<Mutex<u32>>,
        bad_sizes: Arc<Mutex<u32>>,
        bad_follows: Arc<Mutex<u32>>,
        /// Reads sizes until told to stop.
        slow_sizes: bool,
        /// The drives asked to be read, to be sized and to be followed.
        reads: Arc<Mutex<Vec<String>>>,
        sizes: Arc<Mutex<Vec<String>>>,
        follows: Arc<Mutex<Vec<String>>>,
        /// Keeps the followers' events open.
        open: Arc<Mutex<Vec<crossbeam_channel::Sender<FollowEvent>>>>,
        /// Tells the engine of the drive's removal.
        tell: Arc<Mutex<Option<Tell>>>,
        /// Followers find another disk: they say so, and no more.
        other_disk: bool,
    }

    /// Takes one from `left`; false if there was none.
    fn take(left: &Mutex<u32>) -> bool {
        let mut left = left.lock().unwrap();
        let some = *left > 0;
        *left = left.saturating_sub(1);
        some
    }

    impl Drive for Fake {
        fn read(&self, root: &str, _stop: &AtomicBool) -> io::Result<VolumeIndex> {
            self.reads.lock().unwrap().push(root.into());
            if take(&self.bad_reads) {
                return Err(io::Error::other("not ready"));
            }
            Ok(volume(root, &[(1 << 48 | 20, 5, 0, "a.txt")]))
        }

        fn sizes(&self, index: &Shared, stop: &AtomicBool) -> io::Result<()> {
            self.sizes.lock().unwrap().push(read(index).root().into());
            if self.slow_sizes {
                until("stop", || stop.load(Ordering::Relaxed));
                return Err(crate::mft::stopped());
            }
            if take(&self.bad_sizes) {
                return Err(io::Error::other("busy"));
            }
            crate::journal::write(index).set_file_sizes(|_| Some(7));
            Ok(())
        }

        fn follow(&self, index: Shared, _notify: Notify) -> io::Result<Follower> {
            self.follows
                .lock()
                .unwrap()
                .push(read(&index).root().into());
            let (tx, rx) = crossbeam_channel::unbounded();
            let event = if take(&self.bad_follows) {
                FollowEvent::Stopped(io::Error::other("gone"))
            } else if self.other_disk {
                FollowEvent::Rebuilding("another journal".into())
            } else {
                FollowEvent::CaughtUp {
                    changes: 0,
                    took: Duration::ZERO,
                }
            };
            tx.send(event).unwrap();
            self.open.lock().unwrap().push(tx);
            Ok(Follower::fake(index, rx))
        }

        fn watch(&self, _root: &str, tell: Tell) -> Option<Watch> {
            *self.tell.lock().unwrap() = Some(tell);
            Some(Box::new(()))
        }
    }

    const SOON: Duration = Duration::from_millis(1);
    const NEVER: Duration = Duration::from_secs(1 << 20);

    /// Waits for `done`, which takes milliseconds unless something is wrong.
    fn until(what: &str, done: impl Fn() -> bool) {
        let begun = Instant::now();
        while !done() {
            assert!(begun.elapsed() < Duration::from_secs(60), "never: {what}");
            std::thread::sleep(SOON);
        }
    }

    fn states(e: &Engine) -> Vec<(String, VolumeState)> {
        let status = e.status().into_iter();
        status.map(|s| (s.root, s.state)).collect()
    }

    #[test]
    fn a_drive_that_fails_is_tried_again() {
        let fake = Fake::default();
        *fake.bad_reads.lock().unwrap() = 3;
        *fake.bad_follows.lock().unwrap() = 4;
        let times = Times {
            save: NEVER,
            again: NEVER,
            first: SOON,
            most: SOON * 2,
            look: NEVER,
        };
        let said = Arc::new(Mutex::new(0));
        let n = Arc::clone(&said);
        let e = Engine::start_on(
            Box::new(fake.clone()),
            times,
            None,
            vec![r"C:\".into()],
            Arc::new(move || *n.lock().unwrap() += 1),
        );
        until("ready", || e.status()[0].state == VolumeState::Ready);
        assert_eq!(fake.reads.lock().unwrap().len(), 4);
        // Not read again: it goes on from where it was.
        assert_eq!(fake.follows.lock().unwrap().len(), 5);
        // Not ready, reading sizes, catching up, not following, ready: each
        // said once.
        e.shutdown();
        assert_eq!(*said.lock().unwrap(), 5);
    }

    /// Never tries anything again by itself.
    const ONCE: Times = Times {
        save: NEVER,
        again: NEVER,
        first: NEVER,
        most: NEVER,
        look: NEVER,
    };

    fn start(fake: &Fake, times: Times, dir: &Path) -> Engine {
        Engine::start_on(
            Box::new(fake.clone()),
            times,
            Some(dir),
            vec![r"C:\".into()],
            Arc::new(|| {}),
        )
    }

    fn sized(e: &Engine) -> bool {
        let index = e.inner.volumes()[0].index();
        index.is_some_and(|ix| read(&ix).has_sizes())
    }

    #[test]
    fn sizes_that_fail_are_read_again() {
        let dir = Temp::new("sizes");
        let fake = Fake::default();
        *fake.bad_sizes.lock().unwrap() = 3;
        let times = Times {
            first: SOON,
            most: SOON,
            ..ONCE
        };
        let e = start(&fake, times, &dir.0);
        until("sizes", || sized(&e));
        until("ready", || e.status()[0].state == VolumeState::Ready);
        assert_eq!(fake.sizes.lock().unwrap().len(), 4);
        assert_eq!(fake.reads.lock().unwrap().len(), 1);
        assert!(!e.status()[0].detail.contains("no file sizes"));
        e.shutdown();
        // The file has them too, although it was first saved without.
        let saved = load(&crate::index_file(&dir.0, r"C:\")).unwrap();
        assert!(saved.has_sizes());
    }

    #[test]
    fn an_index_saved_without_sizes_gets_them_at_the_next_start() {
        let dir = Temp::new("sizeless");
        let fake = Fake::default();
        *fake.bad_sizes.lock().unwrap() = 1;
        let e = start(&fake, ONCE, &dir.0);
        until("ready", || e.status()[0].state == VolumeState::Ready);
        let detail = e.status().remove(0).detail;
        assert!(detail.ends_with(" (no file sizes: busy)"), "{detail}");
        e.shutdown();
        assert!(!load(&crate::index_file(&dir.0, r"C:\"))
            .unwrap()
            .has_sizes());
        let e = start(&fake, ONCE, &dir.0);
        until("sizes", || sized(&e));
        assert_eq!(fake.reads.lock().unwrap().len(), 1);
    }

    #[test]
    fn stopped_while_reading_sizes_the_names_are_kept() {
        let dir = Temp::new("half");
        let fake = Fake {
            slow_sizes: true,
            ..Fake::default()
        };
        let e = start(&fake, ONCE, &dir.0);
        until("reading sizes", || !fake.sizes.lock().unwrap().is_empty());
        e.shutdown();
        let saved = load(&crate::index_file(&dir.0, r"C:\")).unwrap();
        // Marked as having none, so the next start reads them.
        assert!(!saved.has_sizes());
        assert_eq!(saved.len(), 1);
        assert!(!e.status()[0].detail.contains("no file sizes"));
    }

    #[test]
    fn a_failed_save_is_tried_again_and_its_note_goes() {
        let dir = Temp::new("save");
        // A file where the folder should be.
        let index = dir.0.join("index");
        std::fs::write(&index, b"").unwrap();
        let times = Times {
            again: SOON,
            ..ONCE
        };
        let e = start(&Fake::default(), times, &index);
        let notes = || e.status()[0].detail.matches("could not save").count();
        until("ready", || e.status()[0].state == VolumeState::Ready);
        // Saved (in vain) before it was followed, and again and again since.
        assert_eq!(notes(), 1);
        std::fs::remove_file(&index).unwrap();
        // Nothing changed on the drive meanwhile.
        until("saved", || notes() == 0);
        assert!(crate::index_file(&index, r"C:\").exists());
    }

    #[test]
    fn saves_wait_for_hours_or_for_much_of_the_journal() {
        let at = |next_usn| JournalPos { id: 1, next_usn };
        let hours = |saved: &Saved, journal| {
            let wait = saved.due_in(&TIMES, journal).as_secs_f64() / 3600.0;
            (wait * 60.0).round() / 60.0
        };
        let mut saved = Saved {
            at: None,
            journal: at(1000),
            soon: false,
        };
        assert_eq!(hours(&saved, at(1000)), 0.0, "never saved");
        saved.at = Some(Instant::now());
        let again = 10.0 / 60.0;
        assert_eq!(hours(&saved, at(1000)), 4.0);
        assert_eq!(hours(&saved, at(999 + SAVE_AFTER)), 4.0);
        assert_eq!(hours(&saved, at(1000 + SAVE_AFTER)), again);
        assert_eq!(hours(&saved, at(0)), again, "a new journal");
        let other = JournalPos { id: 2, ..at(1000) };
        assert_eq!(hours(&saved, other), again, "a new journal");
        saved.soon = true;
        assert_eq!(hours(&saved, at(1000)), again, "failed, or read again");
    }

    #[test]
    fn a_change_is_not_saved_at_once_but_new_sizes_soon_are() {
        let dir = Temp::new("seldom");
        let kept = crate::index_file(&dir.0, r"C:\");
        let fake = Fake::default();
        // Saved once without sizes.
        *fake.bad_sizes.lock().unwrap() = 1;
        let times = Times {
            again: SOON,
            first: SOON,
            ..ONCE
        };
        let e = start(&fake, times, &dir.0);
        until("sizes saved", || {
            load(&kept).is_ok_and(|ix| ix.has_sizes()) && e.status()[0].state == VolumeState::Ready
        });
        std::fs::remove_file(&kept).unwrap();
        for tx in fake.open.lock().unwrap().iter() {
            let _ = tx.send(FollowEvent::Applied { changes: 1 });
        }
        std::thread::sleep(3 * TICK);
        assert!(!kept.exists(), "saved for one change");
        drop(e);
        assert!(kept.exists(), "saved at the end");
    }

    #[test]
    fn pauses_grow_and_start_small_after_it_worked() {
        let (mut pause, zero) = (Pause::default(), Duration::ZERO);
        let mut next = |worked| pause.next(&TIMES, worked).as_secs();
        assert_eq!([next(zero), next(zero), next(zero)], [5, 10, 20]);
        assert_eq!(next(Duration::from_secs(60)), 40);
        assert_eq!(next(TIMES.most), 5);
        for _ in 0..100 {
            next(zero);
        }
        assert_eq!(next(zero), 30 * 60);
    }

    #[test]
    fn drives_that_come_later_are_indexed() {
        let fake = Fake::default();
        let times = Times {
            save: NEVER,
            again: NEVER,
            first: NEVER,
            most: NEVER,
            look: SOON,
        };
        let e = Engine::start_on(
            Box::new(fake.clone()),
            times,
            None,
            vec![r"C:\".into()],
            Arc::new(|| {}),
        );
        until("C: is ready", || e.status()[0].state == VolumeState::Ready);
        let here = Arc::new(Mutex::new(vec![r"C:\".to_owned()]));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (h, a) = (Arc::clone(&here), Arc::clone(&asked));
        e.watch_drives(move |known| {
            a.lock().unwrap().push(known.to_vec());
            let here = h.lock().unwrap();
            let new = here.iter().filter(|r| !known.contains(r));
            new.cloned().collect()
        });
        until("a look", || !asked.lock().unwrap().is_empty());
        assert_eq!(asked.lock().unwrap()[0], [r"C:\"]);
        assert_eq!(e.status().len(), 1);
        here.lock().unwrap().push(r"D:\".into());
        let ready = |root: &str| (root.to_owned(), VolumeState::Ready);
        let both = [ready(r"C:\"), ready(r"D:\")];
        until("both are ready", || states(&e) == both);
        assert_eq!(*fake.reads.lock().unwrap(), [r"C:\", r"D:\"]);
        e.shutdown();
    }

    #[test]
    fn a_drive_that_is_back_is_followed_at_once() {
        let fake = Fake::default();
        *fake.bad_follows.lock().unwrap() = 1;
        // Its own next try is years away.
        let times = Times {
            save: NEVER,
            again: NEVER,
            first: NEVER,
            most: NEVER,
            look: SOON,
        };
        let e = Engine::start_on(
            Box::new(fake.clone()),
            times,
            None,
            vec![r"C:\".into()],
            Arc::new(|| {}),
        );
        let here = Arc::new(AtomicBool::new(false));
        let missed = Arc::new(AtomicBool::new(false));
        let (h, m) = (Arc::clone(&here), Arc::clone(&missed));
        e.watch_drives(move |known| {
            if h.load(Ordering::Relaxed) && known.is_empty() {
                return vec![r"C:\".into()];
            }
            m.fetch_or(known.is_empty(), Ordering::Relaxed);
            Vec::new()
        });
        until("looked for", || missed.load(Ordering::Relaxed));
        assert_eq!(e.status()[0].state, VolumeState::Stopped);
        // Its index still answers.
        assert_eq!(e.status()[0].records, 1);
        here.store(true, Ordering::Relaxed);
        until("ready", || e.status()[0].state == VolumeState::Ready);
        assert_eq!(fake.follows.lock().unwrap().len(), 2);
        assert_eq!(fake.reads.lock().unwrap().len(), 1);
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

    impl Fake {
        fn says(&self, what: Removal) {
            self.tell.lock().unwrap().as_ref().unwrap()(what);
        }

        /// Whether a follower still runs: its events are listened to.
        fn is_followed(&self) -> bool {
            let caught_up = || FollowEvent::CaughtUp {
                changes: 0,
                took: Duration::ZERO,
            };
            let open = self.open.lock().unwrap();
            open.last().is_some_and(|f| f.send(caught_up()).is_ok())
        }
    }

    const LOOKS: Times = Times { look: SOON, ..ONCE };

    #[test]
    fn a_drive_to_be_removed_is_let_go_of_and_kept_if_it_stays() {
        let (fake, dir) = (Fake::default(), Temp::new("stays"));
        let e = start(&fake, ONCE, &dir.0);
        until("ready", || e.status()[0].state == VolumeState::Ready);
        assert!(fake.is_followed());
        fake.says(Removal::Asked);
        // Let go of by the time Windows gets its answer.
        assert!(!fake.is_followed());
        until("said", || e.status()[0].state == VolumeState::Stopped);
        assert_eq!(fake.follows.lock().unwrap().len(), 1);
        fake.says(Removal::Refused);
        until("ready again", || {
            e.status()[0].state == VolumeState::Ready && fake.is_followed()
        });
        // It goes on from where it was.
        assert_eq!(fake.reads.lock().unwrap().len(), 1);
        // Said without having asked: nothing to do.
        fake.says(Removal::Refused);
        assert!(fake.is_followed());
        assert_eq!(fake.follows.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_drive_is_let_go_of_while_it_is_read() {
        let (mut fake, dir) = (Fake::default(), Temp::new("reading"));
        fake.slow_sizes = true;
        let e = start(&fake, ONCE, &dir.0);
        until("sizes", || !fake.sizes.lock().unwrap().is_empty());
        fake.says(Removal::Asked);
        assert!(!e.inner.volumes()[0].hold().open);
        fake.says(Removal::Refused);
        until("sizes again", || fake.sizes.lock().unwrap().len() == 2);
        // And the engine still stops while it reads.
        e.shutdown();
    }

    #[test]
    fn a_removed_drive_is_forgotten_until_it_is_back() {
        let (fake, dir) = (Fake::default(), Temp::new("removed"));
        let e = start(&fake, LOOKS, &dir.0);
        let there = Arc::new(AtomicBool::new(true));
        let plugged = Arc::clone(&there);
        e.watch_drives(move |known| {
            let there = plugged.load(Ordering::Relaxed) && known.is_empty();
            if there {
                vec![r"C:\".into()]
            } else {
                Vec::new()
            }
        });
        until("ready", || e.status()[0].state == VolumeState::Ready);
        there.store(false, Ordering::Relaxed);
        fake.says(Removal::Asked);
        fake.says(Removal::Gone);
        until("forgotten", || e.status().is_empty());
        there.store(true, Ordering::Relaxed);
        until("back", || {
            states(&e) == [(r"C:\".into(), VolumeState::Ready)]
        });
        // From what was saved.
        assert_eq!(fake.reads.lock().unwrap().len(), 1);
        assert_eq!(e.status()[0].records, 1);
    }

    #[test]
    fn another_disk_with_the_same_letter_does_not_show_the_first_ones_files() {
        let dir = Temp::new("letter");
        let fake = Fake::default();
        let e = start(&fake, ONCE, &dir.0);
        until("ready", || e.status()[0].state == VolumeState::Ready);
        drop(e);
        let other = Fake {
            other_disk: true,
            ..Fake::default()
        };
        let e = Engine::start_on(
            Box::new(other.clone()),
            LOOKS,
            Some(&dir.0),
            Vec::new(),
            Arc::new(|| {}),
        );
        e.watch_drives(|known| match known {
            [] => vec![r"C:\".into()],
            _ => Vec::new(),
        });
        until("reading", || {
            states(&e) == [(r"C:\".into(), VolumeState::Rebuilding)]
        });
        assert_eq!(e.status()[0].records, 0);
        let took = Duration::ZERO;
        let events = other.open.lock().unwrap()[0].clone();
        events.send(FollowEvent::Rebuilt { took }).unwrap();
        until("shown", || e.status()[0].records == 1);
    }
}
