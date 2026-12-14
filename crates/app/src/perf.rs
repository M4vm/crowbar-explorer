//! Frame-time measurement: a ring buffer for the F12 overlay and the
//! `--scroll-bench` run that scrolls a whole folder and prints percentiles.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Percentiles of a set of frame times, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Summary {
    pub n: usize,
    pub p50: f32,
    pub p95: f32,
    pub p99: f32,
    pub max: f32,
}

impl Summary {
    /// Nearest-rank percentiles. `None` for no samples.
    pub fn of(samples: impl IntoIterator<Item = f32>) -> Option<Self> {
        let mut v: Vec<f32> = samples.into_iter().collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(f32::total_cmp);
        let rank = |p: f32| v[((p / 100.0 * v.len() as f32).ceil() as usize).clamp(1, v.len()) - 1];
        Some(Self {
            n: v.len(),
            p50: rank(50.0),
            p95: rank(95.0),
            p99: rank(99.0),
            max: v[v.len() - 1],
        })
    }
}

/// The last `cap` samples, in milliseconds.
#[derive(Debug, Clone)]
pub struct Ring {
    samples: VecDeque<f32>,
    cap: usize,
}

impl Ring {
    pub fn new(cap: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(cap),
            cap,
        }
    }

    pub fn push(&mut self, ms: f32) {
        if self.samples.len() == self.cap {
            self.samples.pop_front();
        }
        self.samples.push_back(ms);
    }

    pub fn summary(&self) -> Option<Summary> {
        Summary::of(self.samples.iter().copied())
    }
}

/// Frame times for the overlay: the whole frame as eframe reports it
/// (our UI code, tessellation and rendering; not the vsync wait), and the
/// part spent in our own `logic` + `ui`.
pub struct FrameTimes {
    pub frame: Ring,
    pub app: Ring,
    app_start: Option<Instant>,
    /// This frame waits on the user (a modal menu): leave it out.
    skip_this: bool,
    /// The frame eframe reports at the next `begin` was skipped.
    skip_previous: bool,
}

impl FrameTimes {
    /// Frames the overlay summarizes.
    pub const WINDOW: usize = 300;

    pub fn new() -> Self {
        Self {
            frame: Ring::new(Self::WINDOW),
            app: Ring::new(Self::WINDOW),
            app_start: None,
            skip_this: false,
            skip_previous: false,
        }
    }

    /// Call first thing in `logic`, with eframe's figure for the previous frame.
    pub fn begin(&mut self, previous_frame_secs: Option<f32>) {
        let skipped = std::mem::take(&mut self.skip_previous);
        if let (Some(secs), false) = (previous_frame_secs, skipped) {
            self.frame.push(secs * 1e3);
        }
        self.app_start = Some(Instant::now());
    }

    /// Call last thing in `ui`. Returns this frame's app time.
    pub fn end(&mut self) -> Option<Duration> {
        let took = self.app_start.take()?.elapsed();
        if std::mem::take(&mut self.skip_this) {
            self.skip_previous = true;
        } else {
            self.app.push(took.as_secs_f32() * 1e3);
        }
        Some(took)
    }

    /// Leaves the current frame out of both rings: it included a modal wait.
    pub fn skip_frame(&mut self) {
        self.skip_this = true;
    }
}

/// The scroll benchmark: once the folder is listed and sorted, scroll one
/// page per frame from top to bottom (every visible row is new each frame,
/// the worst case for text layout), then print the frame times and quit.
pub struct ScrollBench {
    state: BenchState,
    frame: Vec<f32>,
    app: Vec<f32>,
    started: Option<Instant>,
    /// When the app started, and how long until it was ready to scroll
    /// (listed, sorted, and in the grid the first screen of thumbnails).
    opened: Instant,
    ready_after: Option<std::time::Duration>,
    /// Private bytes once the window and the GPU device were made: the part
    /// of the process that is not the folder (docs/BENCHMARKS.md, "Process memory").
    window_private: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BenchState {
    /// Waiting for the folder to finish listing and sorting.
    Waiting,
    /// Frames left before measuring starts (warm-up), then the next row.
    WarmUp(u32),
    Running {
        row: usize,
    },
    Finished,
}

/// What the app should do this frame for the benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchStep {
    /// Nothing yet: keep drawing.
    Wait,
    /// Scroll so that this display row is visible (at the bottom).
    ScrollTo(usize),
    /// All rows passed: print the report and close.
    Done,
}

