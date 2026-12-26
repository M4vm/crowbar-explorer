//! Search: the text in the search box, answered by the best source available.
//!
//! - The index helper service, over its pipe (installed once, one admin prompt).
//! - The index in this process, when the app itself runs as administrator.
//! - On Linux, the index of the user's own disks in this process
//!   ([`crowbar_index::local`]), unless it is turned off or this is root.
//! - Otherwise walking the open folder with the lister: slower, and "All
//!   drives" needs the index.
//!
//! A search streams [`SearchEvent`]s, like a folder listing. Each entry's
//! name is the item's full path, so `folder.join(&entry.name)` is that path
//! for every command. Index results carry the size and date the index has, so
//! they show and sort at once. The disk has the last word: what the index did
//! not know is asked of it first, then all the rest is checked, chunk by
//! chunk, top results first (metadata only, which never downloads a cloud-only
//! file). The index can be behind (on Linux up to a day), knows dates only to
//! the second, and also holds files deleted since or that the user may not
//! see.
//!
//! Filters in the text (`size:>1gb`; [`crowbar_index::filter`]) are taken out
//! here, where the user's time zone is known.

use crate::disk_map::{self, Group, Node, SizeMap, Walked};
use crate::sizes::FolderSizes;
use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::{on_walk_threads, ControlFlow, Entry, Lister};
use crowbar_index::filter::Parsed;
#[cfg(target_os = "linux")]
use crowbar_index::local::{LocalEngine, Miss};
use crowbar_index::proto::{Item, VolumeStatus};
#[cfg(any(windows, test))]
use crowbar_index::remote::{Client, ConnectError};
#[cfg(not(target_os = "linux"))]
use crowbar_index::Engine;
use crowbar_index::Query;
use rayon::prelude::*;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
#[cfg(not(target_os = "linux"))]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// Elsewhere than on Windows only its tests use it.
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod hub;

/// Results asked for per search; the total says how many match in all.
pub const LIMIT: u32 = 10_000;
/// Results the search drop-down asks for: it shows a few, minus those in
/// the folder shown.
pub const SUGGEST_LIMIT: u32 = 32;
/// Entries per batch, and per metadata update.
pub const CHUNK: usize = 512;

/// Where to search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// This folder and everything below it.
    Folder(PathBuf),
    AllDrives,
}

#[derive(Debug)]
pub enum SearchEvent {
    /// More results (in rank order for the index), and how many match in all
    /// so far.
    Batch { entries: Vec<Entry>, total: u64 },
    /// Size and date from the disk for the `chunk`-th batch, same entries in
    /// the same order; can come twice, the first time not for all of them.
    /// The channel closes when no more of these come.
    Filled { chunk: usize, entries: Vec<Entry> },
    /// No more results. `Err` says why the search stopped.
    Done(Result<(), String>),
}

/// Who answers searches right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Looking for the helper.
    Starting,
    #[cfg_attr(not(windows), allow(dead_code))]
    Helper,
    /// Running as administrator, or on Linux: the index lives in this process.
    InProcess,
    /// No index: folders are walked.
    Walk(NoIndex),
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum NoIndex {
    /// The helper is not installed, or not running.
    NotRunning,
    /// The helper speaks another protocol version: it needs updating.
    Version { helper: u32 },
    /// The helper was there but failed, or the in-process index could not start.
    Failed(String),
    /// Not on Windows, and no index of the user's own (root, a benchmark).
    #[cfg_attr(windows, allow(dead_code))]
    Unsupported,
    /// The user turned it off (Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Off,
}

impl Source {
    /// Whether folder sizes are walked for where the index has none.
    pub fn may_walk(&self) -> bool {
        self.only_walks() || (cfg!(target_os = "linux") && *self == Source::InProcess)
    }

    /// Whether folder sizes are always walked for.
    pub fn only_walks(&self) -> bool {
        matches!(self, Source::Walk(NoIndex::Unsupported | NoIndex::Off))
    }
}

type Notify = Arc<dyn Fn() + Send + Sync>;

/// Takes what is in the search box apart: words and filters, with days as
/// the user's clocks count them now.
pub fn parse(text: &str) -> Parsed {
    let clock = crowbar_index::filter::Clock {
        now: seconds(SystemTime::now()),
        offset: &crate::format::local_offset,
    };
    crowbar_index::filter::parse(text, &clock)
}

/// The search sources, started in the background. Cheap to call from the UI.
/// Dropping it ends them: threads that only ask get an [`Asker`].
pub struct Searcher {
    inner: Arc<Inner>,
}

/// Asks a [`Searcher`]'s sources from another thread, and waits for the
/// answers. Dropping it ends nothing.
pub struct Asker {
    inner: Arc<Inner>,
}

impl Asker {
    fn source(&self) -> Source {
        let source = self.inner.source.lock();
        source.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The total size of `folder` and of each folder in it, from the index;
    /// where there is no index to be had, by walking until `stop` is set. An
    /// error says why there is none (no index, a folder the index does not
    /// cover, sizes still being read).
    pub fn folder_sizes(&self, folder: &Path, stop: &AtomicBool) -> Result<FolderSizes, String> {
        sizes_of(&self.inner, self.source(), folder, stop)
    }

    /// The files changed last, newest first, from the index.
    pub fn recent_changes(&self, limit: u32) -> Result<Vec<(PathBuf, i64)>, String> {
        recent_of(&self.inner, self.source(), limit)
    }
}

struct Inner {
    source: Mutex<Source>,
    volumes: Mutex<Vec<VolumeStatus>>,
    lister: Arc<dyn Lister>,
    notify: Notify,
    #[cfg(not(target_os = "linux"))]
    engine: OnceLock<Arc<Engine>>,
    #[cfg(target_os = "linux")]
    local: Local,
    /// Running as administrator: without the helper, index in this process.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    elevated: bool,
    #[cfg(any(windows, test))]
    hub: Mutex<Option<Arc<hub::Hub>>>,
    /// Ends the thread that connects to the helper when it is replaced or
    /// dropped. Held while what that thread found out is put in place.
    #[cfg(any(windows, test))]
    connecting: Mutex<Option<Sender<()>>>,
}

/// The Linux index in this process, turned on and off by the user.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Local {
    engine: Mutex<Option<Arc<LocalEngine>>>,
    /// Searches can be answered from it: the first read is done.
    ready: AtomicBool,
    /// On, as last asked for.
    wanted: AtomicBool,
    /// Held while turning it on or off, one at a time.
    switch: Mutex<()>,
}

#[cfg(target_os = "linux")]
impl Local {
    fn engine(&self) -> Option<Arc<LocalEngine>> {
        self.engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, engine: Option<Arc<LocalEngine>>) -> Option<Arc<LocalEngine>> {
        std::mem::replace(
            &mut *self.engine.lock().unwrap_or_else(PoisonError::into_inner),
            engine,
        )
    }
}

#[cfg(any(windows, test))]
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `now` says something new enough to draw a frame for. How many
/// files a drive has, and the memory they take, change all the time (any
/// program's temporary file): while the index is up to date they are only
/// kept, and show with the next frame there is.
fn is_news(before: &[VolumeStatus], now: &[VolumeStatus]) -> bool {
    use crowbar_index::proto::VolumeState::Ready;
    before.len() != now.len()
        || before.iter().zip(now).any(|(a, b)| {
            let counted = |v: &VolumeStatus| (v.records, v.memory);
            (&a.root, a.state, &a.detail) != (&b.root, b.state, &b.detail)
                || (b.state != Ready && counted(a) != counted(b))
        })
}

impl Inner {
    fn new(source: Source, lister: Arc<dyn Lister>, notify: Notify) -> Self {
        Self {
            source: Mutex::new(source),
            volumes: Mutex::new(Vec::new()),
            lister,
            notify,
            #[cfg(not(target_os = "linux"))]
            engine: OnceLock::new(),
            #[cfg(target_os = "linux")]
            local: Local::default(),
            elevated: false,
            #[cfg(any(windows, test))]
            hub: Mutex::new(None),
            #[cfg(any(windows, test))]
            connecting: Mutex::new(None),
        }
    }

    fn set_source(&self, source: Source) {
        *self.source.lock().unwrap_or_else(PoisonError::into_inner) = source;
        (self.notify)();
    }

