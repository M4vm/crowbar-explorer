//! Looks at the items of a large folder on a few threads at once (Linux):
//! the names come from the disk many at a time, but the size and date of
//! each item take a call of their own. A small folder is done before
//! threads would have started.
//!
//! For local disks only: a server that does not answer would keep all of
//! the threads waiting, not one, and most send the details with the names.

use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use std::collections::VecDeque;
use std::io;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// The most threads that look, the listing's own among them. Eight were no
/// faster than four on four cores.
const THREADS: usize = 4;

/// With fewer items than this left, the listing's own thread does them:
/// starting the others and waiting for their end costs as much as they save,
/// and more on a busy computer.
const WORTH_IT: usize = 2048;

/// How many items a thread takes at a time. Not many: on a slow disk the
/// rows that are ready wait while the listing's own thread does some.
const PORTION: usize = 128;

/// How many portions are read ahead of the rows handed over, at most.
const AHEAD: usize = 128;

struct Job<I, T> {
    items: Vec<I>,
    done: Sender<Vec<T>>,
}

/// Hands `take` what `look` says of each of `items`, in their order; `look`
/// runs on several threads if there are many. Ends at an error of `items`,
/// after what came before it, and soon after `take` says `Break`. No thread
/// is left then.
pub(crate) fn in_order<I: Send, T: Send>(
    mut items: impl Iterator<Item = io::Result<I>>,
    look: impl Fn(I) -> T + Sync,
    mut take: impl FnMut(T) -> ControlFlow<()>,
) -> io::Result<ControlFlow<()>> {
    let head: Vec<_> = items.by_ref().take(WORTH_IT).collect();
    let threads = threads();
    if head.len() < WORTH_IT || threads < 2 {
        for item in head.into_iter().chain(items) {
            if take(look(item?)).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        return Ok(ControlFlow::Continue(()));
    }
    let mut items = head.into_iter().chain(items);
    let stop = AtomicBool::new(false);
    let work = |job: Job<I, T>| {
        let mut found = Vec::with_capacity(job.items.len());
        for item in job.items {
            // Relaxed is enough: it carries no data.
            if stop.load(Ordering::Relaxed) {
                return;
            }
            found.push(look(item));
        }
        let _ = job.done.send(found);
    };
    let (send, jobs) = unbounded::<Job<I, T>>();
    std::thread::scope(|scope| {
        // Dropped when this ends: that ends the threads.
        let send = send;
        for _ in 1..threads {
            let (jobs, work) = (jobs.clone(), &work);
            // Without it the others do it all, or this one alone.
            let _ = std::thread::Builder::new()
                .name("crowbar-details".into())
                .spawn_scoped(scope, move || jobs.iter().for_each(work));
        }
        let mut ahead: VecDeque<Receiver<Vec<T>>> = VecDeque::new();
        let (mut more, mut failed) = (true, None);
        loop {
            let mut ready = ahead.front().and_then(|next| next.try_recv().ok());
            if ready.is_none() {
                if more && ahead.len() < AHEAD {
                    let mut portion = Vec::with_capacity(PORTION);
                    while more && portion.len() < PORTION {
                        match items.next() {
                            Some(Ok(item)) => portion.push(item),
                            other => {
                                more = false;
                                failed = other.and_then(Result::err);
                            }
                        }
                    }
                    let (done, found) = bounded(1);
                    ahead.push_back(found);
                    let _ = send.send(Job {
                        items: portion,
                        done,
                    });
                    continue;
                }
                if let Ok(job) = jobs.try_recv() {
                    work(job);
                    continue;
                }
                // Fails after a panic in `look`, which the scope passes on.
                ready = ahead.front().and_then(|next| next.recv().ok());
            }
            let Some(found) = ready else {
                return failed.map_or(Ok(ControlFlow::Continue(())), Err);
            };
            ahead.pop_front();
            for one in found {
                if take(one).is_break() {
                    stop.store(true, Ordering::Relaxed);
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
    })
}

/// How many threads look. Asking the system reads files: done once.
fn threads() -> usize {
    static CORES: OnceLock<usize> = OnceLock::new();
    let cores = CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    THREADS.min(*cores)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    /// What `in_order` ended with and handed over, of the numbers below
    /// `len`, or up to the error at `bad`.
    fn run(len: usize, bad: Option<usize>) -> (io::Result<ControlFlow<()>>, Vec<usize>) {
        let items = (0..len).map(|i| match bad {
            Some(at) if at == i => Err(io::Error::other("bad")),
            _ => Ok(i),
        });
        let look = |i: usize| {
            // Some portions take longer than those after them.
            if i.wrapping_mul(0x9E37_79B9).is_multiple_of(1021) {
                std::thread::sleep(Duration::from_millis(1));
            }
            i * 2
        };
        let mut got = Vec::new();
        let end = in_order(items, look, |i| {
            got.push(i);
            ControlFlow::Continue(())
        });
        (end, got)
    }

    #[test]
    fn everything_comes_in_order() {
        let many = PORTION * (AHEAD + 3) + 7;
        for len in [0, 1, WORTH_IT - 1, WORTH_IT, WORTH_IT + 1, many] {
            let (end, got) = run(len, None);
            assert_eq!(end.unwrap(), ControlFlow::Continue(()), "{len}");
            assert!(got.into_iter().eq((0..len).map(|i| i * 2)), "{len}");
        }
    }

    /// What came before an error is handed over, and nothing after it.
    #[test]
    fn an_error_ends_it() {
        for bad in [0, 5, WORTH_IT - 1, WORTH_IT, WORTH_IT * 3 + 1] {
            let (end, got) = run(WORTH_IT * 4, Some(bad));
            assert_eq!(end.unwrap_err().to_string(), "bad", "{bad}");
            assert!(got.into_iter().eq((0..bad).map(|i| i * 2)), "{bad}");
        }
    }

    /// `Break` ends it with most of a long list never looked at.
    #[test]
    fn a_break_stops_every_thread() {
        let looked = AtomicUsize::new(0);
        let look = |i: usize| {
            looked.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_micros(50));
            i
        };
        let mut got = 0;
        let end = in_order((0..1_000_000).map(Ok), look, |_| {
            got += 1;
            match got {
                1000 => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        });
        assert_eq!((end.unwrap(), got), (ControlFlow::Break(()), 1000));
        // At most what was read ahead.
        assert!(looked.into_inner() <= 1000 + PORTION * (AHEAD + THREADS));
    }
}
