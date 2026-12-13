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
//! Phase 5b decodes images through WIC ([`default_decoder`]). The disk cache
//! and BC7 come in 5c; video and the shell's own providers in 5d.

mod orient;
#[cfg(windows)]
mod wic;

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

/// The answer to one request.
#[derive(Debug)]
pub struct Done {
    pub request: Request,
    /// The generation that was current when the work started.
    pub generation: u64,
    pub result: Result<Image, Error>,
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

/// Worker threads for decoding: all cores but one, so the UI thread keeps one.
pub fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .saturating_sub(1)
        .max(1)
}

struct State {
    generation: u64,
    queue: VecDeque<Request>,
    /// Being decoded now. A new request equal to one of these is not queued
    /// again: its answer is already on the way.
    in_flight: HashSet<Request>,
    stop: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    decoder: Arc<dyn Decoder>,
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
    /// Starts `threads` workers. Answers arrive on the returned channel;
    /// `notify` runs after each one is sent.
    pub fn new(
        threads: usize,
        decoder: Arc<dyn Decoder>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> (Self, Receiver<Done>) {
        let (done, answers) = crossbeam_channel::unbounded();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                generation: 0,
                queue: VecDeque::new(),
                in_flight: HashSet::new(),
                stop: false,
            }),
            wake: Condvar::new(),
            decoder,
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
    /// Requests already being decoded finish and are answered; equal ones in
    /// `requests` are not queued again.
    pub fn submit(&self, requests: Vec<Request>) -> u64 {
        let mut state = self.shared.lock();
        state.generation += 1;
        state.queue.clear();
        let mut seen = HashSet::new();
        for r in requests {
            if !state.in_flight.contains(&r) && seen.insert(r.clone()) {
                state.queue.push_back(r);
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
        self.shared.lock().queue.len()
    }
}

impl Drop for Thumbnailer {
    fn drop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stop = true;
            state.queue.clear();
        }
        self.shared.wake.notify_all();
        // Each worker finishes at most the one picture it is on.
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

fn work(shared: &Shared) {
    loop {
        let (request, generation) = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    return;
                }
                if let Some(r) = state.queue.pop_front() {
                    state.in_flight.insert(r.clone());
                    break (r, state.generation);
                }
                state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        let result = if request.cloud {
            Err(Error::Cloud)
        } else {
            shared.decoder.decode(&request.path, request.edge)
        };
        shared.lock().in_flight.remove(&request);
        let sent = shared.done.send(Done {
            request,
            generation,
            result,
        });
        if sent.is_err() {
            return; // nobody is listening any more
        }
        (shared.notify)();
    }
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
        let (t, answers) = Thumbnailer::new(1, d, || {});
        t.submit(vec![req("a"), req("b"), req("c")]);
        let got: Vec<PathBuf> = (0..3)
            .map(|_| answers.recv_timeout(WAIT).unwrap().request.path)
            .collect();
        assert_eq!(got, ["a", "b", "c"].map(PathBuf::from));
    }

    #[test]
    fn a_new_generation_drops_what_is_still_waiting() {
        let (d, open, starts) = gated();
        let (t, answers) = Thumbnailer::new(1, Arc::clone(&d) as Arc<dyn Decoder>, || {});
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
        let (t, answers) = Thumbnailer::new(2, Arc::clone(&d) as Arc<dyn Decoder>, || {});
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
        let (t, answers) = Thumbnailer::new(2, Arc::new(Panics), || {});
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
        let (t, answers) = Thumbnailer::new(1, Arc::new(Panics), move || {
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
        let (t, _answers) = Thumbnailer::new(1, Arc::clone(&d) as Arc<dyn Decoder>, || {});
        t.submit((0..1000).map(|i| req(&i.to_string())).collect());
        starts.recv_timeout(WAIT).unwrap();
        t.cancel();
        assert_eq!(t.waiting(), 0);
        open.send(()).unwrap();
        drop(t);
        assert_eq!(d.calls.load(Ordering::SeqCst), 1);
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