    /// The drives' status, asked for every few seconds: only one that says
    /// something new draws a frame.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn set_volumes(&self, volumes: Vec<VolumeStatus>) {
        let mut known = self.volumes.lock().unwrap_or_else(PoisonError::into_inner);
        let news = is_news(&known, &volumes);
        *known = volumes;
        drop(known);
        if news {
            (self.notify)();
        }
    }

    /// Starts or stops the index in this process, as last asked for. It is
    /// kept in `file`, which goes when it is turned off.
    #[cfg(target_os = "linux")]
    fn switch_local(self: &Arc<Self>, file: Option<PathBuf>) {
        let _one = self
            .local
            .switch
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let wanted = self.local.wanted.load(Ordering::Relaxed);
        if !wanted {
            self.local.ready.store(false, Ordering::Relaxed);
            self.set_source(Source::Walk(NoIndex::Off));
            self.set_volumes(Vec::new());
            if let Some(engine) = self.local.set(None) {
                engine.shutdown();
            }
            let gone = file.as_deref().map(crowbar_index::local::forget);
            if let Some(Err(e)) = gone {
                eprintln!("search index: cannot remove it: {e}");
            }
            return;
        }
        if self.local.engine().is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        let notify = move || {
            if let Some(inner) = weak.upgrade() {
                inner.local_changed();
            }
        };
        let options = crowbar_index::local::Options::everything(file);
        match LocalEngine::start(options, notify) {
            Ok(engine) => {
                self.local.set(Some(Arc::new(engine)));
                self.set_source(Source::InProcess);
                self.local_changed();
            }
            Err(e) => self.set_source(Source::Walk(NoIndex::Failed(e.to_string()))),
        }
    }

    /// The index in this process says something new about itself.
    #[cfg(target_os = "linux")]
    fn local_changed(&self) {
        use crowbar_index::proto::VolumeState;
        if let Some(engine) = self.local.engine() {
            let volumes = engine.status();
            let ready = volumes.iter().all(|v| v.state != VolumeState::Loading);
            self.local.ready.store(ready, Ordering::Relaxed);
            self.set_volumes(volumes);
        }
    }

    /// The index in this process (administrator, no helper): kept in the
    /// user's local app data, separate from the service's. Started once.
    #[cfg(windows)]
    fn start_engine(self: &Arc<Self>) {
        if self.engine.get().is_none() {
            let dir = std::env::var_os("LOCALAPPDATA")
                .map(|d| PathBuf::from(d).join("Crowbar Explorer").join("index"));
            let weak = Arc::downgrade(self);
            let notify = move || {
                if let Some(inner) = weak.upgrade() {
                    if let Some(engine) = inner.engine.get() {
                        inner.set_volumes(engine.status());
                    }
                }
            };
            let roots = crowbar_index::fixed_ntfs_volumes();
            let engine = Engine::start(dir.as_deref(), roots, notify);
            engine.watch_drives(crowbar_index::new_fixed_ntfs_volumes);
            let _ = self.engine.set(Arc::new(engine));
        }
        self.set_source(Source::InProcess);
    }

    /// The helper is not there (`why`): index in this process when elevated,
    /// else walk folders. Returns whether to go on looking for it.
    #[cfg(any(windows, test))]
    fn no_helper(self: &Arc<Self>, why: NoIndex) -> bool {
        #[cfg(windows)]
        if self.elevated {
            self.start_engine();
            return false;
        }
        // Another version stays one until it is updated.
        let go_on = !matches!(why, NoIndex::Version { .. });
        self.set_source(Source::Walk(why));
        go_on
    }

    /// Connects to the helper with `dial`, on a thread of its own, and again
    /// whenever the connection is lost. Replaces the connection before.
    #[cfg(any(windows, test))]
    fn connect_helper(
        self: &Arc<Self>,
        dial: impl FnMut() -> Result<Client, ConnectError> + Send + 'static,
    ) {
        use crossbeam_channel::RecvTimeoutError::Timeout;
        let (go_on, stop) = crossbeam_channel::bounded(0);
        {
            let mut connecting = lock(&self.connecting);
            *connecting = Some(go_on);
            if let Some(old) = lock(&self.hub).take() {
                old.close();
            }
            self.set_source(Source::Starting);
        }
        let inner = Arc::downgrade(self);
        let mut first = true;
        let spawned = std::thread::Builder::new()
            .name("crowbar-helper-read".into())
            .spawn(move || {
                hub::keep(
                    dial,
                    |news| {
                        let first = std::mem::take(&mut first);
                        let inner = inner.upgrade();
                        inner.is_some_and(|i| i.helper_news(news, &stop, first))
                    },
                    |pause| stop.recv_timeout(pause) == Err(Timeout),
                )
            });
        if let Err(e) = spawned {
            self.set_source(Source::Walk(NoIndex::Failed(e.to_string())));
        }
    }

    /// Puts in place what the thread that holds `stop` found out; `first`:
    /// its first word. False once it is not wanted any more.
    #[cfg(any(windows, test))]
    fn helper_news(self: &Arc<Self>, news: hub::News, stop: &Receiver<()>, first: bool) -> bool {
        let connecting = lock(&self.connecting);
        if stop.try_recv() == Err(crossbeam_channel::TryRecvError::Disconnected) {
            return false;
        }
        match news {
            hub::News::Connected(hub) => {
                *lock(&self.hub) = Some(hub);
                self.set_source(Source::Helper);
            }
            hub::News::Volumes(volumes) => self.set_volumes(volumes),
            hub::News::Lost(why) => {
                *lock(&self.hub) = None;
                self.set_volumes(Vec::new());
                self.set_source(Source::Walk(NoIndex::Failed(why)));
            }
            hub::News::Failed(e) => {
                let why = match e {
                    ConnectError::Version { helper } => NoIndex::Version { helper },
                    // What the first try or the loss said still holds.
                    _ if !first => return true,
                    ConnectError::NotRunning(_) => NoIndex::NotRunning,
                    e => NoIndex::Failed(e.to_string()),
                };
                // Starting the index here must not hold up the UI's thread.
                drop(connecting);
                return self.no_helper(why);
            }
        }
        true
    }
}

impl Searcher {
    /// One whose source is `source` and does not change.
    #[cfg(test)]
    pub fn played(source: Source) -> Searcher {
        let lister = Arc::from(crowbar_fs_engine::default_lister());
        Searcher {
            inner: Arc::new(Inner::new(source, lister, Arc::new(|| {}))),
        }
    }

    /// Starts looking for a source: the helper, or when it is not there and
    /// `elevated`, the index in this process. `notify` wakes the UI when the
    /// source or the index status changes.
    ///
    /// The helper comes first even as administrator: a second index in this
    /// process would hold the whole MFT index again (190 MB of heap for 3.4M
    /// records, docs/BENCHMARKS.md "Process memory") and read the volumes again.
    pub fn start(
        elevated: bool,
        lister: Arc<dyn Lister>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let mut inner = Inner::new(Source::Starting, lister, Arc::new(notify));
        inner.elevated = elevated;
        let searcher = Self {
            inner: Arc::new(inner),
        };
        searcher.connect();
        searcher
    }

