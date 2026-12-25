//! The copy queue: copies and moves, one job at a time, that can be paused,
//! resumed and cancelled, and checked against the originals when done.
//!
//! - A job counts what it will copy first (files, bytes), then creates the
//!   folders and copies the files: small ones (under [`SMALL`]) on a few
//!   threads at once (one, when either side is a spinning hard disk), large
//!   ones one at a time. Windows copies each file (`CopyFileExW`:
//!   attributes, times and alternate streams come along); on Linux files,
//!   links and folders keep the same, and copies on one btrfs or XFS disk
//!   share their blocks with the originals (`queue/linux.rs`).
//! - Nothing is overwritten: an item whose name is taken gets " (2)", and a
//!   copy into its own folder gets " - Copy", as in Explorer.
//! - Moving tries a rename first (same drive: instant). Across drives it
//!   copies, then deletes each original that copied (and checked) fine. On
//!   Linux the copies are written out to the disk first: a copy is only in
//!   memory at first, and a disk that fails or is pulled out would lose it.
//! - Pausing stops inside the file being copied (its progress callback
//!   waits) and between files. Cancelling deletes the file half copied; the
//!   ones done stay, and a move's originals not yet deleted stay too.
//!   Dropping the queue (closing the app) cancels, and waits for that.
//! - Checking ("verify") reads each copy back from the disk, not the cache
//!   (`FILE_FLAG_NO_BUFFERING`; on Linux it is written out and dropped from
//!   the cache first), and compares it with the original. (Where the two
//!   share their blocks, that says those can be read.)
//! - A file that fails is reported and skipped; the job goes on. Links to
//!   folders (junctions, symbolic links) are not followed: on Linux the link
//!   itself is copied, on Windows it is reported.
//!
//! The queue runs on its own thread ("crowbar-copy"); callers only read
//! snapshots ([`CopyQueue::jobs`]) and send controls, never wait. A snapshot
//! costs the same however many files a job has; what it made, a long list,
//! is asked for once it has ended ([`JobWatch::outcome`]).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};

#[cfg(target_os = "linux")]
mod linux;

/// Files under this size are copied several at a time.
pub const SMALL: u64 = 1 << 20;
/// Threads copying small files.
const SMALL_THREADS: usize = 4;
/// Bytes copied, or read when checking copies, between two looks at Pause and
/// Cancel (a multiple of any sector size).
const CHUNK: usize = 1 << 20;
/// Problems kept per job (the count goes on).
const MAX_PROBLEMS: usize = 200;
/// Files in use whose holders are looked up, at most, per job: each lookup
/// asks every program (tens of milliseconds).
const MAX_LOOKUPS: usize = 5;
/// How long dropping the queue waits for the file half copied to be deleted.
/// A cancelled job stops within a chunk; only a disk that does not answer
/// takes longer.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

pub type JobId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Copy,
    Move,
}

/// Where a job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Behind another job.
    Waiting,
    /// Listing what to copy.
    Counting,
    Copying,
    /// A move across drives: deleting the originals.
    Removing,
    Done,
    Cancelled,
}

impl Phase {
    pub fn ended(self) -> bool {
        matches!(self, Phase::Done | Phase::Cancelled)
    }
}

/// A file or folder that could not be copied, moved or checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub path: PathBuf,
    pub what: String,
    /// Access was denied: Windows' own copy may manage (it can ask for
    /// administrator rights).
    pub denied: bool,
    /// Another program has the file open (a sharing or lock violation).
    pub in_use: bool,
    /// The programs holding it, for the first few files in use.
    pub in_use_by: Vec<String>,
}

/// What a job looks like now. Made for every frame: long lists are shared,
/// or left out.
#[derive(Debug, Clone)]
pub struct JobView {
    pub id: JobId,
    pub kind: Kind,
    pub sources: Arc<Vec<PathBuf>>,
    pub dest: PathBuf,
    pub phase: Phase,
    pub paused: bool,
    pub files_total: u64,
    pub files_done: u64,
    pub bytes_total: u64,
    pub bytes_done: u64,
    /// Copies read back and found equal.
    pub verified: u64,
    /// Copies are being checked: reading them back counts as much work as
    /// copying, and these bytes of it are done.
    pub checking: bool,
    pub checked_bytes: u64,
    /// The file being copied (one of them, when several are).
    pub current: Option<PathBuf>,
    pub problems: Arc<Vec<Problem>>,
    /// Problems in all (beyond those kept).
    pub problem_count: usize,
    /// Time spent running, pauses left out.
    pub active: Duration,
}

impl JobView {
    /// How much of the work is done, 0 to 1: bytes copied, and checked
    /// when checking (by files when there are no bytes).
    pub fn fraction(&self) -> f64 {
        let (done, total) = if self.checking {
            (self.bytes_done + self.checked_bytes, 2 * self.bytes_total)
        } else {
            (self.bytes_done, self.bytes_total)
        };
        let f = if total > 0 {
            done as f64 / total as f64
        } else if self.files_total > 0 {
            self.files_done as f64 / self.files_total as f64
        } else {
            0.0
        };
        f.clamp(0.0, 1.0)
    }

    /// Bytes a second, copied (and checked) so far, once there is
    /// something to go by.
    pub fn rate(&self) -> Option<f64> {
        let secs = self.active.as_secs_f64();
        let f = self.fraction();
        (secs >= 0.5 && f > 0.0 && self.bytes_total > 0).then(|| f * self.bytes_total as f64 / secs)
    }

    /// Time left at the rate so far.
    pub fn eta(&self) -> Option<Duration> {
        let secs = self.active.as_secs_f64();
        let f = self.fraction();
        (secs >= 0.5 && f > 0.0).then(|| Duration::from_secs_f64(secs * (1.0 - f) / f))
    }
}

/// How a job ended, and what it did.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub phase: Phase,
    /// Problems in all.
    pub problem_count: usize,
    /// Each source that is in the destination now, and what it became there
    /// (its final name): only what this job made itself.
    pub made: Vec<(PathBuf, PathBuf)>,
}

/// Waits for the end of a job, also of one dismissed meanwhile.
pub struct JobWatch(Arc<Job>);

impl JobWatch {
    pub fn id(&self) -> JobId {
        self.0.id
    }

    /// What the job did; None until it has ended. Copies the whole list: ask
    /// once.
    pub fn outcome(&self) -> Option<Outcome> {
        let p = self.0.progress();
        // An ended job changes no more: nobody waits for this lock.
        p.phase.ended().then(|| Outcome {
            phase: p.phase,
            problem_count: p.problem_count,
            made: self.0.made_so_far(&p),
        })
    }
}

type Notify = Arc<dyn Fn() + Send + Sync>;

/// The queue. Dropping it cancels what is left and waits (up to
/// [`CLOSE_WAIT`]) until no file is left half copied.
pub struct CopyQueue {
    shared: Arc<Shared>,
    jobs_tx: Option<Sender<Arc<Job>>>,
    /// Disconnected once the queue's thread has ended.
    ended: Receiver<()>,
    next: AtomicU64,
}

struct Shared {
    jobs: Mutex<Vec<Arc<Job>>>,
    verify: AtomicBool,
    notify: Notify,
}

