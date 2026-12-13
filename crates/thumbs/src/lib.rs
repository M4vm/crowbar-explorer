//! Thumbnails: requests in, decoded pictures out, on worker threads.
//!
//! The app asks for what is on screen with [`Thumbnailer::submit`]. Each call
//! replaces everything still waiting, so pictures for tiles scrolled away are
//! never decoded. Answers come back as [`Done`] on a channel, and `notify` is
//! called after each one so the UI can repaint.
//!
//! Rules every source follows:
//! - A cloud-only file ([`Entry::cloud`]) never reaches a decoder: reading it
//!   would download it.
//! - Decoders run on these workers only, never on the UI thread.
//!
//! With a [`Cache`], a request goes: cache (answered as BC7, never reading
//! the file) → decoder → answered at once as RGBA → BC7 encoded and stored
//! for next time. Cache hits jump the queue: pictures seen before appear
//! first. Video and the shell's own providers come in 5d.

pub mod bc7;
pub mod cache;
mod orient;
#[cfg(windows)]
mod wic;

pub use cache::{Cache, Key};
pub use orient::orient;

use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::Entry;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::SystemTime;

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

/// Turns a file into a thumbnail. Called on worker threads only, never for a
/// cloud-only file.
pub trait Decoder: Send + Sync + 'static {
    fn decode(&self, path: &Path, edge: u32) -> Result<Image, Error>;
}

/// Pictures larger than this many pixels are refused (a damaged or hostile
/// header can claim 100,000 x 100,000).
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

/// The decoder for this platform: WIC on Windows; elsewhere one that supports
/// nothing (tests use their own).
pub fn default_decoder() -> Arc<dyn Decoder> {
    #[cfg(windows)]
    {
        Arc::new(wic::Wic)
    }
    #[cfg(not(windows))]
    {
        Arc::new(Nothing)
    }
}

#[cfg(not(windows))]
struct Nothing;

#[cfg(not(windows))]
impl Decoder for Nothing {
    fn decode(&self, _path: &Path, _edge: u32) -> Result<Image, Error> {
        Err(Error::Unsupported)
    }
}

/// At most this many decoded pictures wait for their cache write (256 KB
/// each at 256 px); past it, a worker stores its own picture straight away.
pub const MAX_STORES: usize = 256;

/// Worker threads for decoding: all cores but one, so the UI thread keeps one.
pub fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .saturating_sub(1)
        .max(1)
}

struct State {
    generation: u64,
    /// Requests the cache has: served before any decoding.
    hits: VecDeque<Request>,
    queue: VecDeque<Request>,
    /// Being decoded now. A new request equal to one of these is not queued
    /// again: its answer is already on the way.
    in_flight: HashSet<Request>,
    /// Decoded pictures waiting for their BC7 encode and cache write. Taken
    /// only when nothing waits to be decoded, so storing never slows down
    /// what is on screen. Kept across generations: it is finished work.
    stores: VecDeque<(Key, Image)>,
    /// Cache writes in progress.
    storing: usize,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    decoder: Arc<dyn Decoder>,
    cache: Option<Arc<Cache>>,
    done: Sender<Done>,
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A worker that panicked mid-update leaves nothing half-written that
        // matters here; keep going with the data as it is.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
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
        let (done, answers) = crossbeam_channel::unbounded();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                generation: 0,
                hits: VecDeque::new(),
                queue: VecDeque::new(),
                in_flight: HashSet::new(),
                stores: VecDeque::new(),
                storing: 0,
                stop: false,
            }),
            wake: Condvar::new(),
            decoder,
            cache,
            done,
            notify: Box::new(notify),
        });
        let workers = (0..threads.max(1))
            .filter_map(|i| {
                let shared = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name(format!("thumbs-{i}"))
                    .spawn(move || work(&shared))
                    .ok()
            })
            .collect();
        (Self { shared, workers }, answers)
    }

    /// Replaces every request still waiting with `requests`, in the order
    /// given (put the visible ones first). Returns the new generation.
    ///
    /// Requests already being worked on finish and are answered; equal ones
    /// in `requests` are not queued again. Cached ones go first; checking
    /// the cache here only looks in memory.
    pub fn submit(&self, requests: Vec<Request>) -> u64 {
        let cached: Vec<bool> = requests
            .iter()
            .map(|r| {
                self.shared
                    .cache
                    .as_ref()
                    .zip(Key::of(r))
                    .is_some_and(|(c, k)| c.contains(&k))
            })
            .collect();
        let mut state = self.shared.lock();
        state.generation += 1;
        state.hits.clear();
        state.queue.clear();
        let mut seen = HashSet::new();
        for (r, hit) in requests.into_iter().zip(cached) {
            if !state.in_flight.contains(&r) && seen.insert(r.clone()) {
                if hit {
                    state.hits.push_back(r);
                } else {
                    state.queue.push_back(r);
                }
            }
        }
        let generation = state.generation;
        drop(state);
        self.shared.wake.notify_all();
        generation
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
        let state = self.shared.lock();
        state.hits.len() + state.queue.len()
    }

    /// Whether every request is answered and every cache write done.
    pub fn idle(&self) -> bool {
        let state = self.shared.lock();
        state.hits.is_empty()
            && state.queue.is_empty()
            && state.stores.is_empty()
            && state.in_flight.is_empty()
            && state.storing == 0
    }
}

