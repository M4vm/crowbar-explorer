//! A few threads that run jobs with a timeout, for code that can hang:
//! third-party thumbnail providers, and reads from network shares.
//!
//! The caller waits at most `timeout` once its job has started (time spent
//! waiting in the queue does not count). A job that times out marks its
//! `kind` (a file type, or a share) slow: later jobs of that kind are refused
//! at once for the rest of the session. The thread stuck in it is replaced;
//! after [`MAX_STUCK`] stuck threads the pool refuses everything.

use crate::Error;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Threads stuck in a job before the pool gives up.
pub const MAX_STUCK: usize = 4;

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
    jobs: Sender<Job>,
    queue: Receiver<Job>,
    timeout: Duration,
    stuck: AtomicUsize,
    slow: Mutex<HashSet<String>>,
}

impl Timed {
    pub fn new(
        name: &'static str,
        threads: usize,
        timeout: Duration,
        apartment: Apartment,
    ) -> Arc<Self> {
        let (jobs, queue) = crossbeam_channel::unbounded();
        let pool = Arc::new(Self {
            name,
            apartment,
            jobs,
            queue,
            timeout,
            stuck: AtomicUsize::new(0),
            slow: Mutex::new(HashSet::new()),
        });
        for _ in 0..threads.max(1) {
            pool.spawn();
        }
        pool
    }

    fn spawn(&self) {
        let queue = self.queue.clone();
        let apartment = self.apartment;
        // A pool that cannot start threads refuses its jobs (they time out
        // waiting to start): only those thumbnails are missing.
        let _ = std::thread::Builder::new()
            .name(self.name.into())
            .spawn(move || serve(&queue, apartment));
    }

    fn slow(&self) -> MutexGuard<'_, HashSet<String>> {
        self.slow.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether jobs of `kind` are refused: it timed out before, or the pool
    /// gave up.
    pub fn skipped(&self, kind: &str) -> bool {
        self.stuck.load(Ordering::Relaxed) >= MAX_STUCK || self.slow().contains(kind)
    }

    /// Runs `f` on a pool thread and returns its answer, or
    /// `Err(TimedOut)` when it has not finished `timeout` after starting.
    /// Refused kinds get `Err(Unsupported)` without running.
    pub fn run<R: Send + 'static>(
        &self,
        kind: &str,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, Error> {
        if self.skipped(kind) {
            return Err(Error::Unsupported);
        }
        let (started_tx, started) = crossbeam_channel::bounded(1);
        let (done_tx, done) = crossbeam_channel::bounded(1);
        let job: Job = Box::new(move || {
            let _ = started_tx.send(());
            let _ = done_tx.send(f());
        });
        self.jobs.send(job).map_err(|_| Error::Unsupported)?;
        // Waiting behind other jobs does not count against this one, but a
        // pool whose threads are all stuck must not hold the caller forever.
        if started.recv_timeout(self.timeout * 12).is_err() {
            return Err(Error::TimedOut);
        }
        match done.recv_timeout(self.timeout) {
            Ok(r) => Ok(r),
            Err(_) => {
                self.slow().insert(kind.to_owned());
                // That thread is stuck in the job: replace it.
                if self.stuck.fetch_add(1, Ordering::Relaxed) + 1 < MAX_STUCK {
                    self.spawn();
                }
                Err(Error::TimedOut)
            }
        }
    }
}

fn serve(queue: &Receiver<Job>, apartment: Apartment) {
    let _com = imp::Com::init(apartment);
    loop {
        match queue.recv_timeout(Duration::from_millis(50)) {
            Ok(job) => job(),
            // Some providers talk to their thread through window messages.
            Err(RecvTimeoutError::Timeout) if apartment == Apartment::Single => imp::pump(),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::Apartment;
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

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

    pub fn pump() {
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

    pub struct Com;

    impl Com {
        pub fn init(_: Apartment) -> Self {
            Self
        }
    }

    pub fn pump() {}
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
        assert_eq!(pool.run("slow", || ()), Err(Error::Unsupported));
        assert!(t.elapsed() < Duration::from_millis(50));
        // Other kinds still work: the stuck thread was replaced.
        assert_eq!(pool.run("fast", || 7), Ok(7));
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
        assert_eq!(pool.run("anything", || 1), Err(Error::Unsupported));
    }
}