impl CopyQueue {
    /// Starts the queue's thread; `notify` is called when a job changes
    /// phase or meets a problem (not for every byte: poll while one runs).
    pub fn start(notify: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            jobs: Mutex::new(Vec::new()),
            verify: AtomicBool::new(false),
            notify: Arc::new(notify),
        });
        let (jobs_tx, jobs_rx) = crossbeam_channel::unbounded::<Arc<Job>>();
        let (running, ended) = crossbeam_channel::bounded::<()>(0);
        let worker = Arc::clone(&shared);
        thread::Builder::new()
            .name("crowbar-copy".into())
            .spawn(move || {
                let _running = running;
                for job in jobs_rx {
                    run(&job, &worker);
                    (worker.notify)();
                }
            })?;
        Ok(Self {
            shared,
            jobs_tx: Some(jobs_tx),
            ended,
            next: AtomicU64::new(1),
        })
    }

    /// Queues copying (or moving) `sources` into the folder `dest`.
    pub fn add(&self, kind: Kind, sources: Vec<PathBuf>, dest: PathBuf) -> JobId {
        self.push(kind, sources, dest, None)
    }

    /// Queues copying (or moving) each `(from, to)` to exactly that path: a
    /// problem if it is taken. For taking a move back.
    pub fn add_exact(&self, kind: Kind, pairs: Vec<(PathBuf, PathBuf)>) -> JobId {
        let (sources, targets): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
        let dest = targets.first().and_then(|t: &PathBuf| t.parent());
        let dest = dest.map(Path::to_path_buf).unwrap_or_default();
        self.push(kind, sources, dest, Some(targets))
    }

    /// Queues what failed in job `id` again, and forgets the job: just the
    /// files that failed, to where they belong, or whole sources if more
    /// than single files did. None if there is no such job.
    pub fn retry(&self, id: JobId) -> Option<JobId> {
        let job = self.find(id)?;
        let (files, sources) = {
            let p = job.progress();
            let all = p.failed_files.len() == p.problem_count;
            (all.then(|| p.failed_files.clone()), p.failed.clone())
        };
        let new = match (files, &job.targets) {
            (Some(files), _) => self.add_exact(job.kind, files),
            (None, Some(targets)) => {
                let pair = |i: usize| (job.sources[i].clone(), targets[i].clone());
                self.add_exact(job.kind, sources.into_iter().map(pair).collect())
            }
            (None, None) => {
                let sources = sources.iter().map(|&i| job.sources[i].clone()).collect();
                self.add(job.kind, sources, job.dest.clone())
            }
        };
        self.dismiss(id);
        Some(new)
    }

    fn push(
        &self,
        kind: Kind,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        targets: Option<Vec<PathBuf>>,
    ) -> JobId {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut job = Job::new(id, kind, sources, dest);
        job.targets = targets;
        let job = Arc::new(job);
        lock(&self.shared.jobs).push(Arc::clone(&job));
        if let Some(tx) = &self.jobs_tx {
            let _ = tx.send(job);
        }
        (self.shared.notify)();
        id
    }

    /// Every job not dismissed, oldest first.
    pub fn jobs(&self) -> Vec<JobView> {
        lock(&self.shared.jobs).iter().map(|j| j.view()).collect()
    }

    /// To learn what job `id` did once it ends, whatever happens to it until
    /// then. None if there is no such job.
    pub fn watch(&self, id: JobId) -> Option<JobWatch> {
        self.find(id).map(JobWatch)
    }

    /// The sources of job `id` with a problem somewhere in them, for a retry
    /// elsewhere.
    pub fn failed_sources(&self, id: JobId) -> Vec<PathBuf> {
        let Some(job) = self.find(id) else {
            return Vec::new();
        };
        let failed = job.progress().failed.clone();
        failed.iter().map(|&i| job.sources[i].clone()).collect()
    }

    /// A job is counting, copying or removing.
    pub fn busy(&self) -> bool {
        lock(&self.shared.jobs)
            .iter()
            .any(|j| !j.progress().phase.ended())
    }

    pub fn set_paused(&self, id: JobId, paused: bool) {
        if let Some(job) = self.find(id) {
            job.set_paused(paused);
        }
        (self.shared.notify)();
    }

    pub fn cancel(&self, id: JobId) {
        if let Some(job) = self.find(id) {
            job.cancel();
        }
        (self.shared.notify)();
    }

    /// Forgets an ended job (a running one is cancelled first).
    pub fn dismiss(&self, id: JobId) {
        let mut jobs = lock(&self.shared.jobs);
        if let Some(at) = jobs.iter().position(|j| j.id == id) {
            jobs[at].cancel();
            jobs.remove(at);
        }
        drop(jobs);
        (self.shared.notify)();
    }

    /// Forgets every ended job.
    pub fn clear_ended(&self) {
        lock(&self.shared.jobs).retain(|j| !j.progress().phase.ended());
        (self.shared.notify)();
    }

    /// Check copies against the originals (for files copied from now on).
    pub fn set_verify(&self, on: bool) {
        self.shared.verify.store(on, Ordering::Relaxed);
    }

    pub fn verify(&self) -> bool {
        self.shared.verify.load(Ordering::Relaxed)
    }

    fn find(&self, id: JobId) -> Option<Arc<Job>> {
        lock(&self.shared.jobs).iter().find(|j| j.id == id).cloned()
    }
}