impl Drop for Thumbnailer {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stop = true;
            state.hits.clear();
            state.queue.clear();
            // Unstored pictures are only lost cache entries.
            state.stores.clear();
        }
        self.shared.wake.notify_all();
        // Each worker finishes at most the one picture it is on.
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

enum Job {
    Answer(Request, u64),
    Store(Key, Image),
}

fn work(shared: &Shared) {
    loop {
        let job = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    return;
                }
                if let Some(r) = state.hits.pop_front().or_else(|| state.queue.pop_front()) {
                    state.in_flight.insert(r.clone());
                    break Job::Answer(r, state.generation);
                }
                if let Some((key, image)) = state.stores.pop_front() {
                    state.storing += 1;
                    break Job::Store(key, image);
                }
                state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        match job {
            Job::Answer(request, generation) => {
                if !serve(shared, &request, generation) {
                    return; // nobody is listening any more
                }
            }
            Job::Store(key, image) => {
                store(shared, &key, &image);
                shared.lock().storing -= 1;
            }
        }
    }
}

/// Encodes `image` to BC7 (where there is an encoder) and writes it to the cache.
fn store(shared: &Shared, key: &Key, image: &Image) {
    let Some(cache) = &shared.cache else {
        return;
    };
    let stored = match bc7::encode(image) {
        Some(blocks) => Thumb {
            width: image.width,
            height: image.height,
            pixels: Pixels::Bc7(blocks),
        },
        None => image.clone().into(),
    };
    // A full or read-only disk only means no cache: nothing to report.
    let _ = cache.put(key, &stored);
}

/// Answers one request (exactly once), and queues a decoded picture the
/// cache keeps for storing. Returns false when the answer channel is closed.
fn serve(shared: &Shared, request: &Request, generation: u64) -> bool {
    let send = |result: Result<Thumb, Error>, from_cache: bool| {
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
    };
    let cached = shared.cache.as_ref().zip(Key::of(request));
    // Cached thumbnails never read the file, so they are fine for cloud files.
    if let Some((cache, key)) = &cached {
        if let Some(thumb) = cache.get(key) {
            return send(Ok(thumb), true);
        }
    }
    if request.cloud {
        return send(Err(Error::Cloud), false);
    }
    let image = match shared.decoder.decode(&request.path, request.edge) {
        Ok(image) => image,
        Err(e) => return send(Err(e), false),
    };
    let Some((_, key)) = cached else {
        return send(Ok(image.into()), false);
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
    let alive = send(Ok(answer), false);
    if !queued {
        store(shared, &key, &image);
        shared.lock().storing -= 1;
    }
    alive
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
            modified: None,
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

    struct Panics;

    impl Decoder for Panics {
        fn decode(&self, path: &Path, _edge: u32) -> Result<Image, Error> {
            panic!("a decoder was called for {}", path.display());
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
        if cfg!(windows) {
            assert!(matches!(thumb.pixels, Pixels::Bc7(_)));
        }
        let rgba = thumb.to_rgba();
        assert_eq!(rgba.len(), 8 * 8 * 4);
        assert!(rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[0].abs_diff(90) <= 2));
        assert_eq!(d.calls.load(Ordering::SeqCst), 1);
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
        };
        let r = Request::new(Path::new("pics"), &entry, 256);
        assert_eq!(r.path, Path::new("pics").join("x.jpg"));
        assert_eq!((r.edge, r.size, r.cloud), (256, 10, true));
        assert_eq!(r.modified, Some(SystemTime::UNIX_EPOCH));
    }
}