impl ScrollBench {
    const WARM_UP_FRAMES: u32 = 30;

    pub fn new() -> Self {
        Self {
            state: BenchState::Waiting,
            frame: Vec::new(),
            app: Vec::new(),
            started: None,
            opened: Instant::now(),
            ready_after: None,
            window_private: peak_memory().map(|(_, private)| private),
        }
    }

    /// Advances one frame. `ready` once listing and sorting are done;
    /// `rows` and `page` from the table. `frame_ms` / `app_ms` are the last
    /// frame's times, recorded only while running.
    pub fn step(
        &mut self,
        ready: bool,
        rows: usize,
        page: usize,
        frame_ms: Option<f32>,
        app_ms: Option<f32>,
    ) -> BenchStep {
        match self.state {
            BenchState::Waiting if ready && rows > 0 => {
                self.ready_after = Some(self.opened.elapsed());
                self.state = BenchState::WarmUp(Self::WARM_UP_FRAMES);
                BenchStep::ScrollTo(0)
            }
            BenchState::Waiting => BenchStep::Wait,
            BenchState::WarmUp(0) => {
                self.state = BenchState::Running { row: 0 };
                self.started = Some(Instant::now());
                BenchStep::ScrollTo(0)
            }
            BenchState::WarmUp(n) => {
                self.state = BenchState::WarmUp(n - 1);
                BenchStep::ScrollTo(0)
            }
            BenchState::Running { row } => {
                // The previous frame drew the previous step: record it.
                self.frame.extend(frame_ms);
                self.app.extend(app_ms);
                if row + 1 >= rows {
                    self.state = BenchState::Finished;
                    return BenchStep::Done;
                }
                let next = (row + page.max(1)).min(rows - 1);
                self.state = BenchState::Running { row: next };
                BenchStep::ScrollTo(next)
            }
            BenchState::Finished => BenchStep::Done,
        }
    }

    /// The printed result.
    pub fn report(&self, rows: usize, page: usize) -> String {
        let line = |name: &str, s: Option<Summary>| {
            match s {
            Some(s) => format!(
                "{name:<26} p50 {:6.2} ms  p95 {:6.2} ms  p99 {:6.2} ms  max {:6.2} ms  ({} frames)",
                s.p50, s.p95, s.p99, s.max, s.n
            ),
            None => format!("{name:<26} no samples"),
        }
        };
        let took = self.started.map_or(0.0, |t| t.elapsed().as_secs_f32());
        // Which frame was slowest helps tell a one-off from a pattern.
        let slowest = |v: &[f32]| {
            v.iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map_or(String::new(), |(i, _)| {
                    format!(", slowest is frame {}", i + 1)
                })
        };
        let ready = self.ready_after.map_or(0.0, |d| d.as_secs_f64() * 1e3);
        format!(
            "scroll-bench: {rows} rows, {page} rows per frame, {took:.1} s; ready {ready:.0} ms after start\n{}{}\n{}{}",
            line(
                "frame (eframe cpu_usage)",
                Summary::of(self.frame.iter().copied())
            ),
            slowest(&self.frame),
            line("app (logic + ui)", Summary::of(self.app.iter().copied())),
            slowest(&self.app),
        )
    }
}

impl ScrollBench {
    /// The process's memory for the report: private bytes now and once the
    /// window was made, the working-set peak, and the part that is Rust's heap.
    pub fn memory(&self) -> String {
        let (heap, heap_peak) = heap();
        let process = match (peak_memory(), self.window_private) {
            (Some((peak, private)), Some(window)) => format!(
                "working set peak {} MB, private {} MB ({} MB with the window)",
                peak >> 20,
                private >> 20,
                window >> 20
            ),
            (Some((peak, private)), None) => format!(
                "working set peak {} MB, private {} MB",
                peak >> 20,
                private >> 20
            ),
            (None, _) => "process not measured".into(),
        };
        format!(
            "{process}; Rust heap {} MB, peak {} MB",
            heap >> 20,
            heap_peak >> 20
        )
    }
}

/// The process's peak working set and its private memory now, in bytes.
/// The working set includes the GPU driver's shared pages.
#[cfg(windows)]
pub fn peak_memory() -> Option<(usize, usize)> {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the pseudo-handle of this process needs no closing; the
    // counters struct is the size given.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    ok.as_bool()
        .then_some((counters.PeakWorkingSetSize, counters.PagefileUsage))
}

