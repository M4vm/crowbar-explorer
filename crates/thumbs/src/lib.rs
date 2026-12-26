//! Thumbnails: requests in, decoded pictures out, on worker threads.
//!
//! The app asks for what is on screen with [`Thumbnailer::submit`]. Each call
//! replaces everything still waiting, so pictures for tiles scrolled away are
//! never decoded. Answers come back as [`Done`] on a channel, and `notify` is
//! called after each one so the UI can repaint.
//!
//! Rules every source follows:
//! - A cloud-only file ([`Entry::cloud`]) is never read: reading it would
//!   download it. It only gets [`Decoder::cached_only`] (on Windows, what
//!   Windows' own thumbnail cache already has).
//! - Decoders run on these workers only, never on the UI thread.
//! - Files on network drives are decoded by at most [`MAX_REMOTE`] workers
//!   at a time, each with a timeout ([`Drives`]), so a slow share never
//!   holds up local thumbnails.
//! - Files on spinning hard disks are read by at most [`MAX_SPINNING`]
//!   workers at a time, each file whole before it is decoded: more readers,
//!   or a decoder's small reads between bits of decoding, make the disk
//!   seek. Decoding still runs on every worker.
//!
//! With a [`Cache`], a request goes: cache (answered as BC7, never reading
//! the file) → decoder → answered at once as RGBA → BC7 encoded and stored
//! for next time (kept as RGBA where BC7 cannot be made, or the GPU does not
//! take it: [`Cache::rgba_only`]). Cache hits jump the queue: pictures seen
//! before appear first.
//!
//! On Windows the decoder tries WIC (pictures), then Media Foundation
//! (video), then the shell's thumbnail providers (everything else).
//! Elsewhere it takes the desktop's shared thumbnail cache, then decodes
//! pictures itself ([`freedesktop`]). On Linux other files (videos, PDFs,
//! documents) are made by programs, on threads of their own so the workers
//! stay free for pictures ([`Decoder::run_program`]).

pub mod bc7;
pub mod cache;
#[cfg(any(not(windows), test))]
mod freedesktop;
mod orient;
#[cfg(target_os = "linux")]
mod programs;
#[cfg(windows)]
mod shell;
#[cfg(windows)]
mod sources;
pub mod timed;
#[cfg(windows)]
mod video;
#[cfg(windows)]
mod wic;

pub use cache::{Cache, Key};
pub use orient::orient;

use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use timed::{Apartment, Timed};

/// One thumbnail wanted: a file as the listing saw it, at a size.
///
/// Size and modified time are part of it, so a file that changed is a new
/// request and never gets the old picture.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Request {
    pub path: PathBuf,
    /// Longest side wanted, in pixels. Smaller images keep their own size.
    pub edge: u32,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// From [`Entry::cloud`]: the data is not on this disk.
    pub cloud: bool,
}

impl Request {
    /// A request for `entry` in `folder`.
    pub fn new(folder: &Path, entry: &Entry, edge: u32) -> Self {
        Self {
            path: folder.join(&entry.name),
            edge,
            size: entry.size,
            modified: entry.modified,
            cloud: entry.cloud,
        }
    }
}

/// A decoded thumbnail: premultiplied RGBA, 8 bits a channel, rows packed
/// (`width * 4` bytes each), already turned upright (EXIF orientation).
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Image({}x{})", self.width, self.height)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("the file's data is in the cloud, not on this disk")]
    Cloud,
    #[error("no thumbnail source for this type of file")]
    Unsupported,
    #[error("the picture is too large ({0} x {1})")]
    TooLarge(u32, u32),
    #[error("{0}")]
    Decode(String),
    #[error("making the thumbnail took too long")]
    TimedOut,
    /// Not tried: another one from the same share, or of the same type, took
    /// too long a short while ago ([`Timed`]).
    #[error("the share or the program did not answer before")]
    Refused,
    /// It could not be read (no permission, a share that went away): says
    /// nothing about its type.
    #[error("{0}")]
    Unreadable(String),
    /// Not tried, for a reason that says nothing about its type.
    #[error("no thumbnail made: {0}")]
    Skipped(&'static str),
    /// From [`Decoder::decode`] only, never an answer: a program can make
    /// it ([`Decoder::run_program`]).
    #[error("a program makes this thumbnail")]
    NeedsProgram,
}

/// Whether a Windows error (an `HRESULT`) is about reading a file, and not
/// about what is in it: no permission, in use, or a disk or a share that is
/// not there. The other errors may as well mean that nothing here can make a
/// thumbnail of it.
#[cfg(any(windows, test))]
fn is_unreadable(hresult: i32) -> bool {
    /// Win32 error codes (`winerror.h`), low to high.
    const CODES: [u32; 17] = [
        5,    // ERROR_ACCESS_DENIED
        21,   // ERROR_NOT_READY
        32,   // ERROR_SHARING_VIOLATION
        33,   // ERROR_LOCK_VIOLATION
        51,   // ERROR_REM_NOT_LIST
        53,   // ERROR_BAD_NETPATH
        54,   // ERROR_NETWORK_BUSY
        55,   // ERROR_DEV_NOT_EXIST
        59,   // ERROR_UNEXP_NET_ERR
        64,   // ERROR_NETNAME_DELETED
        65,   // ERROR_NETWORK_ACCESS_DENIED
        67,   // ERROR_BAD_NET_NAME
        121,  // ERROR_SEM_TIMEOUT
        1231, // ERROR_NETWORK_UNREACHABLE
        1232, // ERROR_HOST_UNREACHABLE
        1326, // ERROR_LOGON_FAILURE
        1460, // ERROR_TIMEOUT
    ];
    let code = hresult as u32;
    match code >> 16 {
        // An error of Windows, or of its storage (STG_E_*: 5, 32 and 33 are
        // the same ones there).
        0x8007 => CODES.contains(&(code & 0xffff)),
        0x8003 => matches!(code & 0xffff, 5 | 32 | 33),
        _ => false,
    }
}

/// A thumbnail's pixels, as the GPU will take them.
#[derive(Clone, PartialEq, Eq)]
pub enum Pixels {
    /// Premultiplied RGBA, rows packed.
    Rgba(Vec<u8>),
    /// BC7 blocks of premultiplied RGBA, the edges padded to whole 4x4
    /// blocks (a texture for them is rounded up to multiples of 4).
    Bc7(Vec<u8>),
}

/// A finished thumbnail, `width` x `height` as shown.
#[derive(Clone, PartialEq, Eq)]
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
}

impl Thumb {
    /// Premultiplied RGBA, decoding BC7 on the CPU if need be (for GPUs
    /// without BC textures).
    pub fn to_rgba(&self) -> Vec<u8> {
        match &self.pixels {
            Pixels::Rgba(p) => p.clone(),
            Pixels::Bc7(b) => bc7::decode(self.width, self.height, b),
        }
    }
}

impl From<Image> for Thumb {
    fn from(i: Image) -> Self {
        Self {
            width: i.width,
            height: i.height,
            pixels: Pixels::Rgba(i.rgba),
        }
    }
}

impl std::fmt::Debug for Thumb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.pixels {
            Pixels::Rgba(_) => "RGBA",
            Pixels::Bc7(_) => "BC7",
        };
        write!(f, "Thumb({}x{} {kind})", self.width, self.height)
    }
}

/// The answer to one request.
#[derive(Debug)]
pub struct Done {
    pub request: Request,
    /// The generation that was current when the work started.
    pub generation: u64,
    pub result: Result<Thumb, Error>,
    /// Read from the disk cache rather than decoded.
    pub from_cache: bool,
}

