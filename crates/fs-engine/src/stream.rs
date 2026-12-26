//! Listing on a background thread, streamed to the UI over a channel.
//!
//! The UI thread calls [`list_in_background`], keeps the returned [`Listing`],
//! and drains [`Listing::events`] with `try_recv` when the `notify` callback has
//! woken it (for egui: `ctx.request_repaint()`). Navigating away
//! is just dropping the `Listing`: the backend stops at its next batch.

use crate::{ControlFlow, Entry, Lister};
use crossbeam_channel::{Receiver, Sender};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Instant;

/// A message from a background listing.
#[derive(Debug)]
pub enum ListEvent {
    /// More entries, in the order the filesystem returned them.
    Batch(Vec<Entry>),
    /// The listing ended: `Ok` once every entry has been sent, `Err` if it failed
    /// part-way (the batches already sent are still valid). Always the last
    /// message, except after a cancel, when nothing more is sent at all.
    Done(io::Result<()>),
}

/// A listing running on a background thread. Dropping it cancels the listing.
pub struct Listing {
    events: Receiver<ListEvent>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    stamps: Arc<Stamps>,
}

/// When the listing thread sent its first batch and its `Done`. Set before the
/// send, so they are known by the time the event is received, however late
/// the UI gets to it (the first frame waits for the window to open).
#[derive(Default)]
struct Stamps {
    first_batch: OnceLock<Instant>,
    done: OnceLock<Instant>,
}

impl Listing {
    /// The stream of batches, then one `Done`. Never blocks the caller if read
    /// with `try_recv`. The channel disconnects when the thread has exited.
    pub fn events(&self) -> &Receiver<ListEvent> {
        &self.events
    }

    /// Asks the backend to stop. It finishes at most the batch it is building
    /// (up to [`crate::BATCH_SIZE`] entries) and sends no `Done`.
    ///
    /// Note: a syscall that is already waiting on a slow network share is not
    /// interrupted; the thread exits once it returns.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Time from the start to the first batch being sent, once it was.
    pub fn first_batch_after(&self) -> Option<std::time::Duration> {
        let at = self.stamps.first_batch.get()?;
        Some(at.duration_since(self.started))
    }

    /// When `Done` was sent, once it was.
    pub fn done_at(&self) -> Option<Instant> {
        self.stamps.done.get().copied()
    }

    /// Time from the start to `Done` being sent, once it was.
    pub fn done_after(&self) -> Option<std::time::Duration> {
        let at = self.stamps.done.get()?;
        Some(at.duration_since(self.started))
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        // Never join here: the UI thread must not wait on the disk.
        self.cancel();
    }
}

/// Lists `dir` with `lister` on a new thread and streams the results.
///
/// `notify` runs on the listing thread right after each message is sent, so the UI
/// can sleep until there is something to read. Keep it cheap and non-blocking.
///
/// Errors only if the thread cannot be spawned; listing errors arrive as
/// [`ListEvent::Done`]`(Err(..))`.
pub fn list_in_background(
    lister: Arc<dyn Lister>,
    dir: PathBuf,
    notify: impl Fn() + Send + 'static,
) -> io::Result<Listing> {
    // Unbounded: the UI keeps every entry anyway, so a bound would only make the
    // backend wait on the UI. Memory is bounded by the folder size.
    let (tx, rx) = crossbeam_channel::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let stamps = Arc::new(Stamps::default());
    let thread_stamps = Arc::clone(&stamps);
    let started = Instant::now();
    thread::Builder::new()
        .name("crowbar-list".into())
        .spawn(move || run(lister.as_ref(), &dir, &tx, &flag, &thread_stamps, &notify))?;
    Ok(Listing {
        events: rx,
        cancel,
        started,
        stamps,
    })
}

