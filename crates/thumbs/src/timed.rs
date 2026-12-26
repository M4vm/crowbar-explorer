//! A few threads that run jobs with a timeout, for code that can hang:
//! third-party thumbnail providers, and reads from network shares.
//!
//! The caller waits at most `timeout` once its job has started (time spent
//! waiting in the queue does not count). A job that times out marks its
//! `kind` (a file type, or a share) slow: later jobs of that kind are refused
//! at once, until its thread is free again and a pause is over. Then one job
//! tries the kind again; each time that takes too long, the next pause is
//! longer. The thread stuck in a job is replaced; with [`MAX_STUCK`] stuck
//! threads the pool refuses everything.
//!
//! Threads start when a job needs one, and use no processor time while they
//! wait for the next.

use crate::Error;
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Threads stuck in a job before the pool gives up.
pub const MAX_STUCK: usize = 4;

/// A kind that timed out is refused this long, and twice as long each time it
/// does again...
const FIRST_PAUSE: Duration = Duration::from_secs(30);
/// ...up to this.
const LONGEST_PAUSE: Duration = Duration::from_secs(600);

/// How a pool thread sets up COM (Windows; elsewhere nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apartment {
    /// Single-threaded, with a message pump: what most shell providers need.
    Single,
    /// Multithreaded, like the decode workers.
    Multi,
}

type Job = Box<dyn FnOnce() + Send>;

pub struct Timed {
    name: &'static str,
    apartment: Apartment,
    /// Only `None` while the pool is dropped.
    jobs: Option<Sender<Job>>,
    shared: Arc<Shared>,
    timeout: Duration,
    first_pause: Duration,
}

/// What the pool and its threads share.
struct Shared {
    queue: Receiver<Job>,
    /// Rung once for each job, after it is queued ([`Apartment::Single`]).
    bell: imp::Bell,
    count: Mutex<Count>,
}

struct Count {
    /// Threads started.
    threads: usize,
    /// Jobs queued or running, the stuck ones too.
    jobs: usize,
    /// The pool's size.
    size: usize,
    /// Threads in a job that timed out.
    stuck: usize,
    /// The kinds that timed out.
    slow: HashMap<String, Slow>,
}

impl Count {
    /// Threads there may be: the pool's size, and one for each replaced.
    fn max(&self) -> usize {
        self.size + self.stuck.min(MAX_STUCK - 1)
    }

    fn refuses(&self, kind: &str) -> bool {
        self.stuck >= MAX_STUCK
            || self
                .slow
                .get(kind)
                .is_some_and(|s| s.busy > 0 || Instant::now() < s.until)
    }
}

/// A kind that timed out.
struct Slow {
    /// Its jobs that are not over: stuck, or the one that tries it again.
    busy: usize,
    /// Refused until then.
    until: Instant,
    /// How long that pause was.
    pause: Duration,
}

impl Shared {
    fn count(&self) -> MutexGuard<'_, Count> {
        self.count.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A job that is queued or running; over when dropped, also by a panic.
struct Busy {
    shared: Arc<Shared>,
    kind: String,
    /// Whether it is one of [`Slow::busy`], and whether its thread is
    /// counted as stuck. Read and written with [`Shared::count`] held.
    state: Arc<JobState>,
}

#[derive(Default)]
struct JobState {
    slow: AtomicBool,
    stuck: AtomicBool,
    over: AtomicBool,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut count = self.shared.count();
        count.jobs -= 1;
        self.state.over.store(true, Ordering::Relaxed);
        if self.state.stuck.load(Ordering::Relaxed) {
            count.stuck -= 1;
        }
        if self.state.slow.load(Ordering::Relaxed) {
            if let Some(slow) = count.slow.get_mut(&self.kind) {
                // Zero already if the kind answered meanwhile and then timed
                // out anew: this job was not counted there.
                slow.busy = slow.busy.saturating_sub(1);
            }
        }
    }
}