/// Turns a file into a thumbnail. Called on worker threads only.
pub trait Decoder: Send + Sync + 'static {
    /// Reads the file. Never called for a cloud-only file.
    fn decode(&self, path: &Path, edge: u32) -> Result<Image, Error>;

    /// For a cloud-only file: a thumbnail only if one is already on this
    /// computer, without reading the file.
    fn cached_only(&self, _path: &Path, _edge: u32) -> Result<Image, Error> {
        Err(Error::Cloud)
    }

    /// Threads for [`Decoder::run_program`]: this many programs run at once.
    fn program_threads(&self) -> usize {
        0
    }

    /// Makes the thumbnail with another program, after [`Decoder::decode`]
    /// answered [`Error::NeedsProgram`]. The program is ended when
    /// `cancelled` turns true.
    fn run_program(
        &self,
        _path: &Path,
        _edge: u32,
        _cancelled: &dyn Fn() -> bool,
    ) -> Result<Image, Error> {
        Err(Error::Unsupported)
    }

    /// Whether [`Decoder::decode`] reads the whole file, so reading it ahead
    /// from a spinning disk pays.
    fn reads_whole(&self, _path: &Path) -> bool {
        true
    }
}

/// Pictures larger than this many pixels are refused (a damaged or hostile
/// header can claim 100,000 x 100,000). Off Windows by the memory they take
/// ([`freedesktop`]).
pub const MAX_PIXELS: u64 = 1 << 30;

/// The size of a thumbnail with longest side `edge`, aspect kept, at least 1x1.
/// Images already that small keep their size: thumbnails are never scaled up.
pub fn thumb_size(width: u32, height: u32, edge: u32) -> (u32, u32) {
    let (w, h, edge) = (width.max(1), height.max(1), edge.max(1));
    if w.max(h) <= edge {
        (w, h)
    } else if w >= h {
        (edge, ((h as u64 * edge as u64) / w as u64).max(1) as u32)
    } else {
        (((w as u64 * edge as u64) / h as u64).max(1) as u32, edge)
    }
}

/// The decoder for this platform: WIC, Media Foundation and the shell on
/// Windows; elsewhere the desktop's shared thumbnail cache and pictures
/// decoded in Rust.
pub fn default_decoder() -> Arc<dyn Decoder> {
    #[cfg(windows)]
    {
        Arc::new(sources::Sources::default())
    }
    #[cfg(not(windows))]
    {
        Arc::new(freedesktop::Freedesktop::new())
    }
}

/// At most this many decoded pictures wait for their cache write (256 KB
/// each at 256 px); past it, a worker stores its own picture straight away, as
/// RGBA (an encode costs up to 20 ms), and it is made BC7 later.
pub const MAX_STORES: usize = 256;

/// At most this many workers store and encode at once: an encode on every
/// core takes the UI thread's too, and a grid still scrolling stutters.
const STORERS: usize = 2;

/// What is in the cache as RGBA is made BC7 once nothing was asked for this
/// long: not while the user scrolls.
const QUIET: Duration = Duration::from_millis(500);

/// Which source makes a file's thumbnail (by its name only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// WIC: a picture format an installed decoder takes.
    Picture,
    /// Media Foundation (the shell when it cannot).
    Video,
    /// The shell's thumbnail providers, if one is registered for the type.
    Shell,
}

/// The source [`default_decoder`] tries first for `path`.
pub fn source_of(path: &Path) -> Source {
    #[cfg(windows)]
    {
        if wic::is_picture(path) {
            Source::Picture
        } else if video::is_video(path) {
            Source::Video
        } else {
            Source::Shell
        }
    }
    #[cfg(not(windows))]
    {
        if freedesktop::is_picture(path) {
            Source::Picture
        } else {
            Source::Shell
        }
    }
}

/// Workers decoding files on network drives at once, at most.
pub const MAX_REMOTE: usize = 2;
/// How long a network file may take once its decode has started.
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(10);

/// Workers reading files on spinning hard disks at once, at most (all such
/// disks together). Measured on 80 x 12 MP JPEGs read cold from a 7200 rpm
/// disk: docs/BENCHMARKS.md, "Grid view (5e)".
pub const MAX_SPINNING: usize = 1;

/// The kind of drive a root is on: it decides how many workers read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Drive {
    /// A local drive without a seek penalty (SSD), or one that cannot be
    /// asked: every worker may read it.
    Local,
    /// A local drive with a seek penalty (a spinning hard disk): at most
    /// [`MAX_SPINNING`] workers.
    Spinning,
    /// A network drive: at most [`MAX_REMOTE`] workers, each with a timeout.
    Network,
}

/// How drives are told apart, and network files read.
pub struct Drives {
    /// The kind of drive a root (the path's first component: `C:\`,
    /// `\\server\share`, see [`root_of`]) is on. Asked once per root, on a
    /// worker.
    pub classify: Box<dyn Fn(&Path) -> Drive + Send + Sync>,
    /// Runs network decodes with a timeout; a share that times out is
    /// skipped for a while.
    pub network: Arc<Timed>,
}

impl Default for Drives {
    fn default() -> Self {
        Self {
            classify: Box::new(classify_root),
            network: Timed::new(
                "thumbs-network",
                MAX_REMOTE,
                NETWORK_TIMEOUT,
                Apartment::Multi,
            ),
        }
    }
}

/// The first component of `path`: its drive or share, as a key. On Linux
/// where the network share it is on is mounted, or `/`.
///
/// Asks no disk and no server.
pub fn root_of(path: &Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    if let Some(share) = crowbar_fs_engine::network_share(path) {
        return share;
    }
    match path.components().next() {
        Some(Component::Prefix(p)) => {
            let mut root = PathBuf::from(p.as_os_str());
            root.push(Component::RootDir);
            root
        }
        Some(c) => PathBuf::from(c.as_os_str()),
        None => PathBuf::new(),
    }
}

/// The kind of drive `root` (from [`root_of`]) is on. Network first: a
/// mapped drive letter is never asked about seeking.
pub fn classify_root(root: &Path) -> Drive {
    if is_remote_root(root) {
        Drive::Network
    } else if is_spinning_root(root) {
        Drive::Spinning
    } else {
        Drive::Local
    }
}

/// Whether `root` (from [`root_of`]) is a network drive: a share path, or a
/// drive letter mapped to one; on Linux a mounted share.
pub fn is_remote_root(root: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        match root.components().next() {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => drive_is_remote(d),
                _ => false,
            },
            _ => false,
        }
    }
    #[cfg(target_os = "linux")]
    {
        crowbar_fs_engine::network_share(root).is_some()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = root;
        false
    }
}

#[cfg(windows)]
fn drive_is_remote(letter: u8) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOTE: u32 = 4;
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: a NUL-terminated drive root alive across the call.
    unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_REMOTE }
}

pub use crowbar_fs_engine::is_spinning_root;

/// Worker threads for decoding: all cores but one, so the UI thread keeps one.
pub fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .saturating_sub(1)
        .max(1)
}

/// Files on drives that only a few workers may read at once.
struct Capped {
    waiting: VecDeque<Request>,
    /// Workers holding a reader's place now ([`Slot`]).
    busy: usize,
    max: usize,
}

impl Capped {
    fn new(max: usize) -> Self {
        Self {
            waiting: VecDeque::new(),
            busy: 0,
            max,
        }
    }

    /// The next file, if one more worker may read this kind of drive; it is
    /// counted busy until [`Capped::finish`].
    fn take(&mut self) -> Option<Request> {
        if self.busy >= self.max {
            return None;
        }
        let r = self.waiting.pop_front()?;
        self.busy += 1;
        Some(r)
    }

    fn finish(&mut self) {
        self.busy -= 1;
    }
}