/// Not measured off Windows.
#[cfg(not(windows))]
pub fn peak_memory() -> Option<(usize, usize)> {
    None
}

/// The global allocator: the system's, counting the bytes Rust code holds,
/// so the memory line can tell our heap from the GPU driver's and the
/// system's. Two relaxed atomic adds per allocation: no change in the scroll
/// benchmark (docs/BENCHMARKS.md, "Process memory").
pub struct CountingAlloc;

static HEAP_NOW: AtomicUsize = AtomicUsize::new(0);
static HEAP_PEAK: AtomicUsize = AtomicUsize::new(0);

fn counted(added: usize) {
    let now = HEAP_NOW.fetch_add(added, Ordering::Relaxed) + added;
    if now > HEAP_PEAK.load(Ordering::Relaxed) {
        HEAP_PEAK.fetch_max(now, Ordering::Relaxed);
    }
}

// SAFETY: every call is passed on unchanged to `System`, which upholds the
// `GlobalAlloc` contract; the counters only add and subtract sizes.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's guarantees for `layout` are System's.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            counted(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as for `alloc`.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            counted(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from this allocator (that is, System) with `layout`.
        unsafe { System.dealloc(ptr, layout) };
        HEAP_NOW.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: as for `dealloc`, and `new_size` is the caller's.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            HEAP_NOW.fetch_sub(layout.size(), Ordering::Relaxed);
            counted(new_size);
        }
        p
    }
}

/// Bytes Rust code holds on the heap now, and the most it has held.
pub fn heap() -> (usize, usize) {
    (
        HEAP_NOW.load(Ordering::Relaxed),
        HEAP_PEAK.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_percentiles() {
        assert_eq!(Summary::of([]), None);
        let s = Summary::of((1..=100).map(|i| i as f32)).unwrap();
        assert_eq!(
            (s.n, s.p50, s.p95, s.p99, s.max),
            (100, 50.0, 95.0, 99.0, 100.0)
        );
        let one = Summary::of([7.0]).unwrap();
        assert_eq!((one.p50, one.p99, one.max), (7.0, 7.0, 7.0));
        // Order of input does not matter.
        let s = Summary::of([5.0, 1.0, 3.0, 2.0, 4.0]).unwrap();
        assert_eq!((s.p50, s.max), (3.0, 5.0));
    }

    #[test]
    fn a_skipped_frame_is_left_out_of_both_rings() {
        let mut t = FrameTimes::new();
        t.begin(None);
        t.skip_frame();
        t.end();
        // eframe reports the skipped frame's time at the next begin.
        t.begin(Some(5.0));
        t.end();
        t.begin(Some(0.002));
        assert_eq!(t.app.summary().unwrap().n, 1, "only the second frame");
        assert_eq!(t.frame.summary().unwrap().n, 1);
        assert_eq!(t.frame.summary().unwrap().max, 2.0);
    }

    #[test]
    fn ring_keeps_the_last_samples() {
        let mut r = Ring::new(3);
        for ms in [100.0, 1.0, 2.0, 3.0] {
            r.push(ms);
        }
        assert_eq!(r.summary().unwrap().max, 3.0, "the oldest sample fell out");
        assert_eq!(r.summary().unwrap().n, 3);
    }

    #[test]
    fn bench_waits_warms_up_scrolls_by_pages_and_finishes() {
        let mut b = ScrollBench::new();
        assert_eq!(b.step(false, 100, 10, None, None), BenchStep::Wait);
        assert_eq!(
            b.step(true, 0, 10, None, None),
            BenchStep::Wait,
            "empty folder"
        );
        assert_eq!(b.step(true, 100, 10, None, None), BenchStep::ScrollTo(0));
        for _ in 0..=ScrollBench::WARM_UP_FRAMES {
            assert_eq!(
                b.step(true, 100, 10, Some(9.0), None),
                BenchStep::ScrollTo(0)
            );
        }
        assert!(b.frame.is_empty(), "warm-up frames are not recorded");
        let mut rows = Vec::new();
        loop {
            match b.step(true, 100, 30, Some(1.0), Some(0.5)) {
                BenchStep::ScrollTo(r) => rows.push(r),
                BenchStep::Done => break,
                BenchStep::Wait => panic!("no waiting once running"),
            }
        }
        assert_eq!(rows, [30, 60, 90, 99]);
        assert_eq!(b.frame.len(), 5, "one sample per scrolled frame");
        assert!(b.report(100, 30).contains("p99   1.00 ms"));
    }
}