impl Timed {
    pub fn new(
        name: &'static str,
        threads: usize,
        timeout: Duration,
        apartment: Apartment,
    ) -> Arc<Self> {
        let (jobs, queue) = crossbeam_channel::unbounded();
        Arc::new(Self {
            name,
            apartment,
            jobs: Some(jobs),
            shared: Arc::new(Shared {
                queue,
                bell: imp::Bell::new(),
                count: Mutex::new(Count {
                    threads: 0,
                    jobs: 0,
                    size: threads.max(1),
                    stuck: 0,
                    slow: HashMap::new(),
                }),
            }),
            timeout,
            first_pause: FIRST_PAUSE,
        })
    }

    /// Starts threads until each job has one, or there are as many as there
    /// may be. Called after everything that changes that: a new job, and a
    /// thread to replace. False if there is no thread at all.
    fn start_threads(&self, count: &mut Count) -> bool {
        while count.threads < count.jobs.min(count.max()) {
            let shared = Arc::clone(&self.shared);
            let apartment = self.apartment;
            let started = std::thread::Builder::new()
                .name(self.name.into())
                .spawn(move || serve(&shared, apartment));
            if started.is_err() {
                break; // the next job tries again
            }
            count.threads += 1;
        }
        count.threads > 0
    }

    /// Whether jobs of `kind` are refused now: it timed out, or too many
    /// threads are stuck.
    pub fn skipped(&self, kind: &str) -> bool {
        self.shared.count().refuses(kind)
    }

    /// Ends the pauses: a kind whose threads are free again is tried at the
    /// next job.
    pub fn retry(&self) {
        let now = Instant::now();
        for slow in self.shared.count().slow.values_mut() {
            slow.until = now;
        }
    }

    /// Runs `f` on a pool thread and returns its answer, or
    /// `Err(TimedOut)` when it has not finished `timeout` after starting.
    /// Refused kinds get `Err(Refused)` without running.
    pub fn run<R: Send + 'static>(
        &self,
        kind: &str,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, Error> {
        let (started_tx, started) = crossbeam_channel::bounded(1);
        let (done_tx, done) = crossbeam_channel::bounded(1);
        let state = Arc::new(JobState::default());
        let busy = {
            let mut count = self.shared.count();
            if count.refuses(kind) {
                return Err(Error::Refused);
            }
            if let Some(slow) = count.slow.get_mut(kind) {
                // This job tries it again: the others are refused meanwhile.
                slow.busy += 1;
                state.slow.store(true, Ordering::Relaxed);
            }
            count.jobs += 1;
            let any = self.start_threads(&mut count);
            drop(count);
            let busy = Busy {
                shared: Arc::clone(&self.shared),
                kind: kind.to_owned(),
                state: Arc::clone(&state),
            };
            if !any {
                return Err(Error::TimedOut); // nobody would ever start it
            }
            busy
        };
        let job: Job = Box::new(move || {
            let _ = started_tx.send(());
            let result = f();
            // Before the answer: the next job finds this thread free.
            drop(busy);
            let _ = done_tx.send(result);
        });
        let jobs = self.jobs.as_ref().ok_or(Error::Refused)?;
        jobs.send(job).map_err(|_| Error::Refused)?;
        if self.apartment == Apartment::Single {
            self.shared.bell.ring(1);
        }
        // Waiting behind other jobs does not count against this one, but a
        // pool whose threads are all stuck must not hold the caller forever.
        if started.recv_timeout(self.timeout * 12).is_err() {
            return Err(Error::TimedOut);
        }
        match done.recv_timeout(self.timeout) {
            Ok(r) => {
                if state.slow.load(Ordering::Relaxed) {
                    self.shared.count().slow.remove(kind); // it answers again
                }
                Ok(r)
            }
            Err(_) => {
                self.timed_out(kind, &state);
                Err(Error::TimedOut)
            }
        }
    }