struct State {
    generation: u64,
    /// Requests the cache has: served before any decoding.
    hits: VecDeque<Request>,
    /// Files on local SSDs, and files whose drive is not known yet.
    queue: VecDeque<Request>,
    /// Files on spinning hard disks, at most [`MAX_SPINNING`] read at once.
    spinning: Capped,
    /// Files on network drives, at most [`MAX_REMOTE`] read at once.
    remote: Capped,
    /// Files a program makes the thumbnail of, for the program threads.
    programs: VecDeque<Request>,
    /// Everything in the newest generation: a program working on anything
    /// else is ended.
    wanted: HashSet<Request>,
    /// Being decoded now. A new request equal to one of these is not queued
    /// again: its answer is already on the way.
    in_flight: HashSet<Request>,
    /// Roots a worker is asking about now. Requests on them stay where they
    /// are in the queue meanwhile, so the order asked for is kept.
    classifying: HashSet<PathBuf>,
    /// Decoded pictures waiting for their BC7 encode and cache write. Taken
    /// only when nothing waits to be decoded, so storing never slows down
    /// what is on screen. Kept across generations: it is finished work.
    stores: VecDeque<(Key, Image)>,
    /// Kept as RGBA in the cache, to be stored again as BC7 after `stores`.
    encodes: VecDeque<Key>,
    /// When requests last came in.
    asked: Instant,
    /// Workers storing or encoding now, at most [`STORERS`].
    storers: usize,
    /// Pictures being stored by the worker that made them, past [`MAX_STORES`].
    storing: usize,
    stop: bool,
}

impl State {
    /// The capped queue for `drive`, if it has one.
    fn capped(&mut self, drive: Drive) -> Option<&mut Capped> {
        match drive {
            Drive::Local => None,
            Drive::Spinning => Some(&mut self.spinning),
            Drive::Network => Some(&mut self.remote),
        }
    }

    /// Drops every request still waiting to be decoded.
    fn clear_waiting(&mut self) {
        self.hits.clear();
        self.queue.clear();
        self.spinning.waiting.clear();
        self.remote.waiting.clear();
        self.programs.clear();
        self.wanted.clear();
    }

    fn waiting(&self) -> usize {
        self.hits.len()
            + self.queue.len()
            + self.spinning.waiting.len()
            + self.remote.waiting.len()
            + self.programs.len()
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// Wakes the program threads: something in [`State::programs`].
    wake_programs: Condvar,
    decoder: Arc<dyn Decoder>,
    cache: Option<Arc<Cache>>,
    drives: Drives,
    /// The kind of drive each root seen so far is on.
    roots: Mutex<HashMap<PathBuf, Drive>>,
    done: Sender<Done>,
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A worker that panicked mid-update leaves nothing half-written that
        // matters here; keep going with the data as it is.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn roots(&self) -> MutexGuard<'_, HashMap<PathBuf, Drive>> {
        self.roots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The kind of drive `path` is on, if its root is known yet.
    fn known_drive(&self, path: &Path) -> Option<Drive> {
        self.roots().get(&root_of(path)).copied()
    }

    /// Asks what kind of drive `root` is on, once, and wakes the workers
    /// waiting on the answer.
    fn classify(&self, root: PathBuf) {
        let drive = (self.drives.classify)(&root);
        // Not kept for a share unmounted just now: it may come back there.
        if root_of(&root) == root {
            self.roots().insert(root.clone(), drive);
        }
        self.lock().classifying.remove(&root);
        self.wake.notify_all();
    }
}

/// Worker threads that decode requests, newest generation only.
pub struct Thumbnailer {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl Thumbnailer {
    /// Starts `threads` workers, with an optional disk cache. Answers arrive
    /// on the returned channel; `notify` runs after each one is sent.
    pub fn new(
        threads: usize,
        decoder: Arc<dyn Decoder>,
        cache: Option<Arc<Cache>>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> (Self, Receiver<Done>) {
        Self::with_drives(threads, decoder, cache, Drives::default(), notify)
    }

    /// [`Thumbnailer::new`], with drives told apart and network files read
    /// as `drives` says.
    pub fn with_drives(
        threads: usize,
        decoder: Arc<dyn Decoder>,
        cache: Option<Arc<Cache>>,
        drives: Drives,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> (Self, Receiver<Done>) {
        let (done, answers) = crossbeam_channel::unbounded();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                generation: 0,
                hits: VecDeque::new(),
                queue: VecDeque::new(),
                spinning: Capped::new(MAX_SPINNING),
                remote: Capped::new(MAX_REMOTE),
                programs: VecDeque::new(),
                wanted: HashSet::new(),
                in_flight: HashSet::new(),
                classifying: HashSet::new(),
                stores: VecDeque::new(),
                encodes: VecDeque::new(),
                asked: Instant::now(),
                storers: 0,
                storing: 0,
                stop: false,
            }),
            wake: Condvar::new(),
            wake_programs: Condvar::new(),
            decoder,
            cache,
            drives,
            roots: Mutex::new(HashMap::new()),
            done,
            notify: Box::new(notify),
        });
        let program_threads = shared.decoder.program_threads();
        let programs = (0..program_threads).filter_map(|i| {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name(format!("thumbs-program-{i}"))
                .spawn(move || work_programs(&shared))
                .ok()
        });
        let workers = (0..threads.max(1))
            .filter_map(|i| {
                let shared = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name(format!("thumbs-{i}"))
                    .spawn(move || work(&shared))
                    .ok()
            })
            .chain(programs)
            .collect();
        (Self { shared, workers }, answers)
    }

    /// Replaces every request still waiting with `requests`, in the order
    /// given (put the visible ones first). Returns the new generation.
    ///
    /// Requests already being decoded finish and are answered; equal ones
    /// in `requests` are not queued again. Programs making a thumbnail no
    /// longer in `requests` are ended, and that request gets no answer. Cached ones go first; checking
    /// the cache here only looks in memory.
    pub fn submit(&self, requests: Vec<Request>) -> u64 {
        // Hits never read the file; misses on a known spinning or network
        // drive wait in its own queue. Both looked up in memory only.
        let places: Vec<Place> = requests
            .iter()
            .map(|r| {
                let hit = self
                    .shared
                    .cache
                    .as_ref()
                    .zip(Key::of(r))
                    .is_some_and(|(c, k)| c.contains(&k));
                if hit {
                    Place::Hit
                } else {
                    match self.shared.known_drive(&r.path) {
                        Some(drive @ (Drive::Spinning | Drive::Network)) => Place::Capped(drive),
                        Some(Drive::Local) | None => Place::Queue,
                    }
                }
            })
            .collect();
        let mut state = self.shared.lock();
        state.generation += 1;
        state.asked = Instant::now();
        state.clear_waiting();
        let mut seen = HashSet::new();
        for (r, place) in requests.into_iter().zip(places) {
            if seen.insert(r.clone()) && !state.in_flight.contains(&r) {
                match place {
                    Place::Hit => state.hits.push_back(r),
                    Place::Queue => state.queue.push_back(r),
                    Place::Capped(drive) => match state.capped(drive) {
                        Some(capped) => capped.waiting.push_back(r),
                        None => state.queue.push_back(r),
                    },
                }
            }
        }
        state.wanted = seen;
        let generation = state.generation;
        drop(state);
        self.shared.wake.notify_all();
        generation
    }

    /// Shares that were too slow are asked again at the next request, not
    /// only when their pause is over (but not while one still hangs).
    pub fn retry(&self) {
        self.shared.drives.network.retry();
    }

    /// Drops every request still waiting.
    pub fn cancel(&self) -> u64 {
        self.submit(Vec::new())
    }

    pub fn generation(&self) -> u64 {
        self.shared.lock().generation
    }

    /// Requests waiting for a worker.
    pub fn waiting(&self) -> usize {
        self.shared.lock().waiting()
    }

    /// Whether every request is answered and every cache write done.
    pub fn idle(&self) -> bool {
        let state = self.shared.lock();
        state.waiting() == 0
            && state.stores.is_empty()
            && state.encodes.is_empty()
            && state.in_flight.is_empty()
            && state.storers == 0
            && state.storing == 0
    }
}

impl Drop for Thumbnailer {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stop = true;
            state.clear_waiting();
            // Unstored pictures are only lost cache entries.
            state.stores.clear();
            state.encodes.clear();
        }
        self.shared.wake.notify_all();
        self.shared.wake_programs.notify_all();
        // Each worker finishes at most the one picture it is on; programs
        // are ended.
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

