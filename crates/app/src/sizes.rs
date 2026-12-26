//! Folder sizes for the open folder, from the index, or by walking the
//! subfolders where there is none (Linux: a USB disk, or no index at all).
//!
//! The index (the helper, or this process when elevated) keeps every folder's
//! total current. [`SizesWatch`] asks for the open folder's subfolders once
//! its listing is done, and again every [`REFRESH`] while it is on screen in
//! the window being used, so a download or a delete deep inside shows up
//! within seconds. A folder off screen, or in a window behind, is asked about
//! once; what is due by then is asked when it is looked at again. Each answer
//! takes a few milliseconds of the helper's time (one pass over the volume's
//! folders) and nothing of the UI thread's: waiting, asking, and comparing the
//! answer with the last one, run on a thread of their own ([`crate::asking`]).
//! Only when something changed is a frame drawn and the folder model updated
//! (29,000 folders take the UI thread about 6 ms: docs/BENCHMARKS.md).
//!
//! A walk costs disk reads, so it is done for the panes on screen only, stops
//! when its folder is left, and is repeated so that it takes at most a
//! twentieth of the time ([`walk_again`]), and only while the window is used.

use crate::asking::{Asking, Round, Said};
use crate::folder::FolderModel;
use crate::search::{Searcher, Source};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the open folder is left alone between two asks.
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// After an answer from the index.
    refresh: Duration,
    /// After an error (folder not indexed, drive still loading).
    retry: Duration,
    /// The least time between two walks of a folder.
    walk: Duration,
}

impl Default for Pace {
    fn default() -> Pace {
        Pace {
            refresh: REFRESH,
            retry: Duration::from_secs(3),
            walk: Duration::from_secs(10),
        }
    }
}

impl Pace {
    /// How long to leave a folder alone after a walk that took `took`.
    fn walk_again(self, took: Duration) -> Duration {
        (took * 20).max(self.walk)
    }

    fn after(self, walked: bool, took: Duration) -> Duration {
        if walked {
            self.walk_again(took)
        } else {
            self.refresh
        }
    }
}

/// How often the open folder's sizes are asked for again.
const REFRESH: Duration = Duration::from_secs(2);
/// How often to look whether the index is done with a folder we left.
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// A folder's total and its subfolders' totals, by name, and the
/// subfolders that hold a project (see [`crowbar_index::Badge`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSizes {
    pub total: u64,
    pub folders: HashMap<OsString, u64>,
    pub badges: HashMap<OsString, crowbar_index::Badge>,
    /// Subfolders that could not be sized: shown without a size.
    pub unknown: HashSet<OsString>,
    /// Walked for, not from an index.
    pub walked: bool,
}

impl FolderSizes {
    /// The total of subfolder `name`; 0 if the index does not know it (yet).
    pub fn of(&self, name: &OsStr) -> u64 {
        self.folders.get(name).copied().unwrap_or(0)
    }
}

/// New sizes, and how long they took from asking to arriving.
type Answer = (FolderSizes, Duration);

struct Ask {
    model: u64,
    path: PathBuf,
    answer: Asking<Answer>,
    stop: Arc<AtomicBool>,
}