    /// Who answers searches.
    pub fn source(&self) -> Source {
        self.inner
            .source
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The index's drives, as last reported.
    pub fn volumes(&self) -> Vec<VolumeStatus> {
        self.inner
            .volumes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Turns the index of this computer's disks on or off (Linux; off, the
    /// saved index is deleted). Not as root: it would hold every user's files.
    #[cfg(target_os = "linux")]
    pub fn set_index(&self, on: bool) {
        if crowbar_fs_engine::is_root() {
            return;
        }
        self.inner.local.wanted.store(on, Ordering::Relaxed);
        let inner = Arc::clone(&self.inner);
        let file = crate::keep::data_dir().map(|d| d.join("index").join("disks.crowbar-index"));
        let spawned = std::thread::Builder::new()
            .name("crowbar-index-switch".into())
            .spawn(move || inner.switch_local(file));
        if let Err(e) = spawned {
            self.inner
                .set_source(Source::Walk(NoIndex::Failed(e.to_string())));
        }
    }

    /// Whether an index answers searches now, at every keystroke; else
    /// folders are walked.
    pub fn is_instant(&self) -> bool {
        match self.source() {
            Source::Helper => true,
            #[cfg(target_os = "linux")]
            Source::InProcess => self.inner.local.ready.load(Ordering::Relaxed),
            #[cfg(not(target_os = "linux"))]
            Source::InProcess => true,
            Source::Starting | Source::Walk(_) => false,
        }
    }

    /// Looks for the helper (again, after installing it), and keeps looking
    /// whenever it is not there.
    pub fn connect(&self) {
        #[cfg(windows)]
        self.inner
            .connect_helper(|| Client::connect(std::time::Duration::from_secs(2)));
        #[cfg(not(windows))]
        self.inner.set_source(Source::Walk(NoIndex::Unsupported));
    }

    /// For a thread that asks for folder sizes or recent changes.
    pub fn asker(&self) -> Asker {
        Asker {
            inner: Arc::clone(&self.inner),
        }
    }

    /// The largest files and folders below a folder, for its map: from the
    /// index, else from the last walk, else by walking until `ask.stop` is
    /// set. On a thread of its own; `notify` runs once the answer is there.
    pub fn size_map(
        &self,
        ask: disk_map::Ask,
        notify: impl Fn() + Send + 'static,
    ) -> Receiver<disk_map::Answer> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        let inner = Arc::clone(&self.inner);
        let source = self.source();
        let spawned = std::thread::Builder::new()
            .name("crowbar-map".into())
            .spawn(move || {
                let _ = reply.send(map_of(&inner, source, ask));
                notify();
            });
        if spawned.is_err() {
            return crossbeam_channel::never();
        }
        answer
    }

    /// Starts a search. Dropping the returned run cancels it.
    pub fn search(
        &self,
        text: &str,
        scope: &Scope,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> SearchRun {
        self.start_job(text, scope, LIMIT, true, notify)
    }

    /// Starts a search for the drop-down: the best [`SUGGEST_LIMIT`] on
    /// every drive, paths only (no sizes or dates read).
    pub fn suggest(&self, text: &str, notify: impl Fn() + Send + Sync + 'static) -> SearchRun {
        self.start_job(text, &Scope::AllDrives, SUGGEST_LIMIT, false, notify)
    }

    fn start_job(
        &self,
        text: &str,
        scope: &Scope,
        limit: u32,
        fill: bool,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> SearchRun {
        let (reply, events) = crossbeam_channel::unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        let notify: Notify = Arc::new(notify);
        let job = Job {
            parsed: parse(text),
            scope: scope.clone(),
            limit,
            fill,
            cancel: Arc::clone(&cancel),
            reply: reply.clone(),
            notify: Arc::clone(&notify),
        };
        let inner = Arc::clone(&self.inner);
        let source = self.source();
        let spawned = std::thread::Builder::new()
            .name("crowbar-search".into())
            .spawn(move || {
                let notify = Arc::clone(&job.notify);
                run_job(&inner, source, job);
                // Its channel is closed now: no more details come.
                notify();
            });
        if let Err(e) = spawned {
            let _ = reply.send(SearchEvent::Done(Err(format!(
                "cannot start the search: {e}"
            ))));
            notify();
        }
        SearchRun { events, cancel }
    }
}

impl Drop for Searcher {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(engine) = self.inner.local.set(None) {
            engine.shutdown();
        }
        #[cfg(any(windows, test))]
        {
            *lock(&self.inner.connecting) = None;
            if let Some(hub) = lock(&self.inner.hub).take() {
                hub.close();
            }
        }
    }
}

/// A search in progress: its events, and cancellation when dropped.
pub struct SearchRun {
    events: Receiver<SearchEvent>,
    cancel: Arc<AtomicBool>,
}

impl SearchRun {
    pub fn events(&self) -> &Receiver<SearchEvent> {
        &self.events
    }

    /// A run fed by a test.
    #[cfg(test)]
    pub fn for_test(events: Receiver<SearchEvent>) -> Self {
        Self {
            events,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Drop for SearchRun {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct Job {
    parsed: Parsed,
    scope: Scope,
    /// Results asked for.
    limit: u32,
    /// Ask the disk for the sizes and dates of index results.
    fill: bool,
    cancel: Arc<AtomicBool>,
    reply: Sender<SearchEvent>,
    notify: Notify,
}

impl Job {
    fn query(&self) -> Query {
        Query::parse(&self.parsed.words).with_filter(self.parsed.filter.clone())
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Sends an event; false once nobody listens (the run was dropped).
    fn send(&self, event: SearchEvent) -> bool {
        let sent = self.reply.send(event).is_ok();
        (self.notify)();
        sent
    }
}

/// What a source found: entries (full-path names) and the total so far.
enum Found {
    Items(Vec<Entry>, u64),
    Done(Result<(), String>),
}

/// Runs one search on its own thread: asks the source, streams batches, then
/// has the disk say the sizes and dates of what an index found.
fn run_job(inner: &Arc<Inner>, source: Source, job: Job) {
    if let Some(problem) = job.parsed.problems.first() {
        let message = format!("{}: {}", problem.word, problem.message);
        job.send(SearchEvent::Done(Err(message)));
        return;
    }
    let (found, results) = crossbeam_channel::unbounded::<Found>();
    let needs_fill = match source {
        #[cfg(windows)]
        Source::Helper => {
            let hub = inner
                .hub
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            match hub {
                Some(hub) => helper_search(&hub, &job, found),
                None => walk_or_refuse(inner, &job, found),
            }
        }
        #[cfg(target_os = "linux")]
        Source::InProcess => match inner.local.engine() {
            Some(engine) => {
                let lister = Arc::clone(&inner.lister);
                let (query, scope, limit) = (job.query(), job.scope.clone(), job.limit);
                let cancel = Arc::clone(&job.cancel);
                std::thread::spawn(move || {
                    local_search(&engine, &*lister, &query, &scope, limit, &cancel, &found)
                });
                true
            }
            None => walk_or_refuse(inner, &job, found),
        },
        #[cfg(not(target_os = "linux"))]
        Source::InProcess => match inner.engine.get() {
            Some(engine) => {
                let engine = Arc::clone(engine);
                let (query, scope, limit) = (job.query(), job.scope.clone(), job.limit);
                let cancel = Arc::clone(&job.cancel);
                std::thread::spawn(move || {
                    engine_search(&engine, &query, &scope, limit, &cancel, &found)
                });
                true
            }
            None => walk_or_refuse(inner, &job, found),
        },
        _ => walk_or_refuse(inner, &job, found),
    };
    let mut chunks: Vec<Vec<Entry>> = Vec::new();
    for item in results {
        if job.cancelled() {
            return;
        }
        match item {
            Found::Items(entries, total) => {
                if entries.is_empty() {
                    // Only a new total (the walk's last word).
                    if !job.send(SearchEvent::Batch { entries, total }) {
                        return;
                    }
                    continue;
                }
                for chunk in entries.chunks(CHUNK) {
                    chunks.push(chunk.to_vec());
                    let batch = SearchEvent::Batch {
                        entries: chunk.to_vec(),
                        total,
                    };
                    if !job.send(batch) {
                        return;
                    }
                }
            }
            Found::Done(result) => {
                let ok = result.is_ok();
                if !job.send(SearchEvent::Done(result)) || !ok {
                    return;
                }
                break;
            }
        }
    }
    if !needs_fill || !job.fill {
        return;
    }
    // Disk reads: not on rayon's shared threads, which the UI thread waits for.
    let _ = on_walk_threads(|| {
        // What the index did not know, and the first chunk: it is on screen.
        for (i, entries) in chunks.iter_mut().enumerate() {
            let asks = |e: &Entry| match e.modified {
                None => true,
                Some(date) => is_rough(date) && (i == 0 || e.link),
            };
            if !fill_those(&job, i, entries, asks, 1) {
                return;
            }
        }
        // The rest is there to be seen, so nobody waits: two reads at a time,
        // not one for each processor, leave the disk to others.
        let rough = |e: &Entry| e.modified.is_some_and(is_rough);
        for (i, entries) in chunks.iter_mut().enumerate() {
            if !fill_those(&job, i, entries, rough, CHUNK / 2) {
                return;
            }
        }
    });
}

/// Asks the disk for those of the `chunk`-th batch that `asks` picks, at least
/// `least` entries to a thread, and sends the batch if there were any. False
/// once nobody waits for it.
fn fill_those(
    job: &Job,
    chunk: usize,
    entries: &mut [Entry],
    asks: impl Fn(&Entry) -> bool + Sync,
    least: usize,
) -> bool {
    if !entries.iter().any(&asks) {
        return !job.cancelled();
    }
    entries
        .par_iter_mut()
        .with_min_len(least)
        .filter(|e| asks(e) && !job.cancelled())
        .for_each(fill);
    let entries = entries.to_vec();
    !job.cancelled() && job.send(SearchEvent::Filled { chunk, entries })
}

/// No index: walk the folder (results come with metadata). All drives
/// cannot be walked in a reasonable time. Returns whether metadata is needed.
fn walk_or_refuse(inner: &Arc<Inner>, job: &Job, found: Sender<Found>) -> bool {
    match &job.scope {
        Scope::AllDrives => {
            let source = inner.source.lock().unwrap_or_else(PoisonError::into_inner);
            let why = match &*source {
                Source::Walk(NoIndex::Off) => {
                    "Searching all drives needs the search index: turn it on in the \
                     command palette (Ctrl+Shift+P)"
                }
                Source::Walk(NoIndex::Unsupported) => {
                    "This window has no search index: only the open folder can be searched"
                }
                Source::Walk(NoIndex::Failed(_)) if cfg!(target_os = "linux") => {
                    "Searching all drives needs the search index, which could not start"
                }
                _ => "Searching all drives needs the index: install it, or run as administrator",
            };
            let _ = found.send(Found::Done(Err(why.into())));
        }
        Scope::Folder(root) => {
            let lister = Arc::clone(&inner.lister);
            let (root, cancel) = (root.clone(), Arc::clone(&job.cancel));
            let query = job.query();
            std::thread::spawn(move || walk(&*lister, &root, &query, &cancel, &found));
        }
    }
    false
}

/// Searches the Linux index, or walks a folder it does not have (on USB, on
/// a network share, or not read yet).
#[cfg(target_os = "linux")]
fn local_search(
    engine: &LocalEngine,
    lister: &dyn Lister,
    query: &Query,
    scope: &Scope,
    limit: u32,
    cancel: &AtomicBool,
    found: &Sender<Found>,
) {
    let folder = match scope {
        Scope::AllDrives => None,
        Scope::Folder(path) => Some(path.as_path()),
    };
    match (engine.search(query, folder, limit as usize, cancel), folder) {
        (Ok(Some((total, items))), _) => {
            let entries = items.into_iter().map(entry_of_item).collect();
            let _ = found.send(Found::Items(entries, total));
            let _ = found.send(Found::Done(Ok(())));
        }
        (Ok(None), _) => {}
        (Err(Miss::NotReady | Miss::NotCovered), Some(folder)) => {
            walk(lister, folder, query, cancel, found);
        }
        (Err(_), None) => {
            let _ = found.send(Found::Done(Err(
                "The disks are being read for the first time: search all drives in a moment".into(),
            )));
        }
    }
}

/// Has the helper search. Returns true: index results are looked up on the
/// disk as well.
#[cfg(windows)]
fn helper_search(hub: &Arc<hub::Hub>, job: &Job, found: Sender<Found>) -> bool {
    let scope = match &job.scope {
        Scope::AllDrives => None,
        Scope::Folder(path) => match index_scope(path) {
            Ok(s) => Some(s),
            Err(e) => {
                let _ = found.send(Found::Done(Err(e)));
                return true;
            }
        },
    };
    hub.search(job, scope, found);
    true
}

/// Searches the in-process index.
#[cfg(not(target_os = "linux"))]
fn engine_search(
    engine: &Engine,
    query: &Query,
    scope: &Scope,
    limit: u32,
    cancel: &AtomicBool,
    found: &Sender<Found>,
) {
    let scope = match scope {
        Scope::AllDrives => None,
        Scope::Folder(path) => match index_scope(path) {
            Ok(s) => Some(s),
            Err(e) => {
                let _ = found.send(Found::Done(Err(e)));
                return;
            }
        },
    };
    match engine.search(query, scope, limit as usize, cancel) {
        Ok(Some((total, items))) => {
            let entries = items.into_iter().map(entry_of_item).collect();
            let _ = found.send(Found::Items(entries, total));
            let _ = found.send(Found::Done(Ok(())));
        }
        Ok(None) => {}
        Err(message) => {
            let _ = found.send(Found::Done(Err(message)));
        }
    }
}

/// Asks the source for `path`'s folder sizes (see [`Searcher::folder_sizes`]).
fn sizes_of(
    inner: &Arc<Inner>,
    source: Source,
    path: &Path,
    stop: &AtomicBool,
) -> Result<FolderSizes, String> {
    if source.only_walks() {
        return walked_sizes(inner.lister.as_ref(), path, stop);
    }
    #[cfg(target_os = "linux")]
    {
        match inner.local.engine().map(|e| e.folder_sizes(path)) {
            Some(Ok(sizes)) => Ok(local_sizes(sizes)),
            _ => walked_sizes(inner.lister.as_ref(), path, stop),
        }
    }
    #[cfg(not(target_os = "linux"))]
    index_sizes(inner, source, path)
}

/// The Linux index's answer, as the details view takes it.
#[cfg(target_os = "linux")]
fn local_sizes(sizes: crowbar_index::local::Sizes) -> FolderSizes {
    let mut out = FolderSizes {
        total: sizes.total,
        ..Default::default()
    };
    for (name, size, badge) in sizes.folders {
        if let Some(badge) = badge {
            out.badges.insert(name.clone(), badge);
        }
        match size {
            Some(size) => {
                out.folders.insert(name, size);
            }
            None => {
                out.unknown.insert(name);
            }
        }
    }
    out
}

/// `path`'s folder sizes from the helper, or the index in this process.
#[cfg(not(target_os = "linux"))]
fn index_sizes(inner: &Arc<Inner>, source: Source, path: &Path) -> Result<FolderSizes, String> {
    let scope = index_scope(path)?;
    let (total, folders) = match source {
        #[cfg(windows)]
        Source::Helper => {
            let hub = inner
                .hub
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or("the index helper is not connected")?;
            hub.sizes(scope)?
        }
        Source::InProcess => inner
            .engine
            .get()
            .ok_or("the index is not started")?
            .folder_sizes(scope)?,
        _ => return Err("no index".into()),
    };
    let badges = folders
        .iter()
        .filter_map(|f| Some((os_string(&f.name), f.badge?)))
        .collect();
    Ok(FolderSizes {
        total,
        folders: folders
            .into_iter()
            .map(|f| (os_string(&f.name), f.size))
            .collect(),
        badges,
        ..Default::default()
    })
}

/// `path`'s folder sizes by walking it, where there is no index. Project
/// badges are the index's: none here.
fn walked_sizes(
    lister: &dyn Lister,
    path: &Path,
    stop: &AtomicBool,
) -> Result<FolderSizes, String> {
    let walked = crowbar_fs_engine::child_sizes(lister, path, stop).map_err(|e| e.to_string())?;
    let mut sizes = FolderSizes {
        total: walked.total,
        walked: true,
        ..Default::default()
    };
    for (name, size) in walked.folders {
        match size {
            Some(size) => {
                sizes.folders.insert(name, size);
            }
            None => {
                sizes.unknown.insert(name);
            }
        }
    }
    Ok(sizes)
}

/// Asks the source for a folder's map (see [`Searcher::size_map`]).
fn map_of(inner: &Arc<Inner>, source: Source, ask: disk_map::Ask) -> disk_map::Answer {
    if let Some(walked) = ask.known {
        if let Some(map) = walked.map(&ask.folder) {
            return Ok((map, Some(walked)));
        }
    }
    if source == Source::Starting {
        return Err("The search index is starting".into());
    }
    if !source.only_walks() {
        match indexed_map(inner, source, &ask.folder) {
            Ok(items) => {
                let nodes = items
                    .into_iter()
                    .map(|item| {
                        let name = os_string(&item.name);
                        Node {
                            parent: item.parent,
                            is_dir: item.is_dir,
                            size: item.size,
                            group: Group::of(&name),
                            name,
                        }
                    })
                    .collect();
                return Ok((SizeMap::new(ask.folder, nodes, 0), None));
            }
            // Seconds away: much sooner than a walk of the drive.
            Err(why) if is_being_read(inner, &ask.folder) => return Err(why),
            // Not a drive the index has: a stick, a network drive.
            Err(_) => {}
        }
    }
    let tree =
        crowbar_fs_engine::size_tree(inner.lister.as_ref(), &ask.folder, &ask.seen, &ask.stop)
            .map_err(|e| format!("Cannot measure {}: {e}", ask.folder.display()))?;
    let walked = Walked {
        root: ask.folder.clone(),
        tree: Arc::new(tree),
        gone: Vec::new(),
    };
    let map = walked
        .map(&ask.folder)
        .ok_or("the folder is not there any more")?;
    Ok((map, Some(walked)))
}

/// Whether the index is still reading the drive `folder` is on.
fn is_being_read(inner: &Inner, folder: &Path) -> bool {
    use crowbar_index::proto::VolumeState;
    #[cfg(target_os = "linux")]
    let volumes = match inner.local.engine() {
        Some(engine) => engine.status(),
        None => return false,
    };
    #[cfg(not(target_os = "linux"))]
    let volumes = match inner.engine.get() {
        Some(engine) => engine.status(),
        None => inner
            .volumes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    };
    volumes.iter().any(|v| {
        v.state == VolumeState::Loading && (folder.starts_with(&v.root) || same_drive(folder, v))
    })
}

/// `\\?\C:\x` and `c:\x` are on `C:\` too.
fn same_drive(folder: &Path, volume: &VolumeStatus) -> bool {
    let bytes = folder.as_os_str().as_encoded_bytes();
    let bytes = bytes.strip_prefix(br"\\?\").unwrap_or(bytes);
    match (bytes, volume.root.as_bytes()) {
        ([d, b':', ..], [v, b':', ..]) => d.eq_ignore_ascii_case(v),
        _ => false,
    }
}

/// The map's items from the Linux index.
#[cfg(target_os = "linux")]
fn indexed_map(
    inner: &Arc<Inner>,
    _source: Source,
    folder: &Path,
) -> Result<Vec<crowbar_index::map::MapItem>, String> {
    let engine = inner.local.engine().ok_or("the index is not started")?;
    engine
        .size_map(folder, disk_map::LIMIT)
        .map_err(|miss| match miss {
            Miss::NotReady => "The search index is still being read".into(),
            Miss::NotCovered => "That folder is not in the index".into(),
        })
}

/// The map's items from the helper, or the index in this process.
#[cfg(not(target_os = "linux"))]
fn indexed_map(
    inner: &Arc<Inner>,
    source: Source,
    folder: &Path,
) -> Result<Vec<crowbar_index::map::MapItem>, String> {
    let scope = index_scope(folder)?;
    match source {
        #[cfg(windows)]
        Source::Helper => {
            let hub = inner
                .hub
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or("the index helper is not connected")?;
            hub.map(scope, disk_map::LIMIT as u32)
        }
        Source::InProcess => inner
            .engine
            .get()
            .ok_or("the index is not started")?
            .size_map(scope, disk_map::LIMIT),
        _ => Err("no index".into()),
    }
}

/// Asks the source for recent changes (see [`Searcher::recent_changes`]).
fn recent_of(
    inner: &Arc<Inner>,
    source: Source,
    limit: u32,
) -> Result<Vec<(PathBuf, i64)>, String> {
    let items = match source {
        #[cfg(windows)]
        Source::Helper => {
            let hub = inner
                .hub
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or("the index helper is not connected")?;
            hub.recent(limit)?
        }
        #[cfg(target_os = "linux")]
        Source::InProcess => inner
            .local
            .engine()
            .ok_or("the index is not started")?
            .recent_changes(limit as usize),
        #[cfg(not(target_os = "linux"))]
        Source::InProcess => inner
            .engine
            .get()
            .ok_or("the index is not started")?
            .recent_changes(limit as usize),
        _ => return Err("no index".into()),
    };
    Ok(items
        .into_iter()
        .map(|c| (PathBuf::from(os_string(&c.path)), c.time))
        .collect())
}

/// The drive letter and file reference of a folder, for an index scope.
/// Opens the folder (no data access), so never call it on the UI thread.
#[cfg(not(target_os = "linux"))]
fn index_scope(path: &Path) -> Result<crowbar_index::proto::Scope, String> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let bytes = bytes.strip_prefix(br"\\?\").unwrap_or(bytes);
    let drive = match bytes {
        [d, b':', ..] if d.is_ascii_alphabetic() => d.to_ascii_uppercase(),
        _ => {
            return Err(format!(
                "{} is not on a local drive, so it is not indexed",
                path.display()
            ))
        }
    };
    let frn = crowbar_index::file_reference(path)
        .map_err(|e| format!("Cannot search {}: {e}", path.display()))?;
    Ok(crowbar_index::proto::Scope { drive, frn })
}

/// An entry for an index hit, with the size and date the index has.
fn entry_of_item(item: Item) -> Entry {
    let mut entry = entry_of(&item.path, item.attributes);
    if let Some(details) = item.details {
        let date = Duration::from_secs(details.modified.get().into()) + ROUGH;
        entry.size = details.size;
        entry.modified = Some(SystemTime::UNIX_EPOCH + date);
    }
    entry
}

/// Marks a date that is the index's, to the second: what it has past the
/// second. Files have that by chance only, and are then asked for once more
/// than needed. Windows keeps no less than this.
const ROUGH: Duration = Duration::from_nanos(100);

/// Whether a result's date is the index's: the disk was not asked yet.
pub fn is_rough(date: SystemTime) -> bool {
    date.duration_since(SystemTime::UNIX_EPOCH)
        .is_ok_and(|d| d.subsec_nanos() == ROUGH.subsec_nanos())
}

/// An entry for an index hit: its WTF-8 full path and attributes; no size or
/// date yet.
fn entry_of(path: &[u8], attributes: u32) -> Entry {
    const DIRECTORY: u32 = 0x10;
    const HIDDEN: u32 = 0x2;
    const REPARSE: u32 = 0x400;
    Entry {
        name: os_string(path),
        is_dir: attributes & DIRECTORY != 0,
        size: 0,
        modified: None,
        hidden: attributes & HIDDEN != 0,
        link: attributes & REPARSE != 0,
        cloud: crowbar_fs_engine::is_cloud(attributes),
        shown: None,
    }
}

#[cfg(windows)]
fn os_string(wtf8: &[u8]) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    OsString::from_wide(&crowbar_index::to_utf16(wtf8))
}

/// The bytes are the name as the disk holds it, whatever they are.
#[cfg(unix)]
fn os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

/// Where the last separator is, if any. Elsewhere than on Windows, `\` is a
/// letter like any other.
fn last_separator(bytes: &[u8]) -> Option<usize> {
    bytes
        .iter()
        .rposition(|&b| b == b'/' || (cfg!(windows) && b == b'\\'))
}

/// The last component of an entry's name: the name itself in a folder, the
/// file name in search results.
pub fn leaf(name: &OsStr) -> &OsStr {
    let bytes = name.as_encoded_bytes();
    match last_separator(bytes) {
        // SAFETY: splitting right after an ASCII separator keeps the bytes a
        // valid OsStr encoding.
        Some(at) => unsafe { OsStr::from_encoded_bytes_unchecked(&bytes[at + 1..]) },
        None => name,
    }
}

/// The name `entry` is shown with, sorted and found by: display only, its
/// path is made of [`Entry::name`].
pub fn shown(entry: &Entry) -> &OsStr {
    match &entry.shown {
        Some(name) => name,
        None => leaf(&entry.name),
    }
}

/// The folder part of a full-path name (empty for a plain name). A drive
/// root keeps its separator (`C:\`, `/`).
pub fn parent(name: &OsStr) -> &OsStr {
    let bytes = name.as_encoded_bytes();
    match last_separator(bytes) {
        Some(at) => {
            let root = if cfg!(windows) {
                at > 0 && bytes[at - 1] == b':'
            } else {
                at == 0
            };
            let end = if root { at + 1 } else { at };
            // SAFETY: as in `leaf`: the cut is at or right after an ASCII
            // separator.
            unsafe { OsStr::from_encoded_bytes_unchecked(&bytes[..end]) }
        }
        None => OsStr::new(""),
    }
}

/// Size, date, hidden and folder flags from the file system. Metadata only:
/// a cloud-only file stays in the cloud. One that is gone, or that the user
/// may not see, has no size or date, whatever the index said.
fn fill(entry: &mut Entry) {
    let Some(m) = metadata(&entry.name) else {
        (entry.size, entry.modified) = (0, None);
        return;
    };
    entry.size = if m.is_dir { 0 } else { m.size };
    entry.modified = m.modified;
    entry.is_dir = m.is_dir;
    entry.hidden = m.hidden;
    entry.cloud = m.cloud;
}

struct Meta {
    size: u64,
    modified: Option<SystemTime>,
    is_dir: bool,
    hidden: bool,
    cloud: bool,
}

#[cfg(windows)]
fn metadata(path: &OsStr) -> Option<Meta> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA,
    };
    let mut wide: Vec<u16> = path.encode_wide().collect();
    if !wide.starts_with(&[b'\\' as u16, b'\\' as u16]) {
        wide.splice(0..0, r"\\?\".encode_utf16());
    }
    wide.push(0);
    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: a NUL-terminated path and a struct of the size this info level
    // writes, both alive across the call.
    unsafe {
        GetFileAttributesExW(
            PCWSTR(wide.as_ptr()),
            GetFileExInfoStandard,
            &mut data as *mut _ as *mut _,
        )
    }
    .ok()?;
    let time = data.ftLastWriteTime;
    let ticks = u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
    // FILETIME counts 100 ns ticks from 1601; Unix time starts 11644473600 s later.
    const UNIX_START: u64 = 116_444_736_000_000_000;
    let modified = ticks
        .checked_sub(UNIX_START)
        .map(|t| SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos(t.saturating_mul(100)));
    Some(Meta {
        size: u64::from(data.nFileSizeHigh) << 32 | u64::from(data.nFileSizeLow),
        modified: modified.filter(|_| ticks != 0),
        is_dir: data.dwFileAttributes & 0x10 != 0,
        hidden: data.dwFileAttributes & 0x2 != 0,
        cloud: crowbar_fs_engine::is_cloud(data.dwFileAttributes),
    })
}

// Runs on a search thread, never the UI thread.
#[cfg(not(windows))]
#[allow(clippy::disallowed_methods)]
fn metadata(path: &OsStr) -> Option<Meta> {
    let m = std::fs::symlink_metadata(path).ok()?;
    let leads = || crowbar_fs_engine::leads_to_folder(Path::new(path));
    Some(Meta {
        size: m.len(),
        modified: m.modified().ok(),
        is_dir: m.is_dir() || (m.is_symlink() && leads()),
        hidden: leaf(path).as_encoded_bytes().starts_with(b"."),
        cloud: false,
    })
}

/// Seconds since 1970, rounded down.
pub fn seconds(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => {
            let d = e.duration();
            let whole = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
            -whole - i64::from(d.subsec_nanos() > 0)
        }
    }
}

/// What every folder visit of one walk shares.
struct Walk<'a> {
    lister: &'a dyn Lister,
    query: &'a Query,
    cancel: &'a AtomicBool,
    found: &'a Sender<Found>,
    total: AtomicU64,
    sent: AtomicU32,
}

/// Walks `root` in parallel, sending the names that match `query` (up to
/// [`LIMIT`], counting all of them), never following links.
fn walk(
    lister: &dyn Lister,
    root: &Path,
    query: &Query,
    cancel: &AtomicBool,
    found: &Sender<Found>,
) {
    if query.filter().folders && query.filter().size.is_some() {
        let why = "Finding folders by size needs the search index";
        let _ = found.send(Found::Done(Err(why.into())));
        return;
    }
    let w = Walk {
        lister,
        query,
        cancel,
        found,
        total: AtomicU64::new(0),
        sent: AtomicU32::new(0),
    };
    let result =
        on_walk_threads(|| rayon::scope(|s| visit(s, &w, root.to_path_buf()))).and_then(|r| r);
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let done = result.map_err(|e| format!("Cannot search {}: {e}", root.display()));
    // The final total, past what was sent.
    let _ = found.send(Found::Items(Vec::new(), w.total.load(Ordering::Relaxed)));
    let _ = found.send(Found::Done(done));
}

// The listing runs on the walk's own threads, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn visit<'s>(scope: &rayon::Scope<'s>, w: &'s Walk<'s>, dir: PathBuf) -> std::io::Result<()> {
    w.lister.list_in_walk(&dir, &mut |batch| {
        let mut hits = Vec::new();
        for entry in batch {
            if entry.is_dir && !entry.link {
                let sub = dir.join(&entry.name);
                // A subfolder that cannot be listed is skipped.
                scope.spawn(move |s| drop(visit(s, w, sub)));
            }
            let name = entry.name.as_encoded_bytes();
            let modified = entry.modified.map(seconds);
            let passes = w
                .query
                .filter()
                .matches(name, entry.is_dir, Some(entry.size), modified);
            if passes && w.query.rank_name(name, 0).is_some() {
                w.total.fetch_add(1, Ordering::Relaxed);
                if w.sent.fetch_add(1, Ordering::Relaxed) < LIMIT {
                    let path = dir.join(&entry.name);
                    // The walk leaves this out, and the filter goes without
                    // it, as in the index.
                    #[cfg(not(windows))]
                    let leads = entry.link && crowbar_fs_engine::leads_to_folder(&path);
                    #[cfg(windows)]
                    let leads = false;
                    hits.push(Entry {
                        name: path.into_os_string(),
                        is_dir: entry.is_dir || leads,
                        size: if leads { 0 } else { entry.size },
                        ..entry
                    });
                }
            }
        }
        if !hits.is_empty() {
            let _ = w
                .found
                .send(Found::Items(hits, w.total.load(Ordering::Relaxed)));
        }
        if w.cancel.load(Ordering::Relaxed) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
}

/// Whether this process runs elevated (as administrator).
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle needs no closing; `token` is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION of the size passed.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    }
    .is_ok();
    // SAFETY: closes the token opened above, once.
    let _ = unsafe { CloseHandle(token) };
    ok && elevation.TokenIsElevated != 0
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

// Tests make their own files to search.
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    #[cfg(unix)]
    fn leaf_and_parent_split_unix_paths() {
        assert_eq!(leaf(OsStr::new("/a/b.txt")), "b.txt");
        assert_eq!(leaf(OsStr::new(r"/a/b\c.txt")), r"b\c.txt");
        assert_eq!(parent(OsStr::new("/a/b.txt")), "/a");
        assert_eq!(parent(OsStr::new("/a:/b.txt")), "/a:");
        assert_eq!(parent(OsStr::new("/b.txt")), "/");
        assert_eq!(parent(OsStr::new("plain")), "");
    }

    #[test]
    #[cfg(windows)]
    fn leaf_and_parent_split_full_paths() {
        assert_eq!(leaf(OsStr::new(r"C:\a\b.txt")), "b.txt");
        assert_eq!(leaf(OsStr::new("plain.txt")), "plain.txt");
        assert_eq!(parent(OsStr::new(r"C:\a\b.txt")), r"C:\a");
        assert_eq!(parent(OsStr::new(r"C:\b.txt")), r"C:\");
        assert_eq!(parent(OsStr::new("plain")), "");
        assert_eq!(leaf(OsStr::new(r"C:\ünï\çödé.txt")), "çödé.txt");
    }

    #[test]
    fn index_hits_become_entries() {
        let e = entry_of(br"C:\Docs", 0x10 | 0x2);
        assert_eq!(e.name, OsString::from(r"C:\Docs"));
        assert!(e.is_dir && e.hidden && !e.link);
        assert_eq!((e.size, e.modified), (0, None));
    }

    /// Not on rayon's shared threads: the UI thread waits for those when it
    /// filters, and would wait for the whole walk.
    #[test]
    fn a_walk_runs_on_threads_of_its_own() {
        struct Noting(std::sync::Mutex<Vec<String>>);
        impl Lister for Noting {
            fn name(&self) -> &str {
                "noting"
            }
            fn list(
                &self,
                dir: &Path,
                sink: &mut crowbar_fs_engine::Sink<'_>,
            ) -> std::io::Result<()> {
                let thread = std::thread::current();
                let name = thread.name().unwrap_or("unnamed").to_owned();
                self.0.lock().unwrap().push(name);
                let mut sub = entry_of(b"sub", 0x10);
                sub.is_dir = dir.as_os_str() == "top";
                let _ = sink(vec![sub]);
                Ok(())
            }
        }
        let lister = Noting(std::sync::Mutex::default());
        let (query, never) = (Query::parse("sub"), AtomicBool::new(false));
        let (send, found) = crossbeam_channel::unbounded();
        walk(&lister, Path::new("top"), &query, &never, &send);
        drop(send);
        assert!(matches!(found.iter().last(), Some(Found::Done(Ok(())))));
        let threads = lister.0.into_inner().unwrap();
        assert_eq!(threads.len(), 2, "each folder once");
        let own = |t: &String| t.starts_with("crowbar-walk-");
        assert!(threads.iter().all(own), "{threads:?}");
    }

    fn collect(run: &SearchRun) -> (Vec<Entry>, u64, Result<(), String>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut entries, mut total) = (Vec::new(), 0);
        loop {
            match run
                .events()
                .recv_deadline(deadline)
                .expect("search timed out")
            {
                SearchEvent::Batch {
                    entries: batch,
                    total: t,
                } => {
                    entries.extend(batch);
                    total = t;
                }
                SearchEvent::Filled { .. } => {}
                SearchEvent::Done(r) => return (entries, total, r),
            }
        }
    }

    #[test]
    fn the_end_of_a_search_wakes_the_window() {
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let inner = Inner::new(Source::Walk(NoIndex::NotRunning), lister, Arc::new(|| {}));
        let searcher = Searcher {
            inner: Arc::new(inner),
        };
        let (wake, woken) = crossbeam_channel::unbounded();
        let scope = Scope::Folder(PathBuf::from("/no/such/folder"));
        let run = searcher.search("report", &scope, move || {
            let _ = wake.send(());
        });
        // After the last wake-up the channel is closed.
        let mut last = None;
        while woken
            .recv_timeout(std::time::Duration::from_secs(20))
            .is_ok()
        {
            last = loop {
                match run.events().try_recv() {
                    Ok(_) => {}
                    Err(e) => break Some(e),
                }
            };
        }
        assert_eq!(last, Some(crossbeam_channel::TryRecvError::Disconnected));
    }

    #[test]
    fn walking_finds_matches_below_a_folder() {
        let root = std::env::temp_dir().join(format!("crowbar-search-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        std::fs::write(root.join("Report.txt"), b"x").unwrap();
        std::fs::write(root.join("sub/deeper/old-report.pdf"), b"xy").unwrap();
        std::fs::write(root.join("sub/other.txt"), b"").unwrap();
        // Walking only: no index source here.
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let inner = Inner::new(Source::Walk(NoIndex::NotRunning), lister, Arc::new(|| {}));
        let searcher = Searcher {
            inner: Arc::new(inner),
        };
        let run = searcher.search("report", &Scope::Folder(root.clone()), || {});
        let (entries, total, result) = collect(&run);
        assert_eq!(result, Ok(()));
        assert_eq!(total, 2);
        let mut names: Vec<_> = entries.iter().map(|e| PathBuf::from(&e.name)).collect();
        names.sort();
        let deep = root.join("sub").join("deeper").join("old-report.pdf");
        assert_eq!(names, [root.join("Report.txt"), deep]);
        // Metadata comes from the listing itself.
        let pdf = entries
            .iter()
            .find(|e| leaf(&e.name) == "old-report.pdf")
            .unwrap();
        assert_eq!(pdf.size, 2);
        assert!(pdf.modified.is_some());
        // Filters, alone and with a word.
        let found = |text: &str| {
            let run = searcher.search(text, &Scope::Folder(root.clone()), || {});
            let (entries, total, result) = collect(&run);
            assert_eq!((result, total), (Ok(()), entries.len() as u64), "{text}");
            let mut names: Vec<_> = entries
                .iter()
                .map(|e| leaf(&e.name).to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(found("size:>0"), ["Report.txt", "old-report.pdf"]);
        assert_eq!(found("report size:2"), ["old-report.pdf"]);
        assert_eq!(found("type:folder"), ["deeper", "sub"]);
        assert_eq!(found("ext:txt modified:<1h"), ["Report.txt", "other.txt"]);
        assert_eq!(found("modified:>1h"), [""; 0]);
        for wrong in ["report size:abc", "type:folder size:>1"] {
            let run = searcher.search(wrong, &Scope::Folder(root.clone()), || {});
            let (entries, _, result) = collect(&run);
            assert!(entries.is_empty() && result.is_err(), "{wrong}");
        }
        // All drives cannot be walked.
        let (_, _, result) = collect(&searcher.search("report", &Scope::AllDrives, || {}));
        assert!(result.unwrap_err().contains("index"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The app's own path to the Linux index: what it has, what is walked
    /// for instead, and what turning it off does.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_linux_index_answers_and_walking_fills_in() {
        use crowbar_index::proto::VolumeState;
        use std::os::unix::ffi::OsStrExt;
        let base = std::env::temp_dir().join(format!("crowbar-app-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (disk, usb) = (base.join("disk"), base.join("usb"));
        std::fs::create_dir_all(disk.join("sub")).unwrap();
        std::fs::create_dir_all(usb.join("sub")).unwrap();
        let odd = disk
            .join("sub")
            .join(OsStr::from_bytes(b"re\\port \xff.txt"));
        std::fs::write(&odd, b"abc").unwrap();
        std::fs::write(disk.join("sub/.report"), b"x").unwrap();
        std::fs::write(usb.join("sub/report"), b"12345").unwrap();
        let file = base.join("saved");
        let mut options = crowbar_index::local::Options::everything(Some(file.clone()));
        (options.root, options.home) = (disk.clone(), Some(disk.clone()));
        options.mounts = Some(Default::default());
        let engine = Arc::new(LocalEngine::start(options, || {}).unwrap());
        while engine.status()[0].state != VolumeState::Ready {
            std::thread::sleep(Duration::from_millis(2));
        }
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let inner = Inner::new(Source::InProcess, lister, Arc::new(|| {}));
        inner.local.set(Some(engine));
        inner.local_changed();
        let searcher = Searcher {
            inner: Arc::new(inner),
        };
        assert!(searcher.is_instant());
        let (entries, total, result) = collect(&searcher.search("port", &Scope::AllDrives, || {}));
        assert_eq!((total, result), (2, Ok(())));
        let e = entries.iter().find(|e| !e.hidden).unwrap();
        assert_eq!(e.name, odd.as_os_str());
        assert_eq!(leaf(&e.name).as_bytes(), b"re\\port \xff.txt");
        assert_eq!(parent(&e.name), disk.join("sub").as_os_str());
        // Filters: the index and walking the same folder find the same.
        let names = |entries: Vec<Entry>| {
            let mut names: Vec<_> = entries.into_iter().map(|e| e.name).collect();
            names.sort();
            names
        };
        let walker = Searcher {
            inner: Arc::new(Inner::new(
                Source::Walk(NoIndex::Off),
                Arc::from(crowbar_fs_engine::default_lister()),
                Arc::new(|| {}),
            )),
        };
        let scope = Scope::Folder(disk.clone());
        for (text, count) in [
            ("size:>1", 1),
            ("size:1..3", 2),
            ("port ext:txt", 1),
            ("type:folder", 1),
            ("type:file", 2),
            ("modified:<1h", 2),
            ("size:>1gb", 0),
        ] {
            let (indexed, total, result) = collect(&searcher.search(text, &scope, || {}));
            assert_eq!((total, result), (count, Ok(())), "{text}");
            let (walked, _, _) = collect(&walker.search(text, &scope, || {}));
            assert_eq!(names(indexed), names(walked), "{text}");
        }
        let everywhere = |text| collect(&searcher.search(text, &Scope::AllDrives, || {}));
        assert_eq!(everywhere("type:folder size:4").1, 1);
        assert_eq!(everywhere("modified:<1h").1, 2);
        assert_eq!(everywhere("modified:>1h").1, 0);
        // Not indexed: walked.
        let scope = Scope::Folder(usb.clone());
        let (entries, _, _) = collect(&searcher.search("report", &scope, || {}));
        assert_eq!(entries[0].size, 5);
        let sizes = |path: &Path| {
            let stop = AtomicBool::new(false);
            searcher.asker().folder_sizes(path, &stop).unwrap()
        };
        let known = sizes(&disk);
        assert!(
            searcher.inner.local.engine().is_some(),
            "who asked and left ended the index"
        );
        assert_eq!((known.total, known.walked), (4, false));
        assert_eq!(known.of(OsStr::new("sub")), 4);
        // The map: the disk's from the index, the stick's walked for.
        let map = |path: &Path| {
            let ask = disk_map::Ask {
                folder: path.to_path_buf(),
                known: None,
                seen: Arc::default(),
                stop: Arc::default(),
            };
            searcher.size_map(ask, || {}).recv().unwrap().unwrap()
        };
        let (known, walk) = map(&disk);
        assert_eq!((known.total(), walk.is_none()), (4, true));
        assert_eq!(
            known.path(known.nodes.len() - 1).parent(),
            Some(&*disk.join("sub"))
        );
        let (found, walk) = map(&usb);
        assert_eq!((found.total(), walk.is_some()), (5, true));
        let walked = sizes(&usb);
        assert_eq!((walked.total, walked.walked), (5, true));
        // Off: the saved index goes, and searching everything says why not.
        assert!(file.exists());
        searcher.inner.switch_local(Some(file.clone()));
        assert!(!file.exists() && !searcher.is_instant());
        assert_eq!(searcher.source(), Source::Walk(NoIndex::Off));
        let (_, _, result) = collect(&searcher.search("report", &Scope::AllDrives, || {}));
        assert!(result.unwrap_err().contains("command palette"));
        assert_eq!(sizes(&disk).total, 4);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The index's sizes and dates show at once, and in the end the results
    /// are what the disk says, as if the index had said nothing.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_disk_has_the_last_word_on_sizes_and_dates() {
        use crowbar_index::proto::VolumeState;
        let dir = std::env::temp_dir().join(format!("crowbar-app-details-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("thing folder")).unwrap();
        // More than the index looks at before it answers, and than a chunk.
        let file = |i: usize| dir.join(format!("thing {i:04}"));
        for i in 0..1200 {
            std::fs::write(file(i), vec![b'x'; i % 7]).unwrap();
        }
        let start = SystemTime::UNIX_EPOCH;
        let date = |i, time| {
            let opened = std::fs::File::open(file(i)).unwrap();
            opened.set_modified(time).unwrap();
        };
        date(700, start - Duration::from_secs(9));
        date(701, start + Duration::new(1_700_000_000, 123_456_700));
        date(702, start + Duration::from_secs(9_000_000_000));
        date(703, start);
        for (name, target) in [("thing link", "thing folder"), ("thing lost", "nowhere")] {
            std::os::unix::fs::symlink(target, dir.join(name)).unwrap();
        }
        let mut options = crowbar_index::local::Options::everything(None);
        (options.root, options.home, options.watches) = (dir.clone(), None, 0);
        options.mounts = Some(Default::default());
        let engine = Arc::new(LocalEngine::start(options, || {}).unwrap());
        while engine.status()[0].state != VolumeState::Ready {
            std::thread::sleep(Duration::from_millis(2));
        }
        // The index does not see these.
        std::fs::write(file(800), vec![b'x'; 5000]).unwrap();
        date(801, start + Duration::from_secs(1_000_000_000));
        std::fs::remove_file(file(1100)).unwrap();
        std::fs::remove_file(file(1101)).unwrap();
        std::fs::create_dir(file(1101)).unwrap();
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let inner = Inner::new(Source::InProcess, lister, Arc::new(|| {}));
        inner.local.set(Some(engine));
        inner.local_changed();
        let searcher = Searcher {
            inner: Arc::new(inner),
        };
        let run = searcher.search("thing", &Scope::AllDrives, || {});
        let mut chunks: Vec<Vec<Entry>> = Vec::new();
        let (mut done, mut filled) = (false, Vec::new());
        for event in run.events() {
            match event {
                SearchEvent::Batch { entries, .. } => {
                    for e in &entries {
                        assert_eq!(e.modified.is_some_and(is_rough), !e.is_dir, "{e:?}");
                    }
                    chunks.push(entries);
                }
                SearchEvent::Done(result) => {
                    result.unwrap();
                    done = true;
                }
                SearchEvent::Filled { chunk, entries } => {
                    assert!(done && chunks[chunk].len() == entries.len());
                    filled.push(chunk);
                    chunks[chunk] = entries;
                }
            }
        }
        assert_eq!(filled[0], 0, "the best first");
        assert_eq!(chunks.len(), 3);
        let all: Vec<Entry> = chunks.into_iter().flatten().collect();
        assert_eq!(all.len(), 1203);
        for e in &all {
            let attributes = if e.link { 0x400 } else { 0 };
            let mut asked = entry_of(e.name.as_encoded_bytes(), attributes);
            fill(&mut asked);
            assert_eq!(*e, asked);
        }
        let of = |i| all.iter().find(|e| Path::new(&e.name) == file(i)).unwrap();
        assert_eq!(of(800).size, 5000);
        assert_eq!((of(1100).size, of(1100).modified), (0, None));
        assert!(of(1101).is_dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The helper says how the drives are every few seconds.
    #[test]
    fn the_same_status_again_draws_nothing() {
        use crowbar_index::proto::VolumeState;
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let frames = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&frames);
        let notify = Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        let inner = Inner::new(Source::Helper, lister, notify);
        let status = |state| {
            vec![VolumeStatus {
                root: "C:\\".into(),
                state,
                records: 1,
                memory: 0,
                detail: String::new(),
            }]
        };
        inner.set_volumes(status(VolumeState::Loading));
        inner.set_volumes(status(VolumeState::Loading));
        assert_eq!(frames.load(Ordering::Relaxed), 1);
        inner.set_volumes(status(VolumeState::Ready));
        assert_eq!(frames.load(Ordering::Relaxed), 2);
        // A temporary file somewhere: known, but no frame for it.
        let mut one_more = status(VolumeState::Ready);
        one_more[0].records += 1;
        one_more[0].memory += 64;
        inner.set_volumes(one_more.clone());
        assert_eq!(frames.load(Ordering::Relaxed), 2);
        assert_eq!(*inner.volumes.lock().unwrap(), one_more);
        // While a drive is read, its count is how far it is.
        one_more[0].state = VolumeState::Rebuilding;
        inner.set_volumes(one_more.clone());
        one_more[0].records += 1;
        inner.set_volumes(one_more);
        assert_eq!(frames.load(Ordering::Relaxed), 4);
    }

    /// The helper's service restarts while the app runs.
    #[test]
    #[cfg(unix)]
    fn a_helper_that_comes_back_is_used_again() {
        use crowbar_index::proto::Response;
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let searcher = Searcher {
            inner: Arc::new(Inner::new(Source::Starting, lister, Arc::new(|| {}))),
        };
        let wait = |wanted: &dyn Fn(Source) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !wanted(searcher.source()) {
                assert!(Instant::now() < deadline, "{:?}", searcher.source());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let (helpers, connected) = crossbeam_channel::unbounded();
        let dial = move || {
            let (client, helper) = hub::tests::Helper::dial();
            helper.say(&Response::Status(Vec::new()));
            let _ = helpers.send(helper);
            Ok(client)
        };
        searcher.inner.connect_helper(dial.clone());
        wait(&|s| s == Source::Helper);
        let helper = connected.recv().unwrap();
        // Who only asks leaves the connection as it is.
        drop(searcher.asker());
        assert!(lock(&searcher.inner.hub).is_some());
        assert!(lock(&searcher.inner.connecting).is_some());
        helper.leave();
        wait(&|s| matches!(s, Source::Walk(NoIndex::Failed(_))));
        wait(&|s| s == Source::Helper);
        connected.recv().unwrap();
        // Asked for again (it was installed anew): the thread before ends.
        searcher.inner.connect_helper(dial);
        wait(&|s| s == Source::Helper);
        let last = connected.recv().unwrap();
        // Another version is not asked again and again.
        last.leave();
        let (asked, answers) = crossbeam_channel::unbounded();
        searcher.inner.connect_helper(move || {
            let _ = asked.send(());
            Err(ConnectError::Version { helper: 99 })
        });
        wait(&|s| s == Source::Walk(NoIndex::Version { helper: 99 }));
        assert_eq!(answers.iter().count(), 1);
    }

    /// Against a running helper (`crowbar-helper run`): the app's own
    /// search path end to end, with timings.
    #[test]
    #[ignore = "needs a running crowbar-helper"]
    fn searches_a_running_helper() {
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let searcher = Searcher::start(false, lister, || {});
        let deadline = Instant::now() + Duration::from_secs(5);
        while searcher.source() == Source::Starting && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(searcher.source(), Source::Helper);
        let here = std::env::current_dir().unwrap();
        for (text, scope) in [
            ("notepad", Scope::AllDrives),
            ("e", Scope::AllDrives),
            ("*.rs", Scope::Folder(here.clone())),
            ("zzqxj", Scope::AllDrives),
        ] {
            let started = Instant::now();
            let run = searcher.search(text, &scope, || {});
            let (mut first, mut done, mut filled) = (None, None, 0);
            let mut first_dates = None;
            let (mut shown, mut total, mut sized) = (0, 0, 0);
            loop {
                match run.events().recv_timeout(Duration::from_secs(20)).unwrap() {
                    SearchEvent::Batch { entries, total: t } => {
                        first.get_or_insert(started.elapsed());
                        shown += entries.len();
                        total = t;
                    }
                    SearchEvent::Done(r) => {
                        r.unwrap();
                        done = Some(started.elapsed());
                        if shown == 0 {
                            break;
                        }
                    }
                    SearchEvent::Filled { entries, .. } => {
                        first_dates.get_or_insert(started.elapsed());
                        filled += entries.len();
                        sized += entries.iter().filter(|e| e.modified.is_some()).count();
                        if filled == shown {
                            break;
                        }
                    }
                }
            }
            println!(
                "{text:>8} {:>10}: {shown} of {total}, first {:?}, done {:?}, first dates {:?}, all dates {:?} ({sized} dated)",
                if scope == Scope::AllDrives { "all" } else { "folder" },
                first.unwrap_or_default(),
                done.unwrap_or_default(),
                first_dates.unwrap_or_default(),
                started.elapsed(),
            );
            assert!(sized * 10 >= filled * 9, "most results get a date");
        }
    }

    /// What the drop-down waits for on each keystroke: the full search it
    /// used to run against `suggest`, both to the first rows and to the end,
    /// median of 5. Typing "report" letter by letter, then a few more.
    #[test]
    #[ignore = "needs a running crowbar-helper"]
    fn drop_down_timings() {
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let searcher = Searcher::start(false, lister, || {});
        let deadline = Instant::now() + Duration::from_secs(5);
        while searcher.source() == Source::Starting && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(searcher.source(), Source::Helper);
        // (first rows, done) of one run.
        let time = |run: SearchRun, started: Instant| {
            let mut first = None;
            loop {
                match run.events().recv_timeout(Duration::from_secs(20)).unwrap() {
                    SearchEvent::Batch { .. } => {
                        first.get_or_insert(started.elapsed());
                    }
                    SearchEvent::Done(r) => {
                        r.unwrap();
                        let done = started.elapsed();
                        return (first.unwrap_or(done), done);
                    }
                    SearchEvent::Filled { .. } => {}
                }
            }
        };
        let median = |mut v: Vec<Duration>| {
            v.sort();
            v[v.len() / 2]
        };
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        for text in ["r", "re", "rep", "repo", "report", "e", "explorer", "zzqxj"] {
            let (mut full, mut suggest) = (Vec::new(), Vec::new());
            for _ in 0..5 {
                let started = Instant::now();
                full.push(time(
                    searcher.search(text, &Scope::AllDrives, || {}),
                    started,
                ));
                let started = Instant::now();
                suggest.push(time(searcher.suggest(text, || {}), started));
            }
            let first = |v: &[(Duration, Duration)]| median(v.iter().map(|t| t.0).collect());
            let done = |v: &[(Duration, Duration)]| median(v.iter().map(|t| t.1).collect());
            println!(
                "{text:>9}: full search first {:6.1} ms, done {:6.1} ms | drop-down first {:5.1} ms, done {:5.1} ms",
                ms(first(&full)),
                ms(done(&full)),
                ms(first(&suggest)),
                ms(done(&suggest)),
            );
        }
    }

    /// How long results take on this computer's own disks, medians of 15: until
    /// the search is done, until the last size and date is there, and until
    /// nothing more comes.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "reads every folder of this computer's disks"]
    fn details_timings() {
        use crowbar_index::proto::VolumeState;
        let mut options = crowbar_index::local::Options::everything(None);
        options.watches = 0;
        let engine = Arc::new(LocalEngine::start(options, || {}).unwrap());
        while engine.status()[0].state != VolumeState::Ready {
            std::thread::sleep(Duration::from_millis(20));
        }
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let inner = Inner::new(Source::InProcess, lister, Arc::new(|| {}));
        inner.local.set(Some(engine));
        inner.local_changed();
        let searcher = Searcher {
            inner: Arc::new(inner),
        };
        for text in ["e", "type:file e", "type:folder e"] {
            for limit in [1_000, 10_000, 100_000] {
                let mut times = [const { Vec::new() }; 3];
                let (mut shown, mut blank, mut asked) = (0, 0, 0);
                for run in 0..16 {
                    let started = Instant::now();
                    let run_of = searcher.start_job(text, &Scope::AllDrives, limit, true, || {});
                    let (mut done, mut last) = (started, started);
                    let mut dated: Vec<Vec<bool>> = Vec::new();
                    let is_dated = |e: &Entry| e.modified.is_some();
                    for event in run_of.events() {
                        match event {
                            SearchEvent::Batch { entries, .. } => {
                                dated.push(entries.iter().map(is_dated).collect());
                            }
                            SearchEvent::Done(r) => {
                                r.unwrap();
                                done = Instant::now();
                                last = done;
                                blank = dated.iter().flatten().filter(|d| !**d).count();
                            }
                            SearchEvent::Filled { chunk, entries } => {
                                let now: Vec<bool> = entries.iter().map(is_dated).collect();
                                if now != std::mem::replace(&mut dated[chunk], now.clone()) {
                                    last = Instant::now();
                                }
                                asked += usize::from(run == 0);
                            }
                        }
                    }
                    shown = dated.iter().map(Vec::len).sum();
                    // The first one warms up.
                    if run > 0 {
                        for (all, at) in times.iter_mut().zip([done, last, Instant::now()]) {
                            all.push((at - started).as_secs_f64() * 1e3);
                        }
                    }
                }
                let [done, last, over] = times.map(|mut all| {
                    all.sort_by(f64::total_cmp);
                    all[all.len() / 2]
                });
                println!(
                    "{text:<14} {shown:>7} results, {blank} blank: done {done:6.1} ms, last detail {last:6.1} ms, \
                     over {over:6.1} ms ({asked} updates)"
                );
            }
        }
    }

    /// Walked for or from the index, a link to a folder opens as one. The
    /// filters go by what it is itself.
    #[cfg(target_os = "linux")]
    #[test]
    fn links_to_folders_are_found_as_folders() {
        let dir = std::env::temp_dir().join(format!("crowbar-search-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        for (name, target) in [("link a", "real"), ("link b", "nowhere")] {
            std::os::unix::fs::symlink(target, dir.join(name)).unwrap();
        }
        let lister: Arc<dyn Lister> = Arc::from(crowbar_fs_engine::default_lister());
        let walker = Searcher {
            inner: Arc::new(Inner::new(
                Source::Walk(NoIndex::Off),
                lister,
                Arc::new(|| {}),
            )),
        };
        let find = |text| {
            let run = walker.search(text, &Scope::Folder(dir.clone()), || {});
            let (mut found, _, result) = collect(&run);
            assert_eq!(result, Ok(()));
            found.sort_by(|a, b| a.name.cmp(&b.name));
            found
        };
        let walked = find("link");
        let of = |e: &Entry| (e.is_dir, e.link);
        let seen: Vec<_> = walked.iter().map(of).collect();
        assert_eq!(seen, [(true, true), (false, true)]);
        assert_eq!(find("link type:folder"), []);
        for walked in &walked {
            let mut hit = entry_of(walked.name.as_encoded_bytes(), 0x400);
            fill(&mut hit);
            assert_eq!(hit, *walked);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn metadata_fills_size_and_date() {
        let file =
            std::env::temp_dir().join(format!("crowbar-search-meta-{}.bin", std::process::id()));
        std::fs::write(&file, [0u8; 1234]).unwrap();
        let mut e = entry_of(file.as_os_str().as_encoded_bytes(), 0);
        fill(&mut e);
        assert_eq!(e.size, 1234);
        let age = SystemTime::now()
            .duration_since(e.modified.unwrap())
            .unwrap_or_default();
        assert!(age < Duration::from_secs(60), "{age:?}");
        std::fs::remove_file(&file).unwrap();
        // A file gone meanwhile keeps what it had.
        let mut gone = entry_of(br"C:\no\such\file.txt", 0);
        fill(&mut gone);
        assert_eq!((gone.size, gone.modified), (0, None));
    }
}
