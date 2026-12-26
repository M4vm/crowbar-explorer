//! Asks something again and again off the UI thread, and draws a frame only
//! for news.
//!
//! A frame costs little on a graphics card, but Windows draws on the
//! processor where there is none it can use (a virtual machine, a remote
//! session, a missing driver): there a frame takes all cores for a moment,
//! and one every few seconds shows as load while nothing happens. So the
//! waiting and the comparing are done here, not by waking the UI.

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// What one round of asking came to.
pub enum Round<T> {
    /// Something new: it is handed over, and the asking ends.
    News(T),
    /// Nothing new: asked again after this long.
    Again(Duration),
}

/// What the UI gets.
#[derive(Debug, PartialEq, Eq)]
pub enum Said<T> {
    News(T),
    /// The window is not used any more: ask again once it is.
    Paused,
}

/// One thing asked for until there is news of it. Dropping it ends the
/// asking (a round under way is finished, its answer dropped).
pub struct Asking<T> {
    said: Receiver<Said<T>>,
    /// Between two rounds: nothing is under way.
    resting: Arc<AtomicBool>,
    _wanted: Sender<()>,
}

impl<T: Send + 'static> Asking<T> {
    /// Asks with `ask` on a thread called `name`, `first` from now and then as
    /// each round says. `needed`: something is shown empty until there is an
    /// answer, so it is asked for in a window that is not used, too. None if
    /// no thread could be started.
    pub fn start(
        name: &str,
        ctx: &egui::Context,
        first: Duration,
        needed: bool,
        mut ask: impl FnMut() -> Round<T> + Send + 'static,
    ) -> Option<Asking<T>> {
        let (wanted, gone) = crossbeam_channel::bounded::<()>(0);
        let (say, said) = crossbeam_channel::bounded(1);
        let resting = Arc::new(AtomicBool::new(!first.is_zero()));
        let (rests, ctx) = (Arc::clone(&resting), ctx.clone());
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut wait = first;
                loop {
                    if !wait.is_zero() {
                        if gone.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected) {
                            return;
                        }
                        // Not said aloud: using the window draws a frame.
                        if !needed && !ctx.input(|i| i.focused) {
                            let _ = say.send(Said::Paused);
                            return;
                        }
                        rests.store(false, Ordering::Relaxed);
                    }
                    match ask() {
                        Round::News(news) => {
                            if say.send(Said::News(news)).is_ok() {
                                ctx.request_repaint();
                            }
                            return;
                        }
                        Round::Again(after) => {
                            // Never without a pause.
                            wait = after.max(Duration::from_millis(1));
                            rests.store(true, Ordering::Relaxed);
                        }
                    }
                }
            })
            .ok()?;
        Some(Asking {
            said,
            resting,
            _wanted: wanted,
        })
    }

    /// What there is to say, if anything yet; the asking is over then.
    pub fn take(&self) -> Option<Said<T>> {
        match self.said.try_recv() {
            Ok(said) => Some(said),
            Err(crossbeam_channel::TryRecvError::Empty) => None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => Some(Said::Paused),
        }
    }

    /// Whether [`Self::take`] has something.
    #[cfg(test)]
    pub fn is_over(&self) -> bool {
        !self.said.is_empty()
    }

    /// Whether it waits for its next round.
    pub fn is_resting(&self) -> bool {
        self.resting.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::Instant;

    /// Counts the frames asked for from now on.
    pub fn count_frames(ctx: &egui::Context) -> Arc<AtomicU32> {
        let frames = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&frames);
        ctx.set_request_repaint_callback(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
        });
        frames
    }

    /// Draws one frame of a window that is `focused` or not.
    fn frame(ctx: &egui::Context, focused: bool) {
        let input = egui::RawInput {
            focused,
            ..Default::default()
        };
        // The first frame asks for another by itself.
        for _ in 0..3 {
            let mut out = ctx.run_ui(input.clone(), |_| {});
            out.textures_delta.clear();
        }
    }

    fn until(what: &str, mut is: impl FnMut() -> bool) {
        let t = Instant::now();
        while !is() {
            assert!(t.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    const SOON: Duration = Duration::from_millis(2);

    #[test]
    fn only_news_draws_a_frame() {
        let ctx = egui::Context::default();
        frame(&ctx, true);
        let frames = count_frames(&ctx);
        let rounds = Arc::new(AtomicU32::new(0));
        let (asked, news) = (Arc::clone(&rounds), Arc::new(AtomicBool::new(false)));
        let is_new = Arc::clone(&news);
        let asking = Asking::start("test-asking", &ctx, Duration::ZERO, false, move || {
            asked.fetch_add(1, Ordering::Relaxed);
            match is_new.load(Ordering::Relaxed) {
                true => Round::News(7),
                false => Round::Again(SOON),
            }
        })
        .unwrap();
        until("asked again and again", || {
            rounds.load(Ordering::Relaxed) > 20
        });
        assert_eq!(frames.load(Ordering::Relaxed), 0);
        assert_eq!(asking.take(), None);
        news.store(true, Ordering::Relaxed);
        until("a frame", || frames.load(Ordering::Relaxed) > 0);
        assert_eq!(asking.take(), Some(Said::News(7)));
    }

    #[test]
    fn a_window_that_is_not_used_asks_only_for_what_it_needs() {
        let ctx = egui::Context::default();
        frame(&ctx, false);
        let frames = count_frames(&ctx);
        let asking = Asking::<()>::start("test-asking", &ctx, SOON, false, || unreachable!());
        let asking = asking.unwrap();
        until("paused", || asking.take() == Some(Said::Paused));
        assert_eq!(frames.load(Ordering::Relaxed), 0);
        let asking = Asking::start("test-asking", &ctx, SOON, true, || Round::News(1)).unwrap();
        until("asked", || asking.take() == Some(Said::News(1)));
    }

    #[test]
    fn it_ends_when_nobody_wants_it() {
        let ctx = egui::Context::default();
        frame(&ctx, true);
        let alive = Arc::new(());
        let held = Arc::clone(&alive);
        let asking = Asking::<()>::start("test-asking", &ctx, Duration::ZERO, false, move || {
            let _ = &held;
            Round::Again(Duration::from_secs(3600))
        })
        .unwrap();
        until("rests", || asking.is_resting());
        drop(asking);
        until("over", || Arc::strong_count(&alive) == 1);
    }
}