enum Place {
    Hit,
    Queue,
    /// A spinning or network drive.
    Capped(Drive),
}

enum Job {
    /// Answer it, read from this kind of drive.
    Answer(Request, u64, Drive),
    /// Find out what kind of drive this root is.
    Classify(PathBuf),
    Store(Key, Image),
    /// Stored as RGBA: make it BC7.
    Encode(Key),
}

fn work(shared: &Shared) {
    loop {
        let job = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    return;
                }
                // A cache hit reads no file: no drive is asked for it.
                if let Some(r) = state.hits.pop_front() {
                    state.in_flight.insert(r.clone());
                    break Job::Answer(r, state.generation, Drive::Local);
                }
                if let Some(r) = state.queue.front() {
                    let root = root_of(&r.path);
                    match shared.known_drive(&root) {
                        Some(drive) => {
                            let Some(r) = state.queue.pop_front() else {
                                continue;
                            };
                            if let Some(capped) = state.capped(drive) {
                                capped.waiting.push_back(r);
                                continue;
                            }
                            state.in_flight.insert(r.clone());
                            break Job::Answer(r, state.generation, Drive::Local);
                        }
                        // The request stays in front while its root is asked
                        // about; the queue behind it waits (one quick ask).
                        None if state.classifying.insert(root.clone()) => {
                            break Job::Classify(root);
                        }
                        None => {}
                    }
                }
                let taken = [Drive::Spinning, Drive::Network]
                    .into_iter()
                    .find_map(|drive| {
                        let r = state.capped(drive)?.take()?;
                        Some((r, drive))
                    });
                if let Some((r, drive)) = taken {
                    state.in_flight.insert(r.clone());
                    break Job::Answer(r, state.generation, drive);
                }
                // One that is held back here is taken by the next to finish.
                if state.storers < STORERS {
                    if let Some((key, image)) = state.stores.pop_front() {
                        state.storers += 1;
                        break Job::Store(key, image);
                    }
                    if !state.encodes.is_empty() {
                        let rest = QUIET.saturating_sub(state.asked.elapsed());
                        if !rest.is_zero() {
                            let waited = shared.wake.wait_timeout(state, rest);
                            state = waited.unwrap_or_else(|e| e.into_inner()).0;
                            continue;
                        }
                        if let Some(key) = state.encodes.pop_front() {
                            state.storers += 1;
                            break Job::Encode(key);
                        }
                    }
                }
                state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        match job {
            Job::Classify(root) => shared.classify(root),
            Job::Answer(request, generation, drive) => {
                let mut slot = Slot {
                    shared,
                    drive,
                    held: drive != Drive::Local,
                };
                let alive = serve(shared, &request, generation, &mut slot);
                drop(slot);
                if !alive {
                    return; // nobody is listening any more
                }
            }
            Job::Store(key, image) => {
                store(shared, &key, |cache| cache.encoded(image));
                shared.lock().storers -= 1;
            }
            Job::Encode(key) => {
                if let Some(cache) = shared.cache.as_ref().filter(|c| c.writes()) {
                    let _ = cache.encode_again(&key);
                }
                shared.lock().storers -= 1;
            }
        }
    }
}

/// A program thread: makes the thumbnails that need another program, one at
/// a time, in the order asked.
fn work_programs(shared: &Shared) {
    loop {
        let (request, generation) = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    return;
                }
                if let Some(r) = state.programs.pop_front() {
                    state.in_flight.insert(r.clone());
                    break (r, state.generation);
                }
                state = shared
                    .wake_programs
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };
        let cancelled = || {
            let state = shared.lock();
            state.stop || !state.wanted.contains(&request)
        };
        let result = shared
            .decoder
            .run_program(&request.path, request.edge, &cancelled);
        if result.is_err() && cancelled() {
            let mut state = shared.lock();
            state.in_flight.remove(&request);
            // Asked for again since: it was not queued then, being in work.
            if state.wanted.contains(&request) && !state.stop {
                state.programs.push_front(request);
            }
            continue;
        }
        if !finish(shared, &request, generation, result) {
            return;
        }
    }
}

/// A worker's place among a capped drive's readers ([`Capped::take`]),
/// given back once: when the file is read, or at the latest when dropped.
struct Slot<'a> {
    shared: &'a Shared,
    drive: Drive,
    held: bool,
}