    /// Notes that the job of `state` took too long, and replaces its thread.
    fn timed_out(&self, kind: &str, state: &JobState) {
        let mut count = self.shared.count();
        let now = Instant::now();
        let over = state.over.load(Ordering::Relaxed);
        let first_pause = self.first_pause;
        let slow = count.slow.entry(kind.to_owned()).or_insert(Slow {
            busy: 0,
            until: now,
            pause: Duration::ZERO,
        });
        // Not longer for each of the jobs that were out together.
        if now >= slow.until {
            slow.pause = (slow.pause * 2).clamp(first_pause, LONGEST_PAUSE);
            slow.until = now + slow.pause;
        }
        if over {
            return; // it ended just now, or panicked
        }
        if !state.slow.swap(true, Ordering::Relaxed) {
            slow.busy += 1;
        }
        state.stuck.store(true, Ordering::Relaxed);
        count.stuck += 1;
        self.start_threads(&mut count);
    }
}

/// The threads end once the jobs left are done.
impl Drop for Timed {
    fn drop(&mut self) {
        self.jobs = None;
        if self.apartment == Apartment::Single {
            // One ring for each thread: it finds the queue closed.
            let threads = self.shared.count().threads;
            self.shared.bell.ring(threads);
        }
    }
}

fn serve(shared: &Shared, apartment: Apartment) {
    let _com = imp::Com::init(apartment);
    // A job that panics is the caller's to notice (its answer never comes):
    // the thread is counted on for the next one. False when this thread was
    // replaced while it was stuck, and is one too many now.
    let run = |job: Job| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        let mut count = shared.count();
        let needed = count.threads <= count.max();
        if !needed {
            count.threads -= 1;
        }
        needed
    };
    match apartment {
        Apartment::Multi => {
            while let Ok(job) = shared.queue.recv() {
                if !run(job) {
                    return;
                }
            }
        }
        // Each ring is heard by one thread, and stays until one hears it. A
        // job is queued before its ring, and a thread takes one job at most
        // for each: so there is a job for every ring, and none is left
        // behind whatever the threads were doing when it came.
        Apartment::Single => loop {
            shared.bell.wait();
            match shared.queue.try_recv() {
                Ok(job) => {
                    if !run(job) {
                        return;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return,
            }
        },
    }
}

#[cfg(windows)]
mod imp {
    use super::Apartment;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::time::Duration;
    use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{CreateSemaphoreW, ReleaseSemaphore, INFINITE};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
        MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
    };

    /// How often to look for a job where there is nothing to wait on.
    const LOOK: Duration = Duration::from_millis(50);

    /// Wakes one waiting thread for each ring, which keeps until then: a
    /// semaphore. (An event set twice before a thread wakes is one wake-up.)
    /// `None` if Windows has none left to give.
    pub struct Bell(Option<OwnedHandle>);

    impl Bell {
        pub fn new() -> Self {
            // SAFETY: no name and no attributes; a semaphore with no rings
            // yet, owned by nobody else.
            let made = unsafe { CreateSemaphoreW(None, 0, i32::MAX, None) };
            // SAFETY: a handle just made, closed once, by its new owner.
            Self(
                made.ok()
                    .map(|h| unsafe { OwnedHandle::from_raw_handle(h.0) }),
            )
        }

        pub fn ring(&self, times: usize) {
            if let (Some(bell), true) = (&self.0, times > 0) {
                // SAFETY: a semaphore that is open as long as `self`.
                let _ =
                    unsafe { ReleaseSemaphore(HANDLE(bell.as_raw_handle()), times as i32, None) };
            }
        }

        /// Until a ring is heard, handling this thread's window messages:
        /// some providers talk to their thread through them.
        pub fn wait(&self) {
            loop {
                // A message that comes after this ends the wait below, and so
                // does one that came before it (MWMO_INPUTAVAILABLE).
                pump();
                let bell = self.0.as_ref().map(|b| HANDLE(b.as_raw_handle()));
                let millis = match bell {
                    Some(_) => INFINITE,
                    None => LOOK.as_millis() as u32,
                };
                // SAFETY: at most one handle, open as long as `self`; the
                // slice lives across the call.
                let woke = unsafe {
                    MsgWaitForMultipleObjectsEx(
                        Some(bell.as_slice()),
                        millis,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    )
                };
                if woke == WAIT_FAILED {
                    std::thread::sleep(LOOK);
                    return; // look for a job rather than never again
                }
                // The first handle: a ring, taken by this wait. Otherwise it
                // was a message; without a bell, every wake-up is a look.
                if bell.is_none() || woke == WAIT_OBJECT_0 {
                    return;
                }
            }
        }
    }

    /// COM for this thread; undone on drop.
    pub struct Com(bool);

    impl Com {
        pub fn init(apartment: Apartment) -> Self {
            let model = match apartment {
                Apartment::Single => COINIT_APARTMENTTHREADED,
                Apartment::Multi => COINIT_MULTITHREADED,
            };
            // SAFETY: no pointers; paired with CoUninitialize in Drop.
            Self(unsafe { CoInitializeEx(None, model) }.is_ok())
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances the successful CoInitializeEx in `init`.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn pump() {
        let mut msg = MSG::default();
        // SAFETY: a message struct the calls fill and read; this thread's
        // own queue only.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Apartment;
    use std::sync::{Condvar, Mutex, PoisonError};

    /// Wakes one waiting thread for each ring, which keeps until then.
    pub struct Bell(Mutex<usize>, Condvar);

    impl Bell {
        pub fn new() -> Self {
            Self(Mutex::new(0), Condvar::new())
        }

        pub fn ring(&self, times: usize) {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) += times;
            self.1.notify_all();
        }

        /// Until a ring is heard.
        pub fn wait(&self) {
            let rings = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let mut rings = self
                .1
                .wait_while(rings, |rings| *rings == 0)
                .unwrap_or_else(PoisonError::into_inner);
            *rings -= 1;
        }
    }

    pub struct Com;

    impl Com {
        pub fn init(_: Apartment) -> Self {
            Self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn pool(threads: usize, timeout: Duration) -> Arc<Timed> {
        Timed::new("test", threads, timeout, Apartment::Multi)
    }

    #[test]
    fn jobs_run_and_answer() {
        let sta = Timed::new("test", 2, Duration::from_secs(5), Apartment::Single);
        assert_eq!(sta.run("txt", || 41 + 1), Ok(42));
    }

    #[test]
    fn a_slow_kind_times_out_and_is_refused_after() {
        let pool = pool(1, Duration::from_millis(100));
        let t = Instant::now();
        let r = pool.run("slow", || std::thread::sleep(Duration::from_secs(2)));
        assert_eq!(r, Err(Error::TimedOut));
        assert!(t.elapsed() < Duration::from_secs(1));
        // Refused at once from now on, without running anything.
        let t = Instant::now();
        assert_eq!(pool.run("slow", || ()), Err(Error::Refused));
        assert!(t.elapsed() < Duration::from_millis(50));
        // Other kinds still work: the stuck thread was replaced.
        assert_eq!(pool.run("fast", || 7), Ok(7));
    }

    /// Has a job of `kind` time out; its thread is stuck until the sender is
    /// dropped.
    fn stick(pool: &Timed, kind: &str) -> Sender<()> {
        let (go_on, held) = crossbeam_channel::bounded::<()>(0);
        let r = pool.run(kind, move || {
            let _ = held.recv();
        });
        assert_eq!(r, Err(Error::TimedOut));
        go_on
    }

    #[test]
    fn a_slow_kind_is_tried_again_once_its_thread_is_free() {
        for apartment in KINDS {
            let mut pool = Timed::new("test", 1, Duration::from_millis(50), apartment);
            Arc::get_mut(&mut pool).unwrap().first_pause = Duration::ZERO;
            // The pause is over at once, but its thread never came back.
            let stuck = stick(&pool, "share");
            assert_eq!(pool.run("share", || 1), Err(Error::Refused));
            assert_eq!(pool.shared.count().max(), 2);
            drop(stuck);
            until("stuck for ever", || pool.shared.count().stuck == 0);
            // As many threads as at first, and it answers again.
            until("a thread too many", || pool.shared.count().threads == 1);
            assert_eq!(pool.run("share", || 1), Ok(1));
            assert!(pool.shared.count().slow.is_empty());
            // Stuck threads that came back do not add up to a pool given up.
            for _ in 0..MAX_STUCK + 1 {
                drop(stick(&pool, "share"));
                until("stuck for ever", || pool.shared.count().stuck == 0);
            }
            assert_eq!(pool.run("txt", || 1), Ok(1));
        }
    }

    #[test]
    fn a_slow_kind_rests_longer_each_time_and_until_told_to_try() {
        let pool = pool(2, Duration::from_millis(50));
        let pause = || pool.shared.count().slow["share"].pause;
        for times in 0..6 {
            drop(stick(&pool, "share"));
            until("stuck for ever", || pool.shared.count().stuck == 0);
            assert_eq!(pause(), (FIRST_PAUSE * (1 << times)).min(LONGEST_PAUSE));
            assert_eq!(pool.run("share", || 1), Err(Error::Refused));
            pool.retry();
        }
        assert_eq!(pool.run("share", || 1), Ok(1));
        assert!(!pool.skipped("share"));
    }

    #[test]
    fn one_job_at_a_time_tries_a_slow_kind_again() {
        let pool = pool(2, Duration::from_secs(20));
        pool.shared.count().slow.insert(
            "share".into(),
            Slow {
                busy: 0,
                until: Instant::now(),
                pause: FIRST_PAUSE,
            },
        );
        let (tries, is_trying) = crossbeam_channel::bounded(1);
        let (go_on, held) = crossbeam_channel::bounded::<()>(0);
        std::thread::scope(|s| {
            let p = &pool;
            let first = s.spawn(move || {
                p.run("share", move || {
                    let _ = tries.send(());
                    let _ = held.recv();
                })
            });
            is_trying.recv().unwrap();
            assert_eq!(pool.run("share", || ()), Err(Error::Refused));
            drop(go_on);
            assert_eq!(first.join().unwrap(), Ok(()));
        });
        assert_eq!(pool.run("share", || ()), Ok(()));
    }

    #[test]
    fn waiting_in_the_queue_does_not_count() {
        let pool = pool(1, Duration::from_millis(300));
        // Three 200 ms jobs on one thread: the last waits 400 ms in the
        // queue, longer than the timeout, and still succeeds.
        let handles: Vec<_> = (0..3)
            .map(|i| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || {
                    pool.run(&format!("k{i}"), || {
                        std::thread::sleep(Duration::from_millis(200))
                    })
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), Ok(()));
        }
    }

    #[test]
    fn too_many_stuck_threads_give_up() {
        let pool = pool(1, Duration::from_millis(50));
        for i in 0..MAX_STUCK {
            let r = pool.run(&format!("hang{i}"), || {
                std::thread::sleep(Duration::from_secs(3))
            });
            assert_eq!(r, Err(Error::TimedOut));
        }
        assert!(pool.skipped("anything"));
        assert_eq!(pool.run("anything", || 1), Err(Error::Refused));
    }

    /// Waits until `is` holds; a test that would wait forever fails.
    fn until(what: &str, is: impl Fn() -> bool) {
        let t = Instant::now();
        while !is() {
            assert!(t.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    const KINDS: [Apartment; 2] = [Apartment::Multi, Apartment::Single];

    #[test]
    fn threads_start_when_needed() {
        for apartment in KINDS {
            let pool = Timed::new("test", 4, Duration::from_secs(5), apartment);
            assert_eq!(pool.shared.count().threads, 0, "nothing to do yet");
            for i in 0..20 {
                assert_eq!(pool.run("txt", move || i), Ok(i));
            }
            assert_eq!(pool.shared.count().threads, 1, "one job after another");
        }
    }

    #[test]
    fn every_job_gets_a_thread_up_to_the_pools_size() {
        for apartment in KINDS {
            let pool = Timed::new("test", 3, Duration::from_secs(20), apartment);
            // Jobs that end only once three run at the same time; six of
            // them, so three wait in the queue meanwhile.
            let together = Arc::new(std::sync::Barrier::new(3));
            for _ in 0..50 {
                std::thread::scope(|s| {
                    for _ in 0..6 {
                        let (pool, together) = (&pool, Arc::clone(&together));
                        s.spawn(move || {
                            assert_eq!(
                                pool.run("txt", move || {
                                    together.wait();
                                }),
                                Ok(())
                            );
                        });
                    }
                });
            }
            assert_eq!(pool.shared.count().threads, 3);
            assert_eq!(pool.shared.count().jobs, 0);
        }
    }

    #[test]
    fn a_job_behind_a_stuck_one_gets_the_replacement() {
        for apartment in KINDS {
            let pool = Timed::new("test", 1, Duration::from_millis(200), apartment);
            let (go_on, held) = crossbeam_channel::bounded::<()>(0);
            let (stuck, is_stuck) = crossbeam_channel::bounded(1);
            std::thread::scope(|s| {
                let p = &pool;
                s.spawn(move || {
                    let r = p.run("hang", move || {
                        let _ = stuck.send(());
                        let _ = held.recv();
                    });
                    assert_eq!(r, Err(Error::TimedOut));
                });
                is_stuck.recv().unwrap();
                assert_eq!(pool.run("txt", || 7), Ok(7));
            });
            drop(go_on);
        }
    }

    #[test]
    fn a_panic_does_not_cost_a_thread() {
        for apartment in KINDS {
            let pool = Timed::new("test", 1, Duration::from_secs(20), apartment);
            assert_eq!(
                pool.run::<()>("bad", || panic!("on purpose")),
                Err(Error::TimedOut)
            );
            assert_eq!(pool.run("txt", || 7), Ok(7));
            assert_eq!(pool.shared.count().jobs, 0);
        }
    }

    #[test]
    fn threads_end_with_the_pool() {
        for apartment in KINDS {
            let pool = Timed::new("test", 3, Duration::from_secs(20), apartment);
            let together = Arc::new(std::sync::Barrier::new(3));
            std::thread::scope(|s| {
                for _ in 0..3 {
                    let (pool, together) = (&pool, Arc::clone(&together));
                    s.spawn(move || {
                        pool.run("txt", move || {
                            together.wait();
                        })
                    });
                }
            });
            let shared = Arc::downgrade(&pool.shared);
            assert!(shared.strong_count() >= 4, "three threads and the pool");
            drop(pool);
            until("a thread stays", || shared.strong_count() == 0);
        }
    }

    /// How often the threads called `name` went to sleep so far.
    #[cfg(target_os = "linux")]
    fn sleeps(name: &str) -> Vec<u64> {
        let tasks = std::fs::read_dir("/proc/self/task").unwrap().flatten();
        tasks
            .filter_map(|t| std::fs::read_to_string(t.path().join("status")).ok())
            .filter(|s| s.lines().next() == Some(&format!("Name:\t{name}")))
            .filter_map(|s| {
                let line = s.lines().find(|l| l.starts_with("voluntary_ctxt"))?;
                line.split_whitespace().nth(1)?.parse().ok()
            })
            .collect()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_waiting_thread_sleeps_on() {
        for (apartment, name) in KINDS.into_iter().zip(["idle-multi", "idle-single"]) {
            let pool = Timed::new(name, 1, Duration::from_secs(20), apartment);
            assert_eq!(pool.run("txt", || 7), Ok(7));
            // Once it waits, nothing wakes it: at most the one sleep it was
            // still on its way to is added.
            std::thread::sleep(Duration::from_millis(50));
            let before = sleeps(name);
            std::thread::sleep(Duration::from_millis(500));
            let after = sleeps(name);
            assert_eq!((before.len(), after.len()), (1, 1));
            assert!(
                after[0] <= before[0] + 1,
                "woke {} times",
                after[0] - before[0]
            );
        }
    }
}