/// Nobody waits for the answer any more: a walk stops.
impl Drop for Ask {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Keeps the open folder's sizes current.
#[derive(Default)]
pub struct SizesWatch {
    ask: Option<Ask>,
    /// The model and folder the last answer was for, and when to ask again.
    next: Option<(u64, PathBuf, Instant)>,
    /// The last sizes, for the folder they belong to: a refreshed listing of
    /// the same folder shows them at once, before its own answer.
    last: Option<(PathBuf, Arc<FolderSizes>)>,
    /// How long the last new answer took to arrive, for the benchmark line.
    took: Option<Duration>,
    pace: Pace,
}

impl SizesWatch {
    /// Call once per frame with the pane's folder; `shown` if it is on screen.
    pub fn step(
        &mut self,
        folder: &mut FolderModel,
        searcher: &Searcher,
        shown: bool,
        ctx: &egui::Context,
        now: Instant,
    ) {
        let source = searcher.source();
        let walks = source.may_walk();
        // A walk answers for its folder, listed again or not.
        let ours = self
            .ask
            .as_ref()
            .is_some_and(|ask| ask.model == folder.id() || (walks && ask.path == folder.path()));
        // Not worth a walk, nor asking again, once the folder is off screen.
        // An index that is at it answers in a moment: that one is waited for.
        let ends = |ask: &Ask| walks || ask.answer.is_resting();
        if (!shown || folder.is_results() || !ours) && self.ask.as_ref().is_some_and(ends) {
            self.ask = None;
        }
        // Inside an archive there is no disk to size.
        if folder.is_results()
            || !folder.is_settled()
            || crowbar_fs_engine::archive::is_inside(folder.path())
        {
            return;
        }
        if folder.totals().is_none() {
            if let Some((path, sizes)) = &self.last {
                if path == folder.path() {
                    folder.set_folder_sizes(sizes);
                }
            }
        }
        if let Some(ask) = &self.ask {
            let Some(said) = ask.answer.take() else {
                // Nothing new is not told: look whether it is over.
                if !(shown && ours) {
                    ctx.request_repaint_after(LOOK_AGAIN);
                }
                return;
            };
            let mut wait = Duration::ZERO; // for a folder we left, or a pause
            if let (Said::News((sizes, took)), true) = (said, ours) {
                folder.set_folder_sizes(&sizes);
                wait = self.pace.after(sizes.walked, took);
                self.took = Some(took);
                self.last = Some((ask.path.clone(), Arc::new(sizes)));
            }
            self.next = Some((folder.id(), folder.path().to_path_buf(), now + wait));
            self.ask = None;
        }
        if !walks && !matches!(source, Source::Helper | Source::InProcess) {
            self.ask = None;
            return;
        }
        // A folder that keeps changing is listed again and again: that must
        // not start a walk each time.
        let due = match &self.next {
            Some((model, _, at)) if *model == folder.id() => *at,
            Some((_, path, at)) if walks && path == folder.path() => *at,
            _ => now,
        };
        // Sizes known already wait until the window is used again (which
        // draws a frame), and off screen until the folder is shown again.
        // A new listing of a folder in sight is asked about all the same.
        let last = self.next.as_ref();
        let same = walks || last.is_some_and(|(model, _, _)| *model == folder.id());
        let needed = shown && !(same && folder.totals().is_some());
        let idle = if shown {
            !needed && !ctx.input(|i| i.focused)
        } else {
            walks || last.is_some_and(|(_, path, _)| path == folder.path())
        };
        if idle {
            return;
        }
        let path = folder.path().to_path_buf();
        // The last answer, if this folder shows it: an equal one is dropped
        // off the UI thread.
        let previous = self
            .last
            .as_ref()
            .filter(|(p, _)| *p == path && folder.totals().is_some())
            .map(|(_, sizes)| Arc::clone(sizes));
        let stop = Arc::new(AtomicBool::new(false));
        let (pace, stopped) = (self.pace, Arc::clone(&stop));
        let (asker, at) = (searcher.asker(), path.clone());
        let answer = Asking::start(
            "crowbar-sizes-watch",
            ctx,
            due.saturating_duration_since(now),
            needed,
            move || {
                let asked_at = Instant::now();
                let answer = asker.folder_sizes(&at, &stopped);
                let took = asked_at.elapsed();
                match answer {
                    Ok(s) if previous.as_deref() == Some(&s) => {
                        Round::Again(pace.after(s.walked, took))
                    }
                    Ok(s) => Round::News((s, took)),
                    _ if walks => Round::Again(pace.after(true, took)),
                    _ => Round::Again(pace.retry),
                }
            },
        );
        let Some(answer) = answer else {
            self.next = Some((folder.id(), path, now + self.pace.retry));
            return;
        };
        self.ask = Some(Ask {
            model: folder.id(),
            answer,
            path,
            stop,
        });
    }