impl Drop for CopyQueue {
    fn drop(&mut self) {
        for job in lock(&self.shared.jobs).iter() {
            job.cancel();
        }
        self.jobs_tx = None;
        // The process may end right after this: without the wait, the file
        // being copied would stay, cut off, under its final name.
        let _ = self.ended.recv_timeout(CLOSE_WAIT);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Paused and cancelled, with time kept.
struct Control {
    paused: bool,
    cancelled: bool,
    /// Running (not paused) since.
    since: Option<Instant>,
    active: Duration,
}

struct Progress {
    phase: Phase,
    files_total: u64,
    bytes_total: u64,
    current: Option<PathBuf>,
    problems: Arc<Vec<Problem>>,
    problem_count: usize,
    /// The sources with a problem, by number.
    failed: BTreeSet<usize>,
    /// What could not be copied (single files, and what could not be looked
    /// at), and where it belongs.
    failed_files: Vec<(PathBuf, PathBuf)>,
    /// What this job made or moved, by source.
    created: BTreeMap<usize, PathBuf>,
}

struct Job {
    id: JobId,
    kind: Kind,
    sources: Arc<Vec<PathBuf>>,
    dest: PathBuf,
    /// The path each source goes to, if not a free name in `dest`.
    targets: Option<Vec<PathBuf>>,
    control: Mutex<Control>,
    wake: Condvar,
    progress: Mutex<Progress>,
    files_done: AtomicU64,
    bytes_done: AtomicU64,
    verified: AtomicU64,
    checking: AtomicBool,
    checked_bytes: AtomicU64,
}

/// The job was cancelled: stop.
struct Stop;

impl Job {
    fn new(id: JobId, kind: Kind, sources: Vec<PathBuf>, dest: PathBuf) -> Self {
        Self {
            id,
            kind,
            sources: Arc::new(sources),
            dest,
            targets: None,
            control: Mutex::new(Control {
                paused: false,
                cancelled: false,
                since: None,
                active: Duration::ZERO,
            }),
            wake: Condvar::new(),
            progress: Mutex::new(Progress {
                phase: Phase::Waiting,
                files_total: 0,
                bytes_total: 0,
                current: None,
                problems: Arc::default(),
                problem_count: 0,
                failed: BTreeSet::new(),
                failed_files: Vec::new(),
                created: BTreeMap::new(),
            }),
            files_done: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            verified: AtomicU64::new(0),
            checking: AtomicBool::new(false),
            checked_bytes: AtomicU64::new(0),
        }
    }

    fn progress(&self) -> MutexGuard<'_, Progress> {
        lock(&self.progress)
    }

    fn view(&self) -> JobView {
        let (paused, active) = {
            let c = lock(&self.control);
            let running = c.since.map_or(Duration::ZERO, |s| s.elapsed());
            (c.paused, c.active + running)
        };
        let p = self.progress();
        JobView {
            id: self.id,
            kind: self.kind,
            sources: Arc::clone(&self.sources),
            dest: self.dest.clone(),
            phase: p.phase,
            paused,
            files_total: p.files_total,
            files_done: self.files_done.load(Ordering::Relaxed),
            bytes_total: p.bytes_total,
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            verified: self.verified.load(Ordering::Relaxed),
            checking: self.checking.load(Ordering::Relaxed),
            checked_bytes: self.checked_bytes.load(Ordering::Relaxed),
            current: p.current.clone(),
            problems: Arc::clone(&p.problems),
            problem_count: p.problem_count,
            active,
        }
    }

    /// Each source that is in the destination now, and what it became.
    fn made_so_far(&self, p: &Progress) -> Vec<(PathBuf, PathBuf)> {
        let pair = |(&i, to): (&usize, &PathBuf)| (self.sources[i].clone(), to.clone());
        p.created.iter().map(pair).collect()
    }

    fn set_phase(&self, phase: Phase) {
        self.progress().phase = phase;
        let mut c = lock(&self.control);
        let running = matches!(phase, Phase::Counting | Phase::Copying | Phase::Removing);
        match (running && !c.paused, c.since) {
            (true, None) => c.since = Some(Instant::now()),
            (false, Some(since)) => {
                c.active += since.elapsed();
                c.since = None;
            }
            _ => {}
        }
    }

    fn set_paused(&self, paused: bool) {
        let mut c = lock(&self.control);
        if c.paused == paused {
            return;
        }
        c.paused = paused;
        let running = matches!(
            self.progress().phase,
            Phase::Counting | Phase::Copying | Phase::Removing
        );
        if paused {
            if let Some(since) = c.since.take() {
                c.active += since.elapsed();
            }
        } else if running {
            c.since = Some(Instant::now());
        }
        drop(c);
        self.wake.notify_all();
    }

    fn cancel(&self) {
        lock(&self.control).cancelled = true;
        self.wake.notify_all();
    }

    fn cancelled(&self) -> bool {
        lock(&self.control).cancelled
    }

    /// Waits while paused; `Err` once cancelled.
    fn gate(&self) -> Result<(), Stop> {
        let mut c = lock(&self.control);
        while c.paused && !c.cancelled {
            c = self.wake.wait(c).unwrap_or_else(PoisonError::into_inner);
        }
        if c.cancelled {
            Err(Stop)
        } else {
            Ok(())
        }
    }

    fn problem(&self, top: usize, path: &Path, e: &io::Error, notify: &Notify) {
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
        #[cfg(windows)]
        let in_use = matches!(e.raw_os_error(), Some(32 | 33));
        // A program that is running, a folder something is mounted on.
        #[cfg(not(windows))]
        let in_use = matches!(
            e.kind(),
            io::ErrorKind::ExecutableFileBusy | io::ErrorKind::ResourceBusy
        );
        let looked = self.progress().problems.iter().filter(|p| p.in_use).count();
        let in_use_by = if in_use && looked < MAX_LOOKUPS {
            crate::locks::who_uses(&[path.to_path_buf()])
                .map(|f| f.lockers.into_iter().map(|l| l.name).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut p = self.progress();
        p.problem_count += 1;
        if p.problems.len() < MAX_PROBLEMS {
            // Copied first if a snapshot still holds it (it is short).
            Arc::make_mut(&mut p.problems).push(Problem {
                path: path.to_path_buf(),
                what: e.to_string(),
                denied: e.kind() == io::ErrorKind::PermissionDenied,
                in_use,
                in_use_by,
            });
        }
        p.failed.insert(top);
        drop(p);
        notify();
    }

    /// The job made `to` from its source number `top`.
    fn made(&self, top: usize, to: &Path) {
        self.progress().created.insert(top, to.to_path_buf());
    }

    fn top_failed(&self, top: usize) -> bool {
        self.progress().failed.contains(&top)
    }
}

/// One thing to create in the destination.
struct Item {
    from: PathBuf,
    to: PathBuf,
    size: u64,
    dir: bool,
    /// Which source it comes from.
    top: usize,
    /// It is that source, not something in it.
    is_top: bool,
}

fn run(job: &Job, shared: &Shared) {
    let notify = &shared.notify;
    if job.gate().is_err() {
        job.set_phase(Phase::Cancelled);
        return;
    }
    job.set_phase(Phase::Counting);
    notify();
    let result = (|| {
        let items = plan(job, notify)?;
        job.set_phase(Phase::Copying);
        notify();
        // Before the copying: a flush tells of errors since this was opened.
        let disk = match &job.targets {
            Some(targets) => imp::Disk::of(targets.iter().filter_map(|t| t.parent())),
            None => imp::Disk::of([job.dest.as_path()]),
        };
        let copied = copy_all(job, &items, &shared.verify, notify)?;
        if job.kind == Kind::Move && copied.contains(&true) {
            job.set_phase(Phase::Removing);
            notify();
            let copies = items.iter().zip(&copied).filter(|(_, &ok)| ok);
            match disk.flush(copies.map(|(item, _)| item.to.as_path())) {
                Ok(()) => remove_originals(job, &items, &copied, notify)?,
                Err(e) => keep_originals(job, &items, &copied, &e, notify),
            }
        }
        Ok::<(), Stop>(())
    })();
    job.progress().current = None;
    job.set_phase(if result.is_ok() {
        Phase::Done
    } else {
        Phase::Cancelled
    });
}

/// Picks each source's name in the destination, renames what a move can
/// rename, and lists the rest.
fn plan(job: &Job, notify: &Notify) -> Result<Vec<Item>, Stop> {
    let mut items = Vec::new();
    let mut count = Count::default();
    // Names given to earlier sources, which are not on the disk yet: search
    // results can hold two items of one name.
    let mut taken = HashSet::new();
    for (top, source) in job.sources.iter().enumerate() {
        job.gate()?;
        let Some(name) = source.file_name() else {
            let e = io::Error::new(io::ErrorKind::InvalidInput, "not a file or folder");
            job.problem(top, source, &e, notify);
            continue;
        };
        let meta = match imp::metadata(source) {
            Ok(m) => m,
            Err(e) => {
                job.problem(top, source, &e, notify);
                continue;
            }
        };
        let exact = job.targets.as_ref().map(|t| t[top].as_path());
        let dest = exact.and_then(Path::parent).unwrap_or(&job.dest);
        if meta.dir && imp::inside(dest, source) {
            let e = io::Error::new(
                io::ErrorKind::InvalidInput,
                "a folder cannot go into itself",
            );
            job.problem(top, source, &e, notify);
            continue;
        }
        let same_folder = source.parent().is_some_and(|p| imp::same(p, &job.dest));
        let to = match exact {
            Some(to) => to.to_path_buf(),
            None => free_name(&job.dest, name, meta.dir, same_folder, &taken),
        };
        if job.kind == Kind::Move {
            match imp::rename(source, &to) {
                Ok(()) => {
                    job.files_done.fetch_add(1, Ordering::Relaxed);
                    job.made(top, &to);
                    continue;
                }
                Err(e) if imp::other_drive(&e) => {}
                Err(e) => {
                    job.problem(top, source, &e, notify);
                    continue;
                }
            }
        }
        if meta.link && meta.dir {
            let e = io::Error::other("links to folders are not copied");
            job.problem(top, source, &e, notify);
            continue;
        }
        taken.insert(imp::name_key(&to));
        count.add(&meta);
        items.push(Item {
            from: source.clone(),
            to: to.clone(),
            size: meta.size,
            dir: meta.dir,
            top,
            is_top: true,
        });
        if meta.dir {
            walk(job, top, source, &to, &mut items, &mut count, notify)?;
        }
        count.show(job);
    }
    count.show(job);
    Ok(items)
}

/// Files and bytes listed so far.
#[derive(Default)]
struct Count {
    files: u64,
    bytes: u64,
}

impl Count {
    fn add(&mut self, meta: &Meta) {
        if !meta.dir {
            self.files += 1;
            self.bytes += meta.size;
        }
    }

    /// Into the job's totals (with what a move renamed, already done).
    fn show(&self, job: &Job) {
        let mut p = job.progress();
        p.files_total = self.files + job.files_done.load(Ordering::Relaxed);
        p.bytes_total = self.bytes;
    }
}

/// Lists `from`'s contents into `items`, folders before what they hold.
fn walk(
    job: &Job,
    top: usize,
    from: &Path,
    to: &Path,
    items: &mut Vec<Item>,
    count: &mut Count,
    notify: &Notify,
) -> Result<(), Stop> {
    let mut folders = vec![(from.to_path_buf(), to.to_path_buf())];
    while let Some((from, to)) = folders.pop() {
        job.gate()?;
        let entries = match imp::list(&from) {
            Ok(e) => e,
            Err(e) => {
                job.problem(top, &from, &e, notify);
                continue;
            }
        };
        for (name, meta) in entries {
            let (f, t) = (from.join(&name), to.join(&name));
            let meta = match meta {
                Ok(m) => m,
                // The rest is copied all the same.
                Err(e) => {
                    job.progress().failed_files.push((f.clone(), t));
                    job.problem(top, &f, &e, notify);
                    continue;
                }
            };
            if meta.link && meta.dir {
                let e = io::Error::other("links to folders are not copied");
                job.problem(top, &f, &e, notify);
                continue;
            }
            count.add(&meta);
            let dir = meta.dir;
            items.push(Item {
                from: f.clone(),
                to: t.clone(),
                size: meta.size,
                dir,
                top,
                is_top: false,
            });
            if dir {
                folders.push((f, t));
            }
        }
        count.show(job);
    }
    Ok(())
}

/// Creates the folders, then copies the files: small ones several at a
/// time, then large ones. Returns which items copied (and checked) fine.
fn copy_all(
    job: &Job,
    items: &[Item],
    verify: &AtomicBool,
    notify: &Notify,
) -> Result<Vec<bool>, Stop> {
    let mut made = Vec::new();
    let result = copy_items(job, items, verify, notify, &mut made);
    // Also when cancelled. What is inside changes a folder's date and may
    // need writing to it: the innermost first, once all are filled.
    for &i in made.iter().rev() {
        imp::finish_dir(&items[i].from, &items[i].to, job.kind);
    }
    result
}

/// [`copy_all`]'s work; `dirs` gets the folders it created.
fn copy_items(
    job: &Job,
    items: &[Item],
    verify: &AtomicBool,
    notify: &Notify,
    dirs: &mut Vec<usize>,
) -> Result<Vec<bool>, Stop> {
    let mut ok = vec![false; items.len()];
    if verify.load(Ordering::Relaxed) {
        job.checking.store(true, Ordering::Relaxed);
    }
    // Folders not made, and what is in them: somebody else's folder may have
    // the name by now, and nothing goes into that.
    let mut not_made: HashSet<&Path> = HashSet::new();
    let skipped = |not_made: &HashSet<&Path>, item: &Item| {
        item.to.parent().is_some_and(|p| not_made.contains(p))
    };
    for (i, item) in items.iter().enumerate().filter(|(_, i)| i.dir) {
        job.gate()?;
        if skipped(&not_made, item) {
            not_made.insert(&item.to);
            continue;
        }
        match imp::create_dir(&item.from, &item.to) {
            Ok(()) => {
                ok[i] = true;
                dirs.push(i);
                if item.is_top {
                    job.made(item.top, &item.to);
                }
            }
            Err(e) => {
                not_made.insert(&item.to);
                job.problem(item.top, &item.to, &e, notify);
            }
        }
    }
    let small: Vec<usize> = (0..items.len())
        .filter(|&i| !items[i].dir && items[i].size < SMALL)
        .collect();
    let large: Vec<usize> = (0..items.len())
        .filter(|&i| !items[i].dir && items[i].size >= SMALL)
        .collect();
    let done: Vec<AtomicBool> = (0..items.len()).map(|_| AtomicBool::new(false)).collect();
    // `buf`: the copying thread's own, for all its files.
    let copy_one = |i: usize, buf: &mut Vec<u8>| -> Result<(), Stop> {
        job.gate()?;
        let item = &items[i];
        // Its folder could not be made (whose problem says so).
        if skipped(&not_made, item) {
            return Ok(());
        }
        job.progress().current = Some(item.from.clone());
        match imp::copy_file(&item.from, &item.to, buf, job) {
            Ok(()) => {}
            Err(_) if job.cancelled() => return Err(Stop),
            Err(e) => {
                let file = (item.from.clone(), item.to.clone());
                job.progress().failed_files.push(file);
                job.problem(item.top, &item.from, &e, notify);
                return Ok(());
            }
        }
        if item.is_top {
            job.made(item.top, &item.to);
        }
        job.files_done.fetch_add(1, Ordering::Relaxed);
        if verify.load(Ordering::Relaxed) {
            // Turned on during the job: the rest is checked, and counted.
            job.checking.store(true, Ordering::Relaxed);
            match same_content(&item.from, &item.to, job) {
                Ok(true) => {
                    job.verified.fetch_add(1, Ordering::Relaxed);
                }
                Ok(false) => {
                    let e = io::Error::other("the copy differs from the original");
                    job.problem(item.top, &item.to, &e, notify);
                    return Ok(());
                }
                Err(_) if job.cancelled() => return Err(Stop),
                Err(e) => {
                    job.problem(item.top, &item.to, &e, notify);
                    return Ok(());
                }
            }
        }
        done[i].store(true, Ordering::Relaxed);
        Ok(())
    };
    let next = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    // A hard disk seeking between several files is slower than one at a time.
    let spinning = crate::is_spinning_root(&job.dest)
        || job
            .sources
            .first()
            .is_some_and(|s| crate::is_spinning_root(s));
    let threads = if spinning { 1 } else { SMALL_THREADS };
    thread::scope(|s| {
        for _ in 0..threads.min(small.len()) {
            s.spawn(|| {
                let mut buf = Vec::new();
                while let Some(&i) = small.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if copy_one(i, &mut buf).is_err() {
                        stopped.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            });
        }
    });
    if stopped.load(Ordering::Relaxed) {
        return Err(Stop);
    }
    let mut buf = Vec::new();
    for i in large {
        copy_one(i, &mut buf)?;
    }
    for (i, d) in done.iter().enumerate() {
        if d.load(Ordering::Relaxed) {
            ok[i] = true;
        }
    }
    Ok(ok)
}

/// A move across drives: deletes each original that copied fine, then the
/// folders left empty (deepest first).
fn remove_originals(
    job: &Job,
    items: &[Item],
    copied: &[bool],
    notify: &Notify,
) -> Result<(), Stop> {
    for (item, &ok) in items.iter().zip(copied) {
        if item.dir || !ok {
            continue;
        }
        job.gate()?;
        if let Err(e) = imp::remove_file(&item.from) {
            job.problem(item.top, &item.from, &e, notify);
        }
    }
    let mut dirs: Vec<&Item> = items.iter().filter(|i| i.dir).collect();
    dirs.sort_by_key(|i| std::cmp::Reverse(i.from.components().count()));
    for item in dirs {
        // A folder that still holds something (a file that failed) stays,
        // without another problem: the file's own says why.
        if !job.top_failed(item.top) {
            if let Err(e) = imp::remove_dir(&item.from) {
                job.problem(item.top, &item.from, &e, notify);
            }
        } else {
            let _ = imp::remove_dir(&item.from);
        }
    }
    Ok(())
}

/// A move across drives whose copies may not have reached the disk: nothing
/// is deleted, and each source says why.
fn keep_originals(job: &Job, items: &[Item], copied: &[bool], e: &io::Error, notify: &Notify) {
    let mut last = None;
    for (item, _) in items.iter().zip(copied).filter(|(_, &ok)| ok) {
        // Items are in the order of their sources.
        if last.replace(item.top) != Some(item.top) {
            let e = io::Error::new(
                e.kind(),
                format!("the original is kept, its copy could not be written to the disk: {e}"),
            );
            job.problem(item.top, &job.sources[item.top], &e, notify);
        }
    }
}

/// Reads `copy` back (from the disk, not the cache) and compares it with
/// `original`.
fn same_content(original: &Path, copy: &Path, job: &Job) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    if let Some(target) = linux::link_target(original) {
        return Ok(linux::link_target(copy) == Some(target));
    }
    let mut a = imp::open_read(original, false)?;
    let mut b = imp::open_read(copy, true)?;
    let mut buf_a = vec![0u8; CHUNK];
    // Unbuffered reads need a buffer aligned to the sector size.
    let mut raw_b = vec![0u8; CHUNK + 4096];
    let at = raw_b.as_ptr().align_offset(4096).min(4096);
    let buf_b = &mut raw_b[at..at + CHUNK];
    loop {
        if job.gate().is_err() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = fill(&mut a, &mut buf_a, false)?;
        let m = fill(&mut b, buf_b, true)?;
        if n != m || buf_a[..n] != buf_b[..m] {
            return Ok(false);
        }
        job.checked_bytes.fetch_add(n as u64, Ordering::Relaxed);
        if n < CHUNK {
            return Ok(true);
        }
    }
}

/// Reads until `buf` is full or the file ends. Unbuffered (`aligned`), a
/// short read is the end: reading on would start at an unaligned offset.
fn fill(f: &mut impl io::Read, buf: &mut [u8], aligned: bool) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) if aligned && k < buf.len() - n => return Ok(n + k),
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// `name` in `dest`, or the first free "name (2)", "name (3)"... (" - Copy"
/// first when copying into the same folder, as Explorer does). Not one of
/// `taken` ([`imp::name_key`]) either.
fn free_name(
    dest: &Path,
    name: &OsStr,
    dir: bool,
    same_folder: bool,
    taken: &HashSet<OsString>,
) -> PathBuf {
    let is_free = |p: &Path| !taken.contains(&imp::name_key(p)) && !imp::exists(p);
    let (stem, ext) = split_ext(name, dir);
    let make = |n: u32| {
        let mut s = stem.clone();
        if same_folder {
            s.push(" - Copy");
        }
        if n > 1 {
            s.push(format!(" ({n})"));
        }
        s.push(&ext);
        dest.join(s)
    };
    let first = if same_folder {
        make(1)
    } else {
        dest.join(name)
    };
    if is_free(&first) {
        return first;
    }
    (2..10_000)
        .map(make)
        .find(|p| is_free(p))
        .unwrap_or_else(|| make(10_000))
}

/// "report.final.pdf" → ("report.final", ".pdf"); folders and names with no
/// dot, or only a leading one (".gitignore"), keep it all.
fn split_ext(name: &OsStr, dir: bool) -> (OsString, OsString) {
    if dir {
        return (name.to_owned(), OsString::new());
    }
    let path = Path::new(name);
    match (path.file_stem(), path.extension()) {
        (Some(stem), Some(ext)) if !stem.is_empty() => {
            let mut e = OsString::from(".");
            e.push(ext);
            (stem.to_owned(), e)
        }
        _ => (name.to_owned(), OsString::new()),
    }
}

/// What the plan needs to know of a path, without following a link.
struct Meta {
    dir: bool,
    link: bool,
    size: u64,
}

/// Renames without ever replacing what is at `to` (a change of case only is
/// the same file, and allowed). Blocks: off the UI thread.
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    imp::rename(from, to)
}

// The copy queue's own thread, never the UI thread: these are the file
// system calls it makes.
#[allow(clippy::disallowed_methods)]
mod imp {
    #[cfg(not(windows))]
    use super::Job;
    #[cfg(not(target_os = "linux"))]
    use super::Kind;
    use super::Meta;
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;