fn run(
    lister: &dyn Lister,
    dir: &Path,
    tx: &Sender<ListEvent>,
    cancel: &AtomicBool,
    stamps: &Stamps,
    notify: &dyn Fn(),
) {
    // Relaxed is enough: the flag carries no data, it only says "stop".
    let cancelled = || cancel.load(Ordering::Relaxed);
    if cancelled() {
        return;
    }
    let result = lister.list(dir, &mut |batch| {
        if cancelled() {
            return ControlFlow::Break(());
        }
        stamps.first_batch.get_or_init(Instant::now);
        // A send error means the Listing (and its receiver) is gone: stop too.
        if tx.send(ListEvent::Batch(batch)).is_err() {
            return ControlFlow::Break(());
        }
        notify();
        ControlFlow::Continue(())
    });
    if cancelled() {
        return;
    }
    stamps.done.get_or_init(Instant::now);
    if tx.send(ListEvent::Done(result)).is_ok() {
        notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{default_lister, Sink};
    use crossbeam_channel::RecvTimeoutError;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// A backend that never ends on its own: only a `Break` from the sink stops it.
    struct Endless;

    impl Lister for Endless {
        fn name(&self) -> &str {
            "endless"
        }

        fn list(&self, _dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
            loop {
                let entry = Entry {
                    name: "x".into(),
                    is_dir: false,
                    size: 0,
                    modified: None,
                    hidden: false,
                    link: false,
                    cloud: false,
                    shown: None,
                };
                if sink(vec![entry]).is_break() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Drains `rx` until the thread exits, failing if it is still running after
    /// TIMEOUT. Returns the events seen.
    fn drain_until_disconnected(rx: &Receiver<ListEvent>) -> Vec<ListEvent> {
        let mut seen = Vec::new();
        loop {
            match rx.recv_timeout(TIMEOUT) {
                Ok(ev) => seen.push(ev),
                Err(RecvTimeoutError::Disconnected) => return seen,
                Err(RecvTimeoutError::Timeout) => panic!("listing thread did not stop"),
            }
        }
    }

    #[test]
    fn delivers_every_entry_then_done() {
        let dir = std::env::temp_dir().join(format!("crowbar-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..1500 {
            std::fs::write(dir.join(format!("f{i}")), b"").unwrap();
        }
        let wakeups = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakeups);
        let listing = list_in_background(Arc::from(default_lister()), dir.clone(), move || {
            counter.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
        let events = drain_until_disconnected(listing.events());
        // One wake-up per message, the last one after Done.
        assert_eq!(wakeups.load(Ordering::Relaxed), events.len());
        let (last, batches) = events.split_last().unwrap();
        assert!(matches!(last, ListEvent::Done(Ok(()))), "{last:?}");
        let total: usize = batches
            .iter()
            .map(|e| match e {
                ListEvent::Batch(b) => b.len(),
                ListEvent::Done(_) => panic!("Done before the end"),
            })
            .sum();
        assert_eq!(total, 1500);
        // Stamped by the thread, independent of when we read the events.
        let first = listing.first_batch_after().expect("first batch stamped");
        let done = listing.done_after().expect("done stamped");
        assert!(first <= done);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn errors_arrive_as_done() {
        let dir = std::env::temp_dir().join("crowbar-stream-does-not-exist");
        let listing = list_in_background(Arc::from(default_lister()), dir, || {}).unwrap();
        let events = drain_until_disconnected(listing.events());
        assert!(
            matches!(events.as_slice(), [ListEvent::Done(Err(_))]),
            "{events:?}"
        );
    }

    #[test]
    fn cancel_stops_the_backend_without_done() {
        let listing = list_in_background(Arc::new(Endless), PathBuf::new(), || {}).unwrap();
        assert!(matches!(
            listing.events().recv_timeout(TIMEOUT),
            Ok(ListEvent::Batch(_))
        ));
        listing.cancel();
        let rest = drain_until_disconnected(listing.events());
        assert!(rest.iter().all(|e| matches!(e, ListEvent::Batch(_))));
    }

    #[test]
    fn dropping_the_listing_cancels_it() {
        let listing = list_in_background(Arc::new(Endless), PathBuf::new(), || {}).unwrap();
        let rx = listing.events().clone();
        assert!(matches!(rx.recv_timeout(TIMEOUT), Ok(ListEvent::Batch(_))));
        drop(listing);
        let rest = drain_until_disconnected(&rx);
        assert!(rest.iter().all(|e| matches!(e, ListEvent::Batch(_))));
    }
}