    /// How long the last answer took, from asking to arriving.
    pub fn took(&self) -> Option<Duration> {
        self.took
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_walks_are_repeated_less_often() {
        let pace = Pace::default();
        assert_eq!(pace.walk_again(Duration::from_millis(5)), pace.walk);
        assert_eq!(
            pace.walk_again(Duration::from_secs(6)),
            Duration::from_secs(120)
        );
    }

    /// A folder with one subfolder in a window, its focus played.
    /// The source is one that is asked again and again (as on Windows); here
    /// it answers by walking.
    #[cfg(unix)]
    struct Stage {
        root: PathBuf,
        folder: FolderModel,
        searcher: Searcher,
        watch: SizesWatch,
        ctx: egui::Context,
    }

    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)] // Test setup.
    impl Stage {
        fn new(name: &str) -> Stage {
            let root = std::env::temp_dir().join(format!("crowbar-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("sub")).unwrap();
            std::fs::write(root.join("sub/a"), b"abc").unwrap();
            Stage {
                folder: listed(&root),
                root,
                searcher: Searcher::played(Source::Helper),
                watch: SizesWatch {
                    pace: Pace {
                        refresh: WAIT,
                        retry: WAIT,
                        walk: WAIT,
                    },
                    ..Default::default()
                },
                ctx: egui::Context::default(),
            }
        }

        /// One frame; when the next one is due.
        fn frame(&mut self, shown: bool, focused: bool) -> Duration {
            let input = egui::RawInput {
                focused,
                ..Default::default()
            };
            let mut out = self.ctx.clone().run_ui(input, |ui| {
                let (folder, searcher) = (&mut self.folder, &self.searcher);
                let ctx = ui.ctx().clone();
                self.watch
                    .step(folder, searcher, shown, &ctx, Instant::now());
            });
            out.textures_delta.clear();
            out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
        }

        /// Draws frames until the folder's total is `total`.
        fn until(&mut self, total: u64, shown: bool, focused: bool) {
            let t = Instant::now();
            while self.folder.totals().map(|t| t.total) != Some(total) {
                assert!(t.elapsed() < Duration::from_secs(20), "not {total}");
                self.frame(shown, focused);
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        /// Whether the sizes are still asked for, frame or no frame.
        fn asks(&mut self, shown: bool, focused: bool) -> bool {
            // Asked for meanwhile, or told that the window is not used.
            for _ in 0..3 {
                self.frame(shown, focused);
                std::thread::sleep(WAIT * 3);
            }
            self.frame(shown, focused);
            self.watch.ask.is_some()
        }
    }

    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)] // Test setup.
    impl Drop for Stage {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    fn listed(root: &std::path::Path) -> FolderModel {
        let lister = Arc::from(crowbar_fs_engine::default_lister());
        let mut folder = FolderModel::open(root.into(), Default::default(), lister, || {});
        let sorter = crate::sort::SortWorker::spawn(|| {}).unwrap();
        let t = Instant::now();
        while !folder.is_settled() {
            assert!(t.elapsed() < Duration::from_secs(20), "not listed");
            folder.poll();
            if let Some(request) = folder.take_sort_request(Instant::now()) {
                sorter.request(request);
            }
            sorter.try_results().for_each(|r| folder.apply_sort(r));
            std::thread::sleep(Duration::from_millis(1));
        }
        folder
    }

    /// The wait between two asks.
    #[cfg(unix)]
    const WAIT: Duration = Duration::from_millis(5);

    #[test]
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn sizes_that_stay_the_same_draw_no_frame() {
        use std::sync::atomic::AtomicU32;
        let mut s = Stage::new("sizes-same");
        s.until(3, true, true);
        for _ in 0..3 {
            s.frame(true, true);
        }
        let frames: Arc<AtomicU32> = crate::asking::tests::count_frames(&s.ctx);
        std::thread::sleep(WAIT * 40);
        assert!(s.watch.ask.is_some(), "asked all the while");
        assert_eq!(frames.load(Ordering::Relaxed), 0);
        assert_eq!(s.frame(true, true), Duration::MAX, "no frame is due");
        // A change deep inside shows, by a frame of its own.
        std::fs::write(s.root.join("sub/b"), b"de").unwrap();
        let t = Instant::now();
        while frames.load(Ordering::Relaxed) == 0 {
            assert!(t.elapsed() < Duration::from_secs(20), "not told");
            std::thread::sleep(Duration::from_millis(1));
        }
        s.frame(true, true);
        assert_eq!(s.folder.totals().map(|t| t.total), Some(5));
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn a_hidden_folder_is_asked_about_once() {
        let mut s = Stage::new("sizes-hidden");
        s.until(3, false, true); // ready when it is shown
        assert!(!s.asks(false, true));
        // Changed while hidden: still not asked, and no frame is due.
        s.folder = listed(&s.root);
        assert!(!s.asks(false, true));
        assert_eq!(s.frame(false, true), Duration::MAX);
        // Shown: asked again, and it goes on.
        std::fs::write(s.root.join("sub/b"), b"de").unwrap();
        s.until(5, true, true);
        assert!(s.asks(true, true));
        // Hidden again: it ends.
        assert!(!s.asks(false, true));
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn an_unused_window_asks_for_the_first_sizes_only() {
        let mut s = Stage::new("sizes-behind");
        s.until(3, true, false); // the first sizes still come
        assert!(!s.asks(true, false));
        assert_eq!(s.frame(true, false), Duration::MAX);
        // Its listing changed: a new subfolder has no size otherwise.
        std::fs::create_dir(s.root.join("new")).unwrap();
        std::fs::write(s.root.join("new/c"), b"fghi").unwrap();
        s.folder = listed(&s.root);
        s.until(7, true, false);
        assert!(!s.asks(true, false));
        // Used again: they come, and go on.
        std::fs::write(s.root.join("new/d"), b"j").unwrap();
        s.until(8, true, true);
        assert!(s.asks(true, true));
        // Left alone while it rests: it ends by itself.
        assert!(!s.asks(true, false));
    }

    #[test]
    #[cfg(unix)]
    fn a_folder_left_while_it_is_asked_about_holds_nothing_up() {
        let mut s = Stage::new("sizes-left");
        let other = Stage::new("sizes-left-for");
        s.until(3, true, true);
        s.folder = listed(&other.root);
        s.until(3, true, true);
        assert!(s.asks(true, true));
    }
}