impl Slot<'_> {
    fn release(&mut self) {
        if std::mem::take(&mut self.held) {
            if let Some(capped) = self.shared.lock().capped(self.drive) {
                capped.finish();
            }
            self.shared.wake.notify_one();
        }
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// Files on a spinning disk up to this size are read whole before decoding
/// (see [`warm`]); larger ones keep their reader's place while decoding.
pub const MAX_WARM: u64 = 64 << 20;

/// Reads `path` from start to end in large blocks, so Windows' file cache
/// holds it and the decoder that follows reads memory, not the disk. One
/// sequential read is what a spinning disk does fastest; a decoder's own
/// small reads, between bits of decoding, are not.
///
/// False (nothing or part read) for a file larger than `max`, a cloud-only
/// one (never read: it would download), or one that cannot be read; the
/// decoder then reads it itself, and reports any error.
fn warm(path: &Path, max: u64) -> bool {
    use std::io::Read;
    #[cfg(windows)]
    if wic::check(path).is_err() {
        return false;
    }
    #[cfg(windows)]
    let opened = {
        use std::os::windows::fs::OpenOptionsExt;
        // Larger read-ahead. std shares the file for reading, writing and
        // deleting, so the user's own programs are never locked out.
        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
            .open(path)
    };
    #[cfg(not(windows))]
    let opened = crowbar_fs_engine::open_regular(path);
    let Ok(mut file) = opened else {
        return false;
    };
    if file
        .metadata()
        .map_or(true, |m| !m.is_file() || m.len() > max)
    {
        return false;
    }
    let mut block = vec![0u8; 1 << 20];
    loop {
        match file.read(&mut block) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// Runs the decoder for `request`: on this worker, or for a network file in
/// the network pool, with its timeout. A file on a spinning disk is read
/// whole first if it is small enough, and its reader's place given back
/// before the decode, so the next file is read while this one decodes.
fn read(
    shared: &Shared,
    request: &Request,
    slot: &mut Slot<'_>,
    cached_only: bool,
) -> Result<Image, Error> {
    let drive = slot.drive;
    if drive == Drive::Spinning
        && !cached_only
        && shared.decoder.reads_whole(&request.path)
        && warm(&request.path, MAX_WARM)
    {
        slot.release();
    }
    let decoder = Arc::clone(&shared.decoder);
    let (path, edge) = (request.path.clone(), request.edge);
    let run = move || {
        if cached_only {
            decoder.cached_only(&path, edge)
        } else {
            decoder.decode(&path, edge)
        }
    };
    let image = if drive == Drive::Network {
        // The share is the kind: one that hangs is skipped for a while.
        let kind = root_of(&request.path).to_string_lossy().into_owned();
        shared.drives.network.run(&kind, run)?
    } else {
        run()
    };
    slot.release();
    image
}

/// Writes what `thumb` makes to the cache, if this process does so.
fn store(shared: &Shared, key: &Key, thumb: impl FnOnce(&Cache) -> Thumb) {
    let Some(cache) = shared.cache.as_ref().filter(|c| c.writes()) else {
        return;
    };
    // A full or read-only disk only means no cache: nothing to report.
    let _ = cache.put(key, &thumb(cache));
}

/// Answers one request (exactly once), and queues a decoded picture the
/// cache keeps for storing. Returns false when the answer channel is closed.
/// Only passed on, not answered, when a program must make the thumbnail.
fn serve(shared: &Shared, request: &Request, generation: u64, slot: &mut Slot<'_>) -> bool {
    let cached = shared.cache.as_ref().zip(Key::of(request));
    // Cached thumbnails never read the file, so they are fine for cloud files.
    if let Some((cache, key)) = &cached {
        if let Some(thumb) = cache.get(key) {
            // Shown as it is; stored smaller when nothing else waits.
            if cache.keeps_bc7() && matches!(thumb.pixels, Pixels::Rgba(_)) {
                shared.lock().encodes.push_back(*key);
                shared.wake.notify_one();
            }
            return send(shared, request, generation, Ok(thumb), true);
        }
    }
    if request.cloud {
        // Only what is on this computer already, and not kept: it may be a
        // smaller picture scaled up.
        let answer = read(shared, request, slot, true).map(Thumb::from);
        return send(shared, request, generation, answer, false);
    }
    let result = read(shared, request, slot, false);
    if result == Err(Error::NeedsProgram) {
        let mut state = shared.lock();
        state.in_flight.remove(request);
        // Scrolled away meanwhile: dropped, as if it still waited.
        if state.wanted.contains(request) {
            state.programs.push_back(request.clone());
            shared.wake_programs.notify_one();
        }
        return true;
    }
    finish(shared, request, generation, result)
}

/// Sends an answer. Returns false when the answer channel is closed.
fn send(
    shared: &Shared,
    request: &Request,
    generation: u64,
    result: Result<Thumb, Error>,
    from_cache: bool,
) -> bool {
    // No longer "on the way" once sent: asked for again after this, it
    // is worked on again (even while its BC7 copy is still being stored).
    shared.lock().in_flight.remove(request);
    let sent = shared.done.send(Done {
        request: request.clone(),
        generation,
        result,
        from_cache,
    });
    if sent.is_ok() {
        (shared.notify)();
    }
    sent.is_ok()
}

/// Answers `request` with a freshly made picture (or why there is none), and
/// queues it for storing if the cache keeps its size. Returns false when the
/// answer channel is closed.
fn finish(
    shared: &Shared,
    request: &Request,
    generation: u64,
    result: Result<Image, Error>,
) -> bool {
    let send = |result: Result<Thumb, Error>| send(shared, request, generation, result, false);
    let image = match result {
        Ok(image) => image,
        Err(e) => return send(Err(e)),
    };
    let Some(key) = shared.cache.as_ref().and(Key::of(request)) else {
        return send(Ok(image.into()));
    };
    // On screen first, as RGBA; the BC7 encode is only for next time, and
    // waits until nothing else does. Queued before the answer goes out, so
    // the pool never looks idle with a write still to come.
    let answer: Thumb = image.clone().into();
    let mut state = shared.lock();
    let queued = state.stores.len() < MAX_STORES;
    if queued {
        state.stores.push_back((key, image.clone()));
    } else {
        state.storing += 1;
    }
    drop(state);
    if queued {
        shared.wake.notify_one();
    }
    let alive = send(Ok(answer));
    if !queued {
        store(shared, &key, |_| image.into());
        let mut state = shared.lock();
        state.storing -= 1;
        if shared.cache.as_ref().is_some_and(|c| c.keeps_bc7()) {
            state.encodes.push_back(key);
            drop(state);
            shared.wake.notify_one();
        }
    }
    alive
}

/// The width and height of the picture at `path`, from its first bytes.
/// Reads the disk: call it from a background thread.
#[cfg(not(windows))]
pub fn picture_size(path: &Path) -> Option<(u32, u32)> {
    let file = crowbar_fs_engine::open_regular(path).ok()?;
    let reader = image::ImageReader::new(std::io::BufReader::new(file));
    reader.with_guessed_format().ok()?.into_dimensions().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(10);

    fn req(name: &str) -> Request {
        Request {
            path: PathBuf::from(name),
            edge: 96,
            size: 1,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            cloud: false,
        }
    }

    /// Answers a 1x1 picture after the gate lets it through, counting calls.
    struct Gated {
        calls: AtomicUsize,
        gate: Receiver<()>,
        started: Sender<PathBuf>,
    }

    impl Decoder for Gated {
        fn decode(&self, path: &Path, _edge: u32) -> Result<Image, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = self.started.send(path.to_path_buf());
            let _ = self.gate.recv_timeout(WAIT);
            Ok(Image {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            })
        }
    }

    fn gated() -> (Arc<Gated>, Sender<()>, Receiver<PathBuf>) {
        let (open, gate) = crossbeam_channel::unbounded();
        let (started, starts) = crossbeam_channel::unbounded();
        let d = Arc::new(Gated {
            calls: AtomicUsize::new(0),
            gate,
            started,
        });
        (d, open, starts)
    }

    /// `*.video` needs a program, which runs until it is cancelled; anything
    /// else is made at once.
    struct Slow {
        started: Sender<PathBuf>,
        ended: Sender<PathBuf>,
    }

    impl Decoder for Slow {
        fn decode(&self, path: &Path, _edge: u32) -> Result<Image, Error> {
            if path.extension().is_some_and(|e| e == "video") {
                return Err(Error::NeedsProgram);
            }
            Ok(Image {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            })
        }

        fn program_threads(&self) -> usize {
            1
        }

        fn run_program(
            &self,
            path: &Path,
            _edge: u32,
            cancelled: &dyn Fn() -> bool,
        ) -> Result<Image, Error> {
            let _ = self.started.send(path.to_path_buf());
            while !cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = self.ended.send(path.to_path_buf());
            Err(Error::Skipped("cancelled"))
        }
    }

    #[test]
    fn programs_never_hold_up_pictures_and_end_when_not_wanted() {
        let (started, starts) = crossbeam_channel::unbounded();
        let (ended, ends) = crossbeam_channel::unbounded();
        let decoder = Arc::new(Slow { started, ended });
        let (t, answers) = Thumbnailer::new(1, decoder, None, || {});
        t.submit(vec![req("a.video"), req("b.video"), req("c.jpg")]);
        // The only worker is free: the picture comes while a program runs.
        let first = answers.recv_timeout(WAIT).unwrap();
        assert_eq!(first.request.path, PathBuf::from("c.jpg"));
        assert_eq!(starts.recv_timeout(WAIT).unwrap(), PathBuf::from("a.video"));
        // Still wanted: it goes on.
        t.submit(vec![req("a.video"), req("d.jpg")]);
        assert_eq!(
            answers.recv_timeout(WAIT).unwrap().request.path,
            PathBuf::from("d.jpg")
        );
        assert!(ends.is_empty());
        // Scrolled away: ended, no answer, and the new one starts.
        t.submit(vec![req("e.video")]);
        assert_eq!(ends.recv_timeout(WAIT).unwrap(), PathBuf::from("a.video"));
        assert_eq!(starts.recv_timeout(WAIT).unwrap(), PathBuf::from("e.video"));
        assert!(answers.is_empty());
        // Closing the pool ends it too.
        drop(t);
        assert_eq!(ends.recv_timeout(WAIT).unwrap(), PathBuf::from("e.video"));
    }

    struct Panics;

    impl Decoder for Panics {
        fn decode(&self, path: &Path, _edge: u32) -> Result<Image, Error> {
            panic!("a decoder was called for {}", path.display());
        }
    }

    #[test]
    fn windows_errors_about_reading_are_told_apart() {
        for e in [0x8007_0005u32, 0x8007_0020, 0x8007_0035, 0x8003_0005] {
            assert!(is_unreadable(e as i32), "{e:x}");
        }
        // Not implemented, no provider made one, an unknown picture format,
        // and what "not found" and "out of memory" are as Windows errors.
        for e in [
            0x8000_4001u32,
            0x8004_b200,
            0x8898_2f07,
            0x8007_0002,
            0x8007_000e,
        ] {
            assert!(!is_unreadable(e as i32), "{e:x}");
        }
    }

    #[test]
    fn sizes_keep_the_aspect_and_never_grow() {
        assert_eq!(thumb_size(4000, 3000, 256), (256, 192));
        assert_eq!(thumb_size(3000, 4000, 256), (192, 256));
        assert_eq!(thumb_size(257, 255, 256), (256, 254));
        assert_eq!(thumb_size(3, 1000, 256), (1, 256));
        assert_eq!(thumb_size(300, 300, 96), (96, 96));
        assert_eq!(thumb_size(49, 47, 256), (49, 47));
        assert_eq!(thumb_size(0, 0, 256), (1, 1));
        assert_eq!(thumb_size(10, 10, 0), (1, 1));
    }

    #[test]
    fn answers_come_in_the_order_asked() {
        let (d, open, _starts) = gated();
        for _ in 0..3 {
            open.send(()).unwrap();
        }
        let (t, answers) = Thumbnailer::new(1, d, None, || {});
        t.submit(vec![req("a"), req("b"), req("c")]);
        let got: Vec<PathBuf> = (0..3)
            .map(|_| answers.recv_timeout(WAIT).unwrap().request.path)
            .collect();
        assert_eq!(got, ["a", "b", "c"].map(PathBuf::from));
    }

    #[test]
    fn a_new_generation_drops_what_is_still_waiting() {
        let (d, open, starts) = gated();
        let (t, answers) = Thumbnailer::new(1, Arc::clone(&d) as Arc<dyn Decoder>, None, || {});
        let first = t.submit(vec![req("a"), req("b"), req("c")]);
        // The only worker is now inside "a".
        assert_eq!(starts.recv_timeout(WAIT).unwrap(), PathBuf::from("a"));
        let second = t.submit(vec![req("d")]);
        assert!(second > first);
        open.send(()).unwrap();
        open.send(()).unwrap();
        let a = answers.recv_timeout(WAIT).unwrap();
        let d2 = answers.recv_timeout(WAIT).unwrap();
        assert_eq!((a.request.path, a.generation), ("a".into(), first));
        assert_eq!((d2.request.path, d2.generation), ("d".into(), second));
        // "b" and "c" were never decoded.
        assert!(answers.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(d.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn work_in_flight_is_not_repeated() {
        let (d, open, starts) = gated();
        let (t, answers) = Thumbnailer::new(2, Arc::clone(&d) as Arc<dyn Decoder>, None, || {});
        t.submit(vec![req("a")]);
        starts.recv_timeout(WAIT).unwrap();
        // Still visible after a scroll: asked again, plus a duplicate.
        t.submit(vec![req("a"), req("e"), req("e")]);
        open.send(()).unwrap();
        open.send(()).unwrap();
        let mut got: Vec<PathBuf> = (0..2)
            .map(|_| answers.recv_timeout(WAIT).unwrap().request.path)
            .collect();
        got.sort();
        assert_eq!(got, ["a", "e"].map(PathBuf::from));
        assert!(answers.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(d.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_changed_file_is_a_new_request() {
        let mut changed = req("a");
        changed.size = 2;
        assert_ne!(req("a"), changed);
    }

    #[test]
    fn cloud_files_never_reach_the_decoder() {
        let (t, answers) = Thumbnailer::new(2, Arc::new(Panics), None, || {});
        let mut r = req("OneDrive/photo.jpg");
        r.cloud = true;
        t.submit(vec![r.clone()]);
        let done = answers.recv_timeout(WAIT).unwrap();
        assert_eq!(done.request, r);
        assert_eq!(done.result, Err(Error::Cloud));
    }

    /// Never reads files; has a 2x2 picture "in Windows' cache" for any.
    struct CachedOnly;

    impl Decoder for CachedOnly {
        fn decode(&self, path: &Path, _edge: u32) -> Result<Image, Error> {
            panic!("{} was read", path.display());
        }

        fn cached_only(&self, _path: &Path, _edge: u32) -> Result<Image, Error> {
            Ok(Image {
                width: 2,
                height: 2,
                rgba: vec![255; 16],
            })
        }
    }

    #[test]
    fn cloud_files_get_only_what_is_already_here_and_it_is_not_kept() {
        let dir = std::env::temp_dir().join(format!("crowbar-cloud-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Arc::new(Cache::open(&dir, 1 << 20).unwrap());
        let (t, answers) =
            Thumbnailer::new(2, Arc::new(CachedOnly), Some(Arc::clone(&cache)), || {});
        let r = Request {
            cloud: true,
            ..req("OneDrive/photo.jpg")
        };
        t.submit(vec![r]);
        let done = answers.recv_timeout(WAIT).unwrap();
        assert_eq!(done.result.map(|t| (t.width, t.height)), Ok((2, 2)));
        assert!(!done.from_cache);
        while !t.idle() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(cache.len(), 0);
        drop(t);
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "net/..." is on a network drive, "hdd/..." on a spinning disk,
    /// anything else on an SSD.
    fn drives(timeout: Duration) -> Drives {
        Drives {
            classify: Box::new(|root| match root.to_str() {
                Some("net") => Drive::Network,
                Some("hdd") => Drive::Spinning,
                _ => Drive::Local,
            }),
            network: Timed::new("test-network", MAX_REMOTE, timeout, Apartment::Multi),
        }
    }

    /// Submits `names` to `threads` workers whose decodes all wait at the
    /// gate; returns the paths that got a worker, sorted, then opens the
    /// gate and checks every name is answered once.
    fn started_while_gated(threads: usize, names: &[&str]) -> Vec<PathBuf> {
        let (d, open, starts) = gated();
        let (t, answers) = Thumbnailer::with_drives(
            threads,
            Arc::clone(&d) as Arc<dyn Decoder>,
            None,
            drives(WAIT),
            || {},
        );
        t.submit(names.iter().map(|n| req(n)).collect());
        let mut started = Vec::new();
        while let Ok(p) = starts.recv_timeout(Duration::from_millis(300)) {
            started.push(p);
        }
        started.sort();
        for _ in 0..names.len() {
            open.send(()).unwrap();
        }
        let mut got: Vec<PathBuf> = (0..names.len())
            .map(|_| answers.recv_timeout(WAIT).unwrap().request.path)
            .collect();
        got.sort();
        let mut want: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        want.sort();
        assert_eq!(got, want);
        assert_eq!(d.calls.load(Ordering::SeqCst), names.len());
        started
    }

    fn on(started: &[PathBuf], root: &str) -> usize {
        started.iter().filter(|p| p.starts_with(root)).count()
    }

    #[test]
    fn network_files_take_at_most_two_workers() {
        let started = started_while_gated(6, &["net/1", "net/2", "net/3", "net/4", "a", "b"]);
        assert_eq!(on(&started, "net"), MAX_REMOTE, "{started:?}");
        assert!(started.contains(&"a".into()) && started.contains(&"b".into()));
    }

    // The "hdd/..." files do not exist, so they are never read whole first
    // ([`warm`]): each keeps its reader's place while it decodes.

    #[test]
    fn a_spinning_disk_takes_one_worker_while_ssd_files_flow() {
        let names = [
            "hdd/1", "hdd/2", "hdd/3", "hdd/4", "hdd/5", "a", "b", "c", "d",
        ];
        // More workers than files: only the cap holds the disk's files back.
        let started = started_while_gated(names.len() + 2, &names);
        assert_eq!(on(&started, "hdd"), MAX_SPINNING, "{started:?}");
        for n in ["a", "b", "c", "d"] {
            assert!(started.contains(&n.into()), "{n} waited: {started:?}");
        }
    }

    #[test]
    fn spinning_and_network_caps_are_separate() {
        // More workers than both caps and the SSD file together.
        let names = ["hdd/1", "hdd/2", "hdd/3", "net/1", "net/2", "net/3", "a"];
        let started = started_while_gated(names.len() + 2, &names);
        assert_eq!(on(&started, "hdd"), MAX_SPINNING, "{started:?}");
        assert_eq!(on(&started, "net"), MAX_REMOTE, "{started:?}");
        assert!(started.contains(&"a".into()));
    }

    #[test]
    fn a_spinning_disk_reads_in_the_order_asked() {
        let (d, open, starts) = gated();
        let (t, answers) = Thumbnailer::with_drives(
            4,
            Arc::clone(&d) as Arc<dyn Decoder>,
            None,
            drives(WAIT),
            || {},
        );
        let names = ["hdd/1", "hdd/2", "hdd/3", "hdd/4", "hdd/5"];
        t.submit(names.iter().map(|n| req(n)).collect());
        // Let one through at a time: the next one starts in order.
        let mut order = Vec::new();
        for _ in 0..names.len() {
            order.push(starts.recv_timeout(WAIT).unwrap());
            open.send(()).unwrap();
        }
        for _ in 0..names.len() {
            answers.recv_timeout(WAIT).unwrap();
        }
        // With a cap above one, the first ones start together, in any order.
        order[..MAX_SPINNING].sort();
        assert_eq!(order, names.map(PathBuf::from));
    }

    /// A folder of its own, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("crowbar-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn small_files_on_a_spinning_disk_are_read_whole_then_decoded_together() {
        let dir = TempDir::new("spinning");
        let files: Vec<PathBuf> = (0..4).map(|i| dir.0.join(format!("{i}.jpg"))).collect();
        for f in &files {
            std::fs::write(f, [7u8; 3000]).unwrap();
        }
        let (d, open, starts) = gated();
        let everything_spins = Drives {
            classify: Box::new(|_| Drive::Spinning),
            ..drives(WAIT)
        };
        let (t, answers) = Thumbnailer::with_drives(
            6,
            Arc::clone(&d) as Arc<dyn Decoder>,
            None,
            everything_spins,
            || {},
        );
        t.submit(files.iter().map(|f| req(&f.to_string_lossy())).collect());
        // Read one at a time, but each gives its place back once read: all
        // four decode at once, every gate still shut.
        let mut started: Vec<PathBuf> = (0..files.len())
            .map(|_| starts.recv_timeout(WAIT).unwrap())
            .collect();
        started.sort();
        assert_eq!(started, files);
        for _ in 0..files.len() {
            open.send(()).unwrap();
        }
        for _ in 0..files.len() {
            assert!(answers.recv_timeout(WAIT).unwrap().result.is_ok());
        }
    }

    #[test]
    fn only_small_readable_files_are_read_whole() {
        let dir = TempDir::new("warm");
        let file = dir.0.join("a.jpg");
        std::fs::write(&file, vec![1u8; 3 << 20]).unwrap();
        assert!(warm(&file, MAX_WARM));
        assert!(warm(&file, 3 << 20));
        assert!(!warm(&file, (3 << 20) - 1));
        assert!(!warm(&dir.0.join("missing.jpg"), MAX_WARM));
        assert!(!warm(&dir.0, MAX_WARM));
    }

    /// Network files hang (for 2 s); local ones answer at once.
    struct HungShare;

    impl Decoder for HungShare {
        fn decode(&self, path: &Path, _edge: u32) -> Result<Image, Error> {
            if path.starts_with("net") {
                std::thread::sleep(Duration::from_secs(2));
            }
            Ok(Image {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            })
        }
    }

    #[test]
    fn a_hung_share_times_out_and_is_skipped_after() {
        let (t, answers) = Thumbnailer::with_drives(
            2,
            Arc::new(HungShare),
            None,
            drives(Duration::from_millis(100)),
            || {},
        );
        let start = std::time::Instant::now();
        t.submit(vec![req("net/1")]);
        let done = answers.recv_timeout(WAIT).unwrap();
        assert_eq!(done.result, Err(Error::TimedOut));
        assert!(start.elapsed() < Duration::from_secs(1));
        // That share is now skipped at once; local files still work.
        t.submit(vec![req("net/2"), req("a")]);
        let mut got: Vec<(PathBuf, Option<Error>)> = (0..2)
            .map(|_| {
                let d = answers.recv_timeout(WAIT).unwrap();
                (d.request.path, d.result.err())
            })
            .collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            got,
            [("a".into(), None), ("net/2".into(), Some(Error::Refused))]
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[cfg(windows)]
    #[test]
    fn roots_and_network_drives() {
        assert_eq!(root_of(Path::new(r"C:\a\b.jpg")), PathBuf::from(r"C:\"));
        assert_eq!(
            root_of(Path::new(r"\\server\share\a\b.jpg")),
            PathBuf::from(r"\\server\share\")
        );
        assert!(is_remote_root(&root_of(Path::new(r"\\server\share\a.jpg"))));
        assert!(is_remote_root(&root_of(Path::new(
            r"\\?\UNC\server\share\a.jpg"
        ))));
        assert!(!is_remote_root(&root_of(Path::new(r"C:\Windows\a.jpg"))));
        let share = root_of(Path::new(r"\\server\share\a.jpg"));
        assert_eq!(classify_root(&share), Drive::Network);
        // Only drive letters are asked about seeking; one with no volume
        // cannot be opened and counts as not spinning.
        assert!(!is_spinning_root(&share));
        assert!(!is_spinning_root(Path::new(r"\\?\Volume{0}\")));
        let unused = (b'D'..=b'Z')
            .map(|l| format!("{}:\\", l as char))
            .find(|r| !Path::new(r).exists());
        if let Some(root) = unused {
            assert!(!is_spinning_root(Path::new(&root)));
        }
    }

    /// Prints what every drive letter here is: `cargo test -p crowbar-thumbs
    /// drives_here -- --ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore = "depends on this computer's disks"]
    fn drives_here() {
        for l in b'A'..=b'Z' {
            let root = format!("{}:\\", l as char);
            if Path::new(&root).exists() {
                println!("{root} {:?}", classify_root(Path::new(&root)));
            }
        }
    }

    #[test]
    fn notify_runs_after_each_answer() {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        let (t, answers) = Thumbnailer::new(1, Arc::new(Panics), None, move || {
            seen.fetch_add(1, Ordering::SeqCst);
        });
        let cloud = |n: &str| Request {
            cloud: true,
            ..req(n)
        };
        t.submit(vec![cloud("a"), cloud("b")]);
        answers.recv_timeout(WAIT).unwrap();
        answers.recv_timeout(WAIT).unwrap();
        drop(t); // joins the worker, so its last notify has run
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cancel_and_drop_do_not_wait_for_the_queue() {
        let (d, open, starts) = gated();
        let (t, _answers) = Thumbnailer::new(1, Arc::clone(&d) as Arc<dyn Decoder>, None, || {});
        t.submit((0..1000).map(|i| req(&i.to_string())).collect());
        starts.recv_timeout(WAIT).unwrap();
        t.cancel();
        assert_eq!(t.waiting(), 0);
        open.send(()).unwrap();
        drop(t);
        assert_eq!(d.calls.load(Ordering::SeqCst), 1);
    }

    /// Answers an 8x8 grey picture, counting calls.
    #[derive(Default)]
    struct Solid {
        calls: AtomicUsize,
    }

    impl Decoder for Solid {
        fn decode(&self, _path: &Path, _edge: u32) -> Result<Image, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Image {
                width: 8,
                height: 8,
                rgba: [90, 90, 90, 255].repeat(64),
            })
        }
    }

    /// A cache in a folder of its own, removed on drop.
    struct TempCache {
        cache: Arc<Cache>,
        dir: PathBuf,
    }

    impl TempCache {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("crowbar-pool-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let cache = Arc::new(Cache::open(&dir, cache::DEFAULT_BYTES).unwrap());
            Self { cache, dir }
        }
    }

    impl Drop for TempCache {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn at(name: &str, edge: u32) -> Request {
        Request { edge, ..req(name) }
    }

    #[test]
    fn decoded_once_then_served_from_the_cache() {
        let tc = TempCache::new("once");
        let d = Arc::new(Solid::default());
        let (t, answers) = Thumbnailer::new(
            1,
            Arc::clone(&d) as Arc<dyn Decoder>,
            Some(Arc::clone(&tc.cache)),
            || {},
        );
        t.submit(vec![at("a", 256)]);
        let first = answers.recv_timeout(WAIT).unwrap();
        assert!(!first.from_cache);
        // Shown as RGBA at once.
        assert!(matches!(
            first.result.as_ref().unwrap().pixels,
            Pixels::Rgba(_)
        ));
        // The store happens after the answer; wait for it.
        let key = Key::of(&at("a", 256)).unwrap();
        let deadline = std::time::Instant::now() + WAIT;
        while !tc.cache.contains(&key) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        t.submit(vec![at("a", 256)]);
        let second = answers.recv_timeout(WAIT).unwrap();
        assert!(second.from_cache);
        let thumb = second.result.unwrap();
        assert_eq!((thumb.width, thumb.height), (8, 8));
        assert_eq!(matches!(thumb.pixels, Pixels::Bc7(_)), bc7::ENCODES);
        let rgba = thumb.to_rgba();
        assert_eq!(rgba.len(), 8 * 8 * 4);
        assert!(rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[0].abs_diff(90) <= 2));
        assert_eq!(d.calls.load(Ordering::SeqCst), 1);
    }

    /// Stored by a version without BC7: shown as it is, BC7 the next time.
    #[test]
    fn a_cached_rgba_thumbnail_is_stored_again_as_bc7() {
        let tc = TempCache::new("again");
        let key = Key::of(&at("a", 256)).unwrap();
        let old: Thumb = Solid::default().decode(Path::new("a"), 256).unwrap().into();
        tc.cache.put(&key, &old).unwrap();
        let (t, answers) =
            Thumbnailer::new(1, Arc::new(Panics), Some(Arc::clone(&tc.cache)), || {});
        t.submit(vec![at("a", 256)]);
        let first = answers.recv_timeout(WAIT).unwrap();
        assert_eq!(first.result.as_ref().unwrap(), &old);
        let deadline = std::time::Instant::now() + WAIT;
        while !t.idle() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        t.submit(vec![at("a", 256)]);
        let second = answers.recv_timeout(WAIT).unwrap().result.unwrap();
        assert_eq!(matches!(second.pixels, Pixels::Bc7(_)), bc7::ENCODES);
        assert_eq!((second.width, second.height), (old.width, old.height));
        assert_eq!(tc.cache.len(), 1);
    }

    /// More made at once than may wait to be encoded: those are stored as
    /// RGBA first, and all are BC7 in the end.
    #[test]
    fn a_large_folder_ends_as_bc7_too() {
        let tc = TempCache::new("many");
        let (t, answers) = Thumbnailer::new(
            1,
            Arc::new(Solid::default()),
            Some(Arc::clone(&tc.cache)),
            || {},
        );
        let many: Vec<Request> = (0..MAX_STORES + 40)
            .map(|i| at(&i.to_string(), 256))
            .collect();
        t.submit(many.clone());
        for _ in &many {
            answers.recv_timeout(WAIT).unwrap().result.unwrap();
        }
        let deadline = std::time::Instant::now() + WAIT;
        while !t.idle() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        for r in &many {
            let thumb = tc.cache.get(&Key::of(r).unwrap()).unwrap();
            assert_eq!(matches!(thumb.pixels, Pixels::Bc7(_)), bc7::ENCODES);
        }
    }

    #[test]
    fn sizes_the_cache_does_not_keep_are_always_decoded() {
        let tc = TempCache::new("uncached");
        let d = Arc::new(Solid::default());
        let (t, answers) = Thumbnailer::new(
            1,
            Arc::clone(&d) as Arc<dyn Decoder>,
            Some(Arc::clone(&tc.cache)),
            || {},
        );
        for _ in 0..2 {
            t.submit(vec![at("a", 600)]);
            assert!(!answers.recv_timeout(WAIT).unwrap().from_cache);
        }
        drop(t);
        assert_eq!(d.calls.load(Ordering::SeqCst), 2);
        assert!(tc.cache.is_empty());
    }

    #[test]
    fn cached_cloud_files_are_shown_and_others_are_not_read() {
        let tc = TempCache::new("cloud");
        let mut seen = at("seen.jpg", 96);
        seen.cloud = true;
        let thumb: Thumb = Image {
            width: 2,
            height: 2,
            rgba: vec![1; 16],
        }
        .into();
        tc.cache.put(&Key::of(&seen).unwrap(), &thumb).unwrap();
        let mut unseen = at("unseen.jpg", 96);
        unseen.cloud = true;
        let (t, answers) =
            Thumbnailer::new(1, Arc::new(Panics), Some(Arc::clone(&tc.cache)), || {});
        t.submit(vec![unseen.clone(), seen.clone()]);
        let mut got: Vec<Done> = (0..2)
            .map(|_| answers.recv_timeout(WAIT).unwrap())
            .collect();
        got.sort_by_key(|d| d.request.path.clone());
        assert_eq!(got[0].request, seen);
        assert_eq!(got[0].result.as_ref().unwrap(), &thumb);
        assert_eq!(got[1].request, unseen);
        assert_eq!(got[1].result, Err(Error::Cloud));
    }

    #[test]
    fn cache_hits_jump_the_queue() {
        let tc = TempCache::new("order");
        let thumb: Thumb = Image {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        }
        .into();
        for n in ["c", "d"] {
            tc.cache
                .put(&Key::of(&at(n, 256)).unwrap(), &thumb)
                .unwrap();
        }
        let (d, open, starts) = gated();
        let (t, answers) = Thumbnailer::new(
            1,
            Arc::clone(&d) as Arc<dyn Decoder>,
            Some(Arc::clone(&tc.cache)),
            || {},
        );
        // Hold the only worker inside a decode while the next submit lands.
        t.submit(vec![at("busy", 256)]);
        starts.recv_timeout(WAIT).unwrap();
        t.submit(vec![at("a", 256), at("b", 256), at("c", 256), at("d", 256)]);
        for _ in 0..3 {
            open.send(()).unwrap();
        }
        let order: Vec<String> = (0..5)
            .map(|_| {
                let done = answers.recv_timeout(WAIT).unwrap();
                done.request.path.to_string_lossy().into_owned()
            })
            .collect();
        assert_eq!(order, ["busy", "c", "d", "a", "b"]);
    }

    #[test]
    fn storing_waits_until_nothing_needs_decoding() {
        let tc = TempCache::new("later");
        let (d, open, starts) = gated();
        let (t, answers) = Thumbnailer::new(
            1,
            Arc::clone(&d) as Arc<dyn Decoder>,
            Some(Arc::clone(&tc.cache)),
            || {},
        );
        t.submit(vec![at("a", 256), at("b", 256), at("c", 256)]);
        open.send(()).unwrap();
        open.send(()).unwrap();
        answers.recv_timeout(WAIT).unwrap();
        answers.recv_timeout(WAIT).unwrap();
        // The only worker is inside "c": "a" and "b" are answered, not stored.
        assert_eq!(starts.recv_timeout(WAIT).unwrap(), PathBuf::from("a"));
        assert_eq!(starts.recv_timeout(WAIT).unwrap(), PathBuf::from("b"));
        assert_eq!(starts.recv_timeout(WAIT).unwrap(), PathBuf::from("c"));
        assert!(tc.cache.is_empty());
        assert!(!t.idle());
        open.send(()).unwrap();
        answers.recv_timeout(WAIT).unwrap();
        let deadline = std::time::Instant::now() + WAIT;
        while !t.idle() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(t.idle());
        assert_eq!(tc.cache.len(), 3);
    }

    #[test]
    fn requests_come_from_entries() {
        let entry = Entry {
            name: "x.jpg".into(),
            is_dir: false,
            size: 10,
            modified: Some(SystemTime::UNIX_EPOCH),
            hidden: false,
            link: false,
            cloud: true,
            shown: None,
        };
        let r = Request::new(Path::new("pics"), &entry, 256);
        assert_eq!(r.path, Path::new("pics").join("x.jpg"));
        assert_eq!((r.edge, r.size, r.cloud), (256, 10, true));
        assert_eq!(r.modified, Some(SystemTime::UNIX_EPOCH));
    }
}