    #[cfg(target_os = "linux")]
    pub use super::linux::{create_dir, finish_dir, metadata};

    #[cfg(not(target_os = "linux"))]
    pub fn metadata(path: &Path) -> io::Result<Meta> {
        let m = std::fs::symlink_metadata(path)?;
        let link = m.file_type().is_symlink();
        // A link to a folder reports itself as one only through its target.
        let dir = m.is_dir() || (link && std::fs::metadata(path).is_ok_and(|t| t.is_dir()));
        Ok(Meta {
            dir,
            link,
            size: if dir { 0 } else { m.len() },
        })
    }

    /// The names in `dir`, each with its details or why there are none.
    pub fn list(dir: &Path) -> io::Result<Vec<(OsString, io::Result<Meta>)>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            out.push((entry.file_name(), metadata(&entry.path())));
        }
        Ok(out)
    }

    /// `path` as the file system compares names: ignoring case on Windows.
    pub fn name_key(path: &Path) -> OsString {
        if cfg!(windows) {
            // Good enough to tell names apart; never used as a path.
            path.as_os_str().to_string_lossy().to_lowercase().into()
        } else {
            path.as_os_str().to_owned()
        }
    }

    pub fn exists(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }

    #[cfg(not(target_os = "linux"))]
    pub fn create_dir(_from: &Path, to: &Path) -> io::Result<()> {
        std::fs::create_dir(to)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn finish_dir(_from: &Path, _to: &Path, _kind: Kind) {}

    pub fn remove_dir(path: &Path) -> io::Result<()> {
        std::fs::remove_dir(path)
    }

    /// Deletes a file, read-only or not.
    pub fn remove_file(path: &Path) -> io::Result<()> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let meta = std::fs::symlink_metadata(path)?;
                let mut perms = meta.permissions();
                if !perms.readonly() {
                    return Err(e);
                }
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                std::fs::set_permissions(path, perms)?;
                std::fs::remove_file(path)
            }
            other => other,
        }
    }

    /// `inner` is `outer` or below it (by name, ignoring case).
    pub fn inside(inner: &Path, outer: &Path) -> bool {
        let lower = |p: &Path| p.as_os_str().to_string_lossy().to_lowercase();
        let (i, o) = (lower(inner), lower(outer));
        let o = o.trim_end_matches(['\\', '/']);
        i == o || i.starts_with(&format!("{o}\\")) || i.starts_with(&format!("{o}/"))
    }

    pub fn same(a: &Path, b: &Path) -> bool {
        inside(a, b) && inside(b, a)
    }

    pub fn open_read(path: &Path, from_disk: bool) -> io::Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows::Win32::Storage::FileSystem::{
                FILE_FLAG_NO_BUFFERING, FILE_FLAG_SEQUENTIAL_SCAN,
            };
            let flags = if from_disk {
                FILE_FLAG_NO_BUFFERING.0
            } else {
                FILE_FLAG_SEQUENTIAL_SCAN.0
            };
            options.custom_flags(flags);
        }
        let file = options.open(path)?;
        #[cfg(target_os = "linux")]
        if from_disk {
            // Pages not written yet stay in the cache: written out first,
            // then dropped, so what is read next comes from the disk.
            file.sync_data()?;
            rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed)?;
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = from_disk;
        Ok(file)
    }

    /// The file systems copies go to, for writing them out to the disk.
    pub struct Disk {
        /// One open folder on each; None if one could not be opened.
        #[cfg(target_os = "linux")]
        folders: Option<Vec<std::fs::File>>,
    }

    impl Disk {
        #[cfg(target_os = "linux")]
        pub fn of<'a>(dests: impl IntoIterator<Item = &'a Path>) -> Self {
            use std::os::unix::fs::MetadataExt;
            let mut seen = std::collections::HashSet::new();
            let mut folders = Vec::new();
            let mut last = None;
            for dest in dests {
                if last.replace(dest) == Some(dest) {
                    continue;
                }
                let opened = std::fs::File::open(dest).and_then(|f| Ok((f.metadata()?.dev(), f)));
                match opened {
                    Ok((dev, folder)) if seen.insert(dev) => folders.push(folder),
                    Ok(_) => {}
                    Err(_) => return Self { folders: None },
                }
            }
            Self {
                folders: Some(folders),
            }
        }

        #[cfg(not(target_os = "linux"))]
        pub fn of<'a>(_dests: impl IntoIterator<Item = &'a Path>) -> Self {
            Self {}
        }

        /// Waits until everything written there is on the disk; an error if
        /// something was not, since [`Self::of`]. `copies` one by one where
        /// a folder could not be opened.
        #[cfg(target_os = "linux")]
        pub fn flush<'a>(&self, copies: impl Iterator<Item = &'a Path>) -> io::Result<()> {
            if let Some(folders) = &self.folders {
                for folder in folders {
                    rustix::fs::syncfs(folder)?;
                }
                return Ok(());
            }
            for copy in copies {
                std::fs::File::open(copy)?.sync_all()?;
            }
            Ok(())
        }

        /// Windows writes copies out by itself; File Explorer's moves do not
        /// wait for it either.
        #[cfg(not(target_os = "linux"))]
        pub fn flush<'a>(&self, _copies: impl Iterator<Item = &'a Path>) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(windows)]
    pub use super::win::{copy_file, other_drive, rename};

    /// Renames without replacing anything.
    #[cfg(not(windows))]
    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        // At once: between a look and a plain rename, another program could
        // make the name. Some file systems (network shares) and old kernels
        // cannot, and refuse: there it is looked first.
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{renameat_with, RenameFlags, CWD};
            use rustix::io::Errno;
            match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
                Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {}
                Err(Errno::EXIST) => return Err(taken()),
                done => return Ok(done?),
            }
        }
        look_then_rename(from, to)
    }

    #[cfg(not(windows))]
    fn taken() -> io::Error {
        io::Error::new(io::ErrorKind::AlreadyExists, "the name is taken")
    }

    /// For file systems that cannot do both at once.
    #[cfg(not(windows))]
    pub fn look_then_rename(from: &Path, to: &Path) -> io::Result<()> {
        if exists(to) {
            return Err(taken());
        }
        std::fs::rename(from, to)
    }

    #[cfg(not(windows))]
    pub fn other_drive(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::CrossesDevices
    }

    #[cfg(target_os = "linux")]
    pub fn copy_file(from: &Path, to: &Path, buf: &mut Vec<u8>, job: &Job) -> io::Result<()> {
        super::linux::copy_file(from, to, buf, job)
    }

    /// Copies in chunks, counting bytes and stopping when paused or
    /// cancelled.
    #[cfg(not(any(windows, target_os = "linux")))]
    pub fn copy_file(from: &Path, to: &Path, buf: &mut Vec<u8>, job: &Job) -> io::Result<()> {
        use std::io::{Read, Write};
        use std::sync::atomic::Ordering;
        let mut src = std::fs::File::open(from)?;
        let mut dst = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)?;
        buf.resize(super::CHUNK, 0);
        let result = (|| loop {
            if job.gate().is_err() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let n = src.read(buf)?;
            if n == 0 {
                return dst.flush();
            }
            dst.write_all(&buf[..n])?;
            job.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
        })();
        if result.is_err() {
            drop(dst);
            let _ = std::fs::remove_file(to);
        }
        let perms = std::fs::metadata(from)?.permissions();
        let _ = std::fs::set_permissions(to, perms);
        result
    }
}

#[cfg(windows)]
mod win {
    use super::Job;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_NOT_SAME_DEVICE, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CopyFileExW, MoveFileExW, COPYFILE_FLAGS, COPYPROGRESSROUTINE_PROGRESS,
        COPY_FILE_COPY_SYMLINK, COPY_FILE_FAIL_IF_EXISTS, LPPROGRESS_ROUTINE_CALLBACK_REASON,
        MOVE_FILE_FLAGS, PROGRESS_CANCEL, PROGRESS_CONTINUE,
    };

    /// `path` as a NUL-terminated wide string, with `\\?\` so long paths work.
    fn wide(path: &Path) -> Vec<u16> {
        let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
        let starts = |p: &str| {
            let p: Vec<u16> = p.encode_utf16().collect();
            raw.starts_with(&p)
        };
        let mut out: Vec<u16> = if starts(r"\\?\") || starts(r"\\.\") {
            Vec::new()
        } else if starts(r"\\") {
            r"\\?\UNC".encode_utf16().collect()
        } else if raw.get(1) == Some(&u16::from(b':')) {
            r"\\?\".encode_utf16().collect()
        } else {
            Vec::new()
        };
        // `\\server\share` loses one of its leading backslashes after UNC.
        if out.len() == 7 {
            out.extend_from_slice(&raw[1..]);
        } else {
            out.extend_from_slice(&raw);
        }
        out.push(0);
        out
    }

    /// What the progress callback works with.
    struct Ctx<'a> {
        job: &'a Job,
        last: u64,
    }

    unsafe extern "system" fn progress(
        _total_size: i64,
        transferred: i64,
        _stream_size: i64,
        _stream_transferred: i64,
        _stream: u32,
        _reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
        _src: HANDLE,
        _dst: HANDLE,
        data: *const core::ffi::c_void,
    ) -> COPYPROGRESSROUTINE_PROGRESS {
        // SAFETY: `data` is the `Ctx` that `copy_file` passed to
        // CopyFileExW, alive on its stack for the whole call, and only this
        // callback (on the same thread) touches it meanwhile.
        let ctx = unsafe { &mut *(data as *mut Ctx<'_>) };
        let transferred = transferred.max(0) as u64;
        let delta = transferred.saturating_sub(ctx.last);
        ctx.last = transferred;
        ctx.job.bytes_done.fetch_add(delta, Ordering::Relaxed);
        // Pausing waits right here, inside the file.
        match ctx.job.gate() {
            Ok(()) => PROGRESS_CONTINUE,
            Err(_) => PROGRESS_CANCEL,
        }
    }

    /// `_buf`: CopyFileExW has its own.
    pub fn copy_file(from: &Path, to: &Path, _buf: &mut Vec<u8>, job: &Job) -> io::Result<()> {
        let (src, dst) = (wide(from), wide(to));
        // Skipping the cache (COPY_FILE_NO_BUFFERING) was slower on a hard
        // disk: 22.8 s against 17.4 s for 1 GB (docs/BENCHMARKS.md).
        let flags = COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_COPY_SYMLINK;
        let mut ctx = Ctx { job, last: 0 };
        // SAFETY: both strings are NUL-terminated and outlive the call; the
        // callback's data pointer is `ctx`, which outlives the call and is
        // used only by the callback, as `progress` expects.
        let result = unsafe {
            CopyFileExW(
                PCWSTR(src.as_ptr()),
                PCWSTR(dst.as_ptr()),
                Some(progress),
                Some(&mut ctx as *mut Ctx<'_> as *const core::ffi::c_void),
                None,
                COPYFILE_FLAGS(flags.0),
            )
        };
        result.map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
    }

    /// Renames without replacing anything (same drive only).
    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let (src, dst) = (wide(from), wide(to));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        unsafe {
            MoveFileExW(
                PCWSTR(src.as_ptr()),
                PCWSTR(dst.as_ptr()),
                MOVE_FILE_FLAGS(0),
            )
        }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
    }

    pub fn other_drive(e: &io::Error) -> bool {
        e.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE.0 as i32)
    }

    #[cfg(test)]
    mod tests {
        use super::wide;
        use std::path::Path;

        #[test]
        fn long_path_prefixes() {
            let w = |p: &str| String::from_utf16_lossy(&wide(Path::new(p))[..]);
            assert_eq!(w(r"C:\a"), "\\\\?\\C:\\a\0");
            assert_eq!(w(r"\\server\share\a"), "\\\\?\\UNC\\server\\share\\a\0");
            assert_eq!(w(r"\\?\C:\a"), "\\\\?\\C:\\a\0");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::disallowed_methods)]
    mod files {
        use std::path::{Path, PathBuf};

        pub fn temp(tag: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "crowbar-queue-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        pub fn write(path: &Path, bytes: &[u8]) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }

        pub fn read(path: &Path) -> Vec<u8> {
            std::fs::read(path).unwrap()
        }

        pub fn exists(path: &Path) -> bool {
            path.exists()
        }

        pub fn clean_file(path: &Path) {
            std::fs::remove_file(path).unwrap();
        }

        pub fn clean(dir: &Path) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    use files::*;

    fn wait(q: &CopyQueue, id: JobId) -> JobView {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let job = q.jobs().into_iter().find(|j| j.id == id).unwrap();
            if job.phase.ended() || Instant::now() > until {
                return job;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// What an ended job made.
    fn made(q: &CopyQueue, id: JobId) -> Vec<(PathBuf, PathBuf)> {
        q.watch(id).unwrap().outcome().unwrap().made
    }

    /// src/{a.txt, big.bin, sub/b.txt, sub/deep/c.txt}
    fn tree(root: &Path) -> PathBuf {
        let src = root.join("src");
        write(&src.join("a.txt"), b"alpha");
        let big: Vec<u8> = (0..3 * SMALL as usize)
            .map(|i| (i * 7 % 251) as u8)
            .collect();
        write(&src.join("big.bin"), &big);
        write(&src.join("sub").join("b.txt"), b"beta");
        write(&src.join("sub").join("deep").join("c.txt"), b"gamma");
        src
    }

    #[test]
    fn copies_a_tree_and_checks_it() {
        let root = temp("copy");
        let src = tree(&root);
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        q.set_verify(true);
        let id = q.add(Kind::Copy, vec![src.clone()], dest.clone());
        let job = wait(&q, id);
        assert_eq!(job.phase, Phase::Done);
        assert!(job.problems.is_empty(), "{:?}", job.problems);
        assert_eq!((job.files_total, job.files_done, job.verified), (4, 4, 4));
        assert_eq!(job.bytes_done, job.bytes_total);
        let out = dest.join("src");
        assert_eq!(made(&q, id), [(src.clone(), out.clone())]);
        assert_eq!(read(&out.join("sub").join("deep").join("c.txt")), b"gamma");
        assert_eq!(read(&out.join("big.bin")), read(&src.join("big.bin")));
        // Again: the name is taken, so " (2)"; nothing is overwritten.
        let again = wait(&q, q.add(Kind::Copy, vec![src.clone()], dest.clone()));
        assert_eq!(made(&q, again.id), [(src.clone(), dest.join("src (2)"))]);
        assert!(exists(&src.join("a.txt")));
        clean(&root);
    }

    #[test]
    fn a_copy_into_its_own_folder_is_named_like_explorer() {
        let root = temp("same");
        write(&root.join("report.final.pdf"), b"pdf");
        let q = CopyQueue::start(|| {}).unwrap();
        let file = root.join("report.final.pdf");
        let one = wait(&q, q.add(Kind::Copy, vec![file.clone()], root.clone()));
        let two = wait(&q, q.add(Kind::Copy, vec![file.clone()], root.clone()));
        let copy = |name: &str| [(file.clone(), root.join(name))];
        assert_eq!(made(&q, one.id), copy("report.final - Copy.pdf"));
        assert_eq!(made(&q, two.id), copy("report.final - Copy (2).pdf"));
        clean(&root);
    }

    #[test]
    fn moves_rename_and_leave_nothing_behind() {
        let root = temp("move");
        let src = tree(&root);
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        let job = wait(&q, q.add(Kind::Move, vec![src.clone()], dest.clone()));
        assert_eq!(job.phase, Phase::Done);
        assert!(job.problems.is_empty(), "{:?}", job.problems);
        assert!(!exists(&src));
        assert_eq!(read(&dest.join("src").join("sub").join("b.txt")), b"beta");
        clean(&root);
    }

    /// At once where the file system can, and by looking first where not.
    #[cfg(target_os = "linux")]
    #[allow(clippy::disallowed_methods)] // Test setup and checks.
    #[test]
    fn renames_never_replace() {
        let root = temp("noreplace");
        let at = |name: &str| root.join(name);
        write(&at("taken"), b"old");
        std::os::unix::fs::symlink("nowhere", at("broken")).unwrap();
        for rename in [imp::rename, imp::look_then_rename] {
            write(&at("a"), b"new");
            for to in ["taken", "broken"] {
                let e = rename(&at("a"), &at(to)).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
            }
            rename(&at("a"), &at("b")).unwrap();
            assert_eq!(read(&at("b")), b"new");
            clean_file(&at("b"));
            // What the callers go by is told apart.
            let e = rename(&at("gone"), &at("b")).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound);
        }
        assert_eq!(read(&at("taken")), b"old");
        clean(&root);
    }

    /// A folder on another file system than the temporary one, if there is
    /// one here.
    #[cfg(target_os = "linux")]
    fn other_disk(tag: &str) -> Option<PathBuf> {
        use std::os::linux::fs::MetadataExt;
        let dev = |p: &Path| p.metadata().map(|m| m.st_dev()).ok();
        let here = dev(&std::env::temp_dir())?;
        ["/dev/shm", "/var/tmp"]
            .into_iter()
            .map(Path::new)
            .find(|p| dev(p).is_some_and(|d| d != here))
            .map(|p| {
                let dir = p.join(format!("crowbar-queue-{tag}-{}", std::process::id()));
                clean(&dir);
                write(&dir.join("keep.txt"), b"x");
                dir
            })
    }

    /// A folder on another disk, or on this one if there is no other.
    fn other_disk_or(root: &Path, tag: &str) -> PathBuf {
        #[cfg(target_os = "linux")]
        if let Some(dir) = other_disk(tag) {
            return dir;
        }
        let _ = tag;
        let dir = root.join("other");
        write(&dir.join("keep.txt"), b"x");
        dir
    }

    /// What cannot be looked at (all in a folder of mode `r--`) is told one
    /// by one, and Retry brings just that.
    #[cfg(target_os = "linux")]
    #[allow(clippy::disallowed_methods)] // Test setup.
    #[test]
    fn an_unreadable_entry_does_not_skip_its_folder() {
        use std::os::unix::fs::PermissionsExt;
        if crate::is_root() {
            return; // may read everything
        }
        let root = temp("unreadable");
        let src = tree(&root);
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let deep = src.join("sub").join("deep");
        let mode = |dir: &Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(&deep, 0o400);
        let q = CopyQueue::start(|| {}).unwrap();
        let job = wait(&q, q.add(Kind::Copy, vec![src.clone()], dest.clone()));
        mode(&deep, 0o700);
        let problems: Vec<_> = job.problems.iter().map(|p| p.path.clone()).collect();
        assert_eq!(problems, [deep.join("c.txt")]);
        let out = dest.join("src").join("sub");
        assert_eq!(read(&out.join("b.txt")), b"beta");
        assert!(exists(&out.join("deep")));
        // The copy has the original's permissions.
        mode(&out.join("deep"), 0o700);
        let again = wait(&q, q.retry(job.id).unwrap());
        assert!(again.problems.is_empty(), "{:?}", again.problems);
        assert_eq!(read(&out.join("deep").join("c.txt")), b"gamma");
        clean(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn moves_between_disks_copy_check_and_then_delete() {
        let Some(dest) = other_disk("across") else {
            return;
        };
        let root = temp("across");
        let src = tree(&root);
        let q = CopyQueue::start(|| {}).unwrap();
        q.set_verify(true);
        let job = wait(&q, q.add(Kind::Move, vec![src.clone()], dest.clone()));
        assert_eq!(job.phase, Phase::Done);
        assert!(job.problems.is_empty(), "{:?}", job.problems);
        assert_eq!((job.files_done, job.verified), (4, 4));
        assert!(!exists(&src));
        assert_eq!(read(&dest.join("src/sub/deep/c.txt")), b"gamma");
        clean(&root);
        clean(&dest);
    }

    /// What a copy keeps on Linux: dates, permissions, attributes, links.
    #[cfg(target_os = "linux")]
    #[allow(clippy::disallowed_methods)] // Test setup and checks.
    #[test]
    fn copies_and_moves_keep_what_belongs_to_the_files() {
        use std::fs;
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let root = temp("keeps");
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let make = |name: &str| {
            let src = root.join(name);
            write(&src.join("tool.sh"), b"#!/bin/sh");
            write(&src.join("inner").join("x"), b"x");
            symlink("tool.sh", src.join("to-file")).unwrap();
            symlink("inner", src.join("to-folder")).unwrap();
            symlink("not/there", src.join("broken")).unwrap();
            let tagged = rustix::fs::setxattr(
                src.join("tool.sh"),
                "user.xdg.tags",
                b"red",
                rustix::fs::XattrFlags::empty(),
            )
            .is_ok();
            let date = |p: &Path, mode| {
                let f = fs::File::open(p).unwrap();
                f.set_modified(old).unwrap();
                f.set_permissions(fs::Permissions::from_mode(mode)).unwrap();
            };
            date(&src.join("tool.sh"), 0o750);
            // Read-only: filled before it gets its permissions.
            date(&src.join("inner"), 0o500);
            date(&src, 0o700);
            (src, tagged)
        };
        let check = |out: &Path, tagged: bool| {
            let meta = |p: &str| fs::symlink_metadata(out.join(p)).unwrap();
            assert_eq!(meta("tool.sh").mode() & 0o7777, 0o750);
            assert_eq!(meta("tool.sh").modified().unwrap(), old);
            assert_eq!(meta("inner").mode() & 0o7777, 0o500);
            assert_eq!(meta("inner").modified().unwrap(), old);
            assert_eq!(meta("").mode() & 0o7777, 0o700);
            assert_eq!(meta("").modified().unwrap(), old);
            for (link, to) in [
                ("to-file", "tool.sh"),
                ("to-folder", "inner"),
                ("broken", "not/there"),
            ] {
                assert_eq!(fs::read_link(out.join(link)).unwrap(), Path::new(to));
            }
            if tagged {
                let mut tag = [0u8; 8];
                let n = rustix::fs::getxattr(out.join("tool.sh"), "user.xdg.tags", &mut tag[..]);
                assert_eq!(&tag[..n.unwrap()], b"red");
            }
            // So that it can be deleted.
            let open = fs::Permissions::from_mode(0o700);
            fs::set_permissions(out.join("inner"), open).unwrap();
        };
        let q = CopyQueue::start(|| {}).unwrap();
        q.set_verify(true);
        let (src, tagged) = make("src");
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let job = wait(&q, q.add(Kind::Copy, vec![src.clone()], dest.clone()));
        assert!(job.problems.is_empty(), "{:?}", job.problems);
        check(&dest.join("src"), tagged);
        // The original's links and folders are as they were.
        check(&src, tagged);
        if let Some(disk) = other_disk("keeps") {
            let job = wait(&q, q.add(Kind::Move, vec![src.clone()], disk.clone()));
            assert!(job.problems.is_empty(), "{:?}", job.problems);
            let out = disk.join("src");
            assert_eq!(
                fs::read_link(out.join("to-folder")).unwrap(),
                Path::new("inner")
            );
            assert_eq!(
                fs::metadata(out.join("tool.sh"))
                    .unwrap()
                    .modified()
                    .unwrap(),
                old
            );
            assert!(!exists(&src) && exists(&dest.join("src/inner/x")));
            clean(&disk);
        }
        clean(&root);
    }

    /// A pipe is reported, not waited for: the queue goes on.
    #[cfg(target_os = "linux")]
    #[test]
    fn pipes_do_not_stop_the_queue() {
        let root = temp("pipe");
        let src = tree(&root);
        let mode = rustix::fs::Mode::from_raw_mode(0o600);
        rustix::fs::mknodat(
            rustix::fs::CWD,
            src.join("pipe"),
            rustix::fs::FileType::Fifo,
            mode,
            0,
        )
        .unwrap();
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        let job = wait(&q, q.add(Kind::Copy, vec![src.clone()], dest.clone()));
        assert_eq!((job.phase, job.problem_count), (Phase::Done, 1));
        assert_eq!(job.problems[0].path, src.join("pipe"));
        assert_eq!(read(&dest.join("src/sub/b.txt")), b"beta");
        clean(&root);
    }

    /// The kernel copies, or shares the blocks; whatever it leaves is read and
    /// written. Sizes around a step, and a buffer used before by a longer file.
    #[cfg(target_os = "linux")]
    #[test]
    fn copies_are_whole_whatever_the_size() {
        let root = temp("sizes");
        let src = root.join("src");
        let sizes = [3 * CHUNK + 5, CHUNK + 1, CHUNK, CHUNK - 1, 4097, 1, 0];
        for (i, &size) in sizes.iter().enumerate() {
            let bytes: Vec<u8> = (0..size).map(|b| (b * 7 % 251 + i) as u8).collect();
            write(&src.join(i.to_string()), &bytes);
        }
        let q = CopyQueue::start(|| {}).unwrap();
        write(&root.join("dest").join("keep.txt"), b"x");
        let job = wait(&q, q.add(Kind::Copy, vec![src.clone()], root.join("dest")));
        assert_eq!(job.problem_count, 0, "{:?}", job.problems);
        assert_eq!(job.bytes_done, sizes.iter().sum::<usize>() as u64);
        for i in 0..sizes.len() {
            let i = i.to_string();
            let copy = root.join("dest").join("src").join(&i);
            assert!(read(&copy) == read(&src.join(&i)), "file {i}");
        }
        clean(&root);
    }

    /// Files of /proc say 0 bytes, those of /sys 4096: what they hold only
    /// reading tells.
    #[cfg(target_os = "linux")]
    #[test]
    fn files_that_do_not_know_their_size_are_copied_whole() {
        let root = temp("proc");
        let q = CopyQueue::start(|| {}).unwrap();
        for file in [
            "/proc/version",
            "/sys/kernel/mm/transparent_hugepage/enabled",
        ] {
            let file = Path::new(file);
            if !exists(file) {
                continue;
            }
            let job = wait(&q, q.add(Kind::Copy, vec![file.into()], root.clone()));
            assert_eq!(job.problem_count, 0, "{:?}", job.problems);
            let copy = read(&root.join(file.file_name().unwrap()));
            assert!(!copy.is_empty() && copy == read(file), "{}", file.display());
        }
        clean(&root);
    }

    /// Copies that did not reach the disk: every original stays, and each
    /// source says so once.
    #[test]
    fn originals_stay_when_the_copies_could_not_be_written_out() {
        let job = Job::new(
            1,
            Kind::Move,
            vec!["/s/a".into(), "/s/b".into(), "/s/c".into()],
            "/d".into(),
        );
        let item = |from: &str, top| Item {
            from: from.into(),
            to: "/d/x".into(),
            size: 1,
            dir: false,
            top,
            is_top: false,
        };
        let items = [
            item("/s/a/1", 0),
            item("/s/a/2", 0),
            item("/s/b", 1),
            item("/s/c", 2),
        ];
        let notify: Notify = Arc::new(|| {});
        let e = io::Error::other("input/output error");
        keep_originals(&job, &items, &[true, true, false, true], &e, &notify);
        let view = job.view();
        assert_eq!(job.progress().failed, BTreeSet::from([0, 2]));
        assert!(view.problems[0].what.contains("original is kept"));
    }

    #[test]
    fn a_folder_cannot_go_into_itself() {
        let root = temp("itself");
        let src = tree(&root);
        let q = CopyQueue::start(|| {}).unwrap();
        let job = wait(&q, q.add(Kind::Copy, vec![src.clone()], src.join("sub")));
        assert_eq!(job.problem_count, 1);
        assert_eq!(q.failed_sources(job.id), std::slice::from_ref(&src));
        assert!(!exists(&src.join("sub").join("src")));
        clean(&root);
    }

    #[test]
    fn missing_files_are_reported_and_the_rest_copied() {
        let root = temp("missing");
        let src = tree(&root);
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        let gone = root.join("not-there.txt");
        let job = wait(
            &q,
            q.add(
                Kind::Copy,
                vec![gone.clone(), src.join("a.txt")],
                dest.clone(),
            ),
        );
        assert_eq!(job.phase, Phase::Done);
        assert_eq!(q.failed_sources(job.id), [gone]);
        assert_eq!(read(&dest.join("a.txt")), b"alpha");
        clean(&root);
    }

    /// A file another program holds without sharing is reported as in use,
    /// with who holds it (here, this test).
    #[cfg(windows)]
    #[test]
    fn files_in_use_name_who_holds_them() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = temp("in-use");
        let src = tree(&root);
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        #[allow(clippy::disallowed_methods)] // Test setup.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(src.join("a.txt"))
            .unwrap();
        let q = CopyQueue::start(|| {}).unwrap();
        let job = wait(&q, q.add(Kind::Copy, vec![src.join("a.txt")], dest.clone()));
        let p = &job.problems[0];
        assert!(p.in_use && !p.denied, "{p:?}");
        assert_eq!(p.in_use_by.len(), 1, "{p:?}");
        drop(held);
        clean(&root);
    }

    #[test]
    fn paused_jobs_wait_and_cancelled_ones_stop() {
        let root = temp("pause");
        let src = tree(&root);
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        // Paused before it starts: nothing happens until resumed.
        let id = q.add(Kind::Copy, vec![src.clone()], dest.clone());
        q.set_paused(id, true);
        let later = q.add(Kind::Copy, vec![src.join("a.txt")], dest.clone());
        thread::sleep(Duration::from_millis(100));
        let held = q.jobs();
        assert!(held.iter().all(|j| !j.phase.ended()), "the queue waits");
        assert_eq!(held[0].files_done, 0);
        q.set_paused(id, false);
        assert_eq!(wait(&q, id).phase, Phase::Done);
        assert_eq!(wait(&q, later).phase, Phase::Done);
        // Cancelled while paused: it ends, having copied nothing more.
        let id = q.add(Kind::Copy, vec![src.clone()], dest.clone());
        q.set_paused(id, true);
        q.cancel(id);
        assert_eq!(wait(&q, id).phase, Phase::Cancelled);
        q.clear_ended();
        assert!(q.jobs().is_empty());
        clean(&root);
    }

    /// Every frame takes a snapshot: it must not copy lists as long as the
    /// job's.
    #[test]
    fn snapshots_share_the_long_lists() {
        let root = temp("shared");
        let q = CopyQueue::start(|| {}).unwrap();
        let gone = vec![root.join("not-there"); 3];
        let id = q.add(Kind::Copy, gone, root.join("dest"));
        let (one, two) = (wait(&q, id), wait(&q, id));
        assert_eq!((one.sources.len(), one.problems.len()), (3, 3));
        assert!(Arc::ptr_eq(&one.sources, &two.sources));
        assert!(Arc::ptr_eq(&one.problems, &two.problems));
        clean(&root);
    }

    /// Undo needs what a job made, also when it ended and was dismissed
    /// before anybody looked.
    #[test]
    fn what_a_job_made_outlives_its_dismissal() {
        let root = temp("outlives");
        let src = tree(&root);
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        let id = q.add(Kind::Copy, vec![src.clone()], dest.clone());
        q.set_paused(id, true);
        let watch = q.watch(id).unwrap();
        assert!(watch.outcome().is_none(), "it has not ended");
        q.set_paused(id, false);
        wait(&q, id);
        q.dismiss(id);
        assert!(q.jobs().is_empty() && q.watch(id).is_none());
        let outcome = watch.outcome().unwrap();
        assert_eq!((outcome.phase, outcome.problem_count), (Phase::Done, 0));
        assert_eq!(outcome.made, [(src, dest.join("src"))]);
        clean(&root);
    }

    /// Taking a move back: each item to exactly where it was, to several
    /// folders, or a problem if something is there.
    #[test]
    fn exact_moves_go_where_told_and_replace_nothing() {
        let root = temp("exact");
        let from = root.join("from");
        let others = other_disk_or(&root, "exact");
        write(&from.join("one.txt"), b"1");
        write(&from.join("two (2)").join("in.txt"), b"2");
        write(&from.join("three.txt"), b"3");
        write(&others.join("three.txt"), b"theirs");
        write(&root.join("b").join("x"), b"x");
        let pairs = vec![
            (from.join("one.txt"), others.join("uno.txt")),
            (from.join("two (2)"), root.join("b").join("two")),
            (from.join("three.txt"), others.join("three.txt")),
        ];
        let q = CopyQueue::start(|| {}).unwrap();
        let job = wait(&q, q.add_exact(Kind::Move, pairs.clone()));
        assert_eq!(read(&others.join("uno.txt")), b"1");
        assert_eq!(read(&root.join("b").join("two").join("in.txt")), b"2");
        assert!(!exists(&from.join("one.txt")) && !exists(&from.join("two (2)")));
        // The taken one: both stay, and it is not among what was made.
        assert_eq!(read(&others.join("three.txt")), b"theirs");
        assert_eq!(read(&from.join("three.txt")), b"3");
        assert_eq!(made(&q, job.id), pairs[..2]);
        assert_eq!(job.problem_count, 1);
        // Again, once the place is free.
        clean_file(&others.join("three.txt"));
        let again = wait(&q, q.retry(job.id).unwrap());
        assert!(again.problems.is_empty(), "{:?}", again.problems);
        assert_eq!(read(&others.join("three.txt")), b"3");
        assert_eq!(q.jobs().len(), 1, "the first job is forgotten");
        clean(&others);
        clean(&root);
    }

    /// Try again copies the file that failed into the folder already there.
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)] // Test setup.
    #[test]
    fn retrying_copies_only_what_failed() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path, m| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        };
        let root = temp("retry");
        let src = tree(&root);
        let locked = src.join("sub").join("b.txt");
        mode(&locked, 0o000);
        if crate::is_root() {
            return; // Root reads it all the same.
        }
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        let job = wait(&q, q.add(Kind::Copy, vec![src.clone()], dest.clone()));
        assert_eq!(job.problem_count, 1);
        mode(&locked, 0o644);
        let again = wait(&q, q.retry(job.id).unwrap());
        assert!(again.problems.is_empty(), "{:?}", again.problems);
        assert_eq!(read(&dest.join("src").join("sub").join("b.txt")), b"beta");
        assert!(!exists(&dest.join("src (2)")));
        clean(&root);
    }

    /// Search results: two folders and two files of one name, from
    /// different places.
    #[test]
    fn sources_of_one_name_stay_apart() {
        let root = temp("apart");
        let (a, b) = (root.join("a"), root.join("b"));
        for (dir, text) in [(&a, b"from a"), (&b, b"from b")] {
            write(&dir.join("src").join("same.txt"), text);
            write(&dir.join("note.txt"), text);
        }
        write(&b.join("src").join("only-b.txt"), b"b");
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        let sources = vec![
            a.join("src"),
            b.join("src"),
            a.join("note.txt"),
            b.join("note.txt"),
        ];
        let job = wait(&q, q.add(Kind::Copy, sources, dest.clone()));
        assert!(job.problems.is_empty(), "{:?}", job.problems);
        assert_eq!(read(&dest.join("src").join("same.txt")), b"from a");
        assert!(!exists(&dest.join("src").join("only-b.txt")));
        assert_eq!(read(&dest.join("src (2)").join("same.txt")), b"from b");
        assert!(exists(&dest.join("src (2)").join("only-b.txt")));
        assert_eq!(read(&dest.join("note.txt")), b"from a");
        assert_eq!(read(&dest.join("note (2).txt")), b"from b");
        clean(&root);
    }

    /// A folder that appeared under the name meanwhile: nothing goes in.
    #[test]
    fn nothing_goes_into_a_folder_the_job_did_not_make() {
        let root = temp("not-ours");
        let src = tree(&root);
        let dest = root.join("dest");
        write(&dest.join("src").join("theirs.txt"), b"x");
        let job = Job::new(1, Kind::Copy, vec![src.clone()], dest.clone());
        let notify: Notify = Arc::new(|| {});
        let mut items = Vec::new();
        let out = dest.join("src");
        let item = |from: PathBuf, to: PathBuf, dir| Item {
            is_top: to == out,
            from,
            to,
            size: 0,
            dir,
            top: 0,
        };
        items.push(item(src.clone(), out.clone(), true));
        items.push(item(src.join("a.txt"), out.join("a.txt"), false));
        items.push(item(src.join("sub"), out.join("sub"), true));
        items.push(item(src.join("sub/b.txt"), out.join("sub/b.txt"), false));
        let ok = copy_all(&job, &items, &AtomicBool::new(false), &notify);
        assert_eq!(ok.ok().unwrap(), [false; 4]);
        assert_eq!(job.view().problem_count, 1);
        // Not this job's: undo must not touch it.
        assert!(job.made_so_far(&job.progress()).is_empty());
        assert!(!exists(&out.join("a.txt")) && !exists(&out.join("sub")));
        clean(&root);
    }

    /// Closing the app in the middle of a copy: no cut-off file stays.
    #[test]
    fn dropping_the_queue_leaves_no_half_copied_file() {
        let root = temp("drop");
        let src = root.join("large.bin");
        write(&src, &vec![7u8; 64 << 20]);
        let dest = root.join("dest");
        write(&dest.join("keep.txt"), b"x");
        let q = CopyQueue::start(|| {}).unwrap();
        q.add(Kind::Copy, vec![src.clone()], dest.clone());
        let copy = dest.join("large.bin");
        let until = Instant::now() + Duration::from_secs(10);
        while !exists(&copy) && Instant::now() < until {
            thread::yield_now();
        }
        assert!(exists(&copy), "the copy started");
        drop(q);
        // Gone, or (a very fast disk) whole.
        assert!(!exists(&copy) || read(&copy).len() == 64 << 20);
        clean(&root);
    }

    #[test]
    fn names_split_like_explorer() {
        let s = |n: &str, dir| {
            let (a, b) = split_ext(OsStr::new(n), dir);
            (a.into_string().unwrap(), b.into_string().unwrap())
        };
        assert_eq!(s("a.b.txt", false), ("a.b".into(), ".txt".into()));
        assert_eq!(s(".gitignore", false), (".gitignore".into(), String::new()));
        assert_eq!(s("folder.v2", true), ("folder.v2".into(), String::new()));
        assert_eq!(s("README", false), ("README".into(), String::new()));
    }

    #[test]
    fn rate_and_time_left() {
        let mut v = JobView {
            id: 1,
            kind: Kind::Copy,
            sources: Arc::default(),
            dest: PathBuf::new(),
            phase: Phase::Copying,
            paused: false,
            files_total: 1,
            files_done: 0,
            bytes_total: 300,
            bytes_done: 100,
            verified: 0,
            checking: false,
            checked_bytes: 0,
            current: None,
            problems: Arc::default(),
            problem_count: 0,
            active: Duration::from_secs(1),
        };
        assert_eq!(v.rate(), Some(100.0));
        assert_eq!(v.eta(), Some(Duration::from_secs(2)));
        // Checking: reading back is half the work.
        v.checking = true;
        v.bytes_done = 300;
        v.checked_bytes = 150;
        assert_eq!(v.fraction(), 0.75);
        v.active = Duration::from_millis(100);
        assert_eq!(v.rate(), None);
    }
}
