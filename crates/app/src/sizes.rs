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
//! folders) and nothing of the UI thread's: asking, and comparing the answer
//! with the last one, run on threads of their own, and the folder model is
//! updated only when something changed (29,000 folders take the UI thread
//! about 6 ms to update: docs/BENCHMARKS.md).
//!
//! A walk costs disk reads, so it is done for the panes on screen only, stops
//! when its folder is left, and is repeated so that it takes at most a
//! twentieth of the time ([`walk_again`]), and only while the window is used.

use crate::folder::FolderModel;
use crate::search::{Searcher, Source};
use crossbeam_channel::Receiver;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the open folder's sizes are asked for again.
pub const REFRESH: Duration = Duration::from_secs(2);
/// How long to wait after an error (folder not indexed, drive still loading).
const RETRY: Duration = Duration::from_secs(3);
/// The least time between two walks of a folder.
const WALK_REFRESH: Duration = Duration::from_secs(10);

/// How long to leave a folder alone after a walk that took `took`.
fn walk_again(took: Duration) -> Duration {
    (took * 20).max(WALK_REFRESH)
}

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

/// What came back, already compared with the last answer.
enum Answer {
    /// As before; whether it was walked for.
    Same(bool),
    New(FolderSizes),
    Failed,
}

struct Ask {
    model: u64,
    path: PathBuf,
    answer: Receiver<Answer>,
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
    /// How long the last answer took to arrive, for the benchmark line.
    took: Option<Duration>,
    asked_at: Option<Instant>,
    /// The last answer was walked for.
    walked: bool,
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
        // A walk may answer here: not worth it for a folder off screen.
        let walks = source.may_walk();
        if walks {
            let left = |ask: &Ask| !shown || folder.is_results() || ask.path != folder.path();
            if self.ask.as_ref().is_some_and(left) {
                self.ask = None;
            }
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
            match ask.answer.try_recv() {
                Ok(result) => {
                    let ask = self.ask.take();
                    self.took = self.asked_at.map(|at| now - at);
                    self.walked = match &result {
                        Answer::Same(walked) => *walked,
                        Answer::New(sizes) => sizes.walked,
                        Answer::Failed => walks,
                    };
                    let (again, retry) = if self.walked {
                        (walk_again(self.took.unwrap_or_default()), WALK_REFRESH)
                    } else {
                        (REFRESH, RETRY)
                    };
                    // A walk answers for its folder, listed again or not.
                    let ours = |ask: &Ask| {
                        ask.model == folder.id() || (walks && ask.path == folder.path())
                    };
                    let wait = match (result, ask) {
                        (Answer::Same(_), Some(ask)) if ours(&ask) => again,
                        (Answer::New(sizes), Some(ask)) if ours(&ask) => {
                            folder.set_folder_sizes(&sizes);
                            self.last = Some((ask.path.clone(), Arc::new(sizes)));
                            again
                        }
                        (Answer::Failed, _) => retry,
                        _ => Duration::ZERO, // for a folder we left
                    };
                    self.next = Some((folder.id(), folder.path().to_path_buf(), now + wait));
                }
                Err(crossbeam_channel::TryRecvError::Empty) => return,
                Err(crossbeam_channel::TryRecvError::Disconnected) => self.ask = None,
            }
        }
        if !walks && !matches!(source, Source::Helper | Source::InProcess) {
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
        let idle = if shown {
            let same = walks || last.is_some_and(|(model, _, _)| *model == folder.id());
            same && folder.totals().is_some() && !ctx.input(|i| i.focused)
        } else {
            walks || last.is_some_and(|(_, path, _)| path == folder.path())
        };
        if idle {
            return;
        }
        if now < due {
            ctx.request_repaint_after(due - now);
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
        let sizes = searcher.folder_sizes(&path, &stop, || {});
        let (reply, answer) = crossbeam_channel::bounded(1);
        let notify = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("crowbar-sizes-compare".into())
            .spawn(move || {
                let answer = match sizes.recv() {
                    Ok(Ok(s)) if previous.as_deref() == Some(&s) => Answer::Same(s.walked),
                    Ok(Ok(s)) => Answer::New(s),
                    _ => Answer::Failed,
                };
                let _ = reply.send(answer);
                notify.request_repaint();
            });
        if spawned.is_err() {
            self.next = Some((folder.id(), path, now + RETRY));
            return;
        }
        self.asked_at = Some(now);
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
        assert_eq!(walk_again(Duration::from_millis(5)), WALK_REFRESH);
        assert_eq!(walk_again(Duration::from_secs(6)), Duration::from_secs(120));
    }

    /// A folder with one subfolder in a window, its time and focus played.
    /// The source is one that is asked again and again (as on Windows); here
    /// it answers by walking.
    #[cfg(unix)]
    struct Stage {
        root: PathBuf,
        folder: FolderModel,
        searcher: Searcher,
        watch: SizesWatch,
        ctx: egui::Context,
        now: Instant,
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
                watch: SizesWatch::default(),
                ctx: egui::Context::default(),
                now: Instant::now(),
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
                self.watch.step(folder, searcher, shown, &ctx, self.now);
            });
            out.textures_delta.clear();
            out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
        }

        /// Whether the sizes are asked for in a frame `later`; the answer is
        /// taken before this returns.
        fn asks(&mut self, later: Duration, shown: bool, focused: bool) -> bool {
            self.now += later;
            self.frame(shown, focused);
            let Some(ask) = &self.watch.ask else {
                return false;
            };
            let t = Instant::now();
            while ask.answer.is_empty() {
                assert!(t.elapsed() < Duration::from_secs(20), "no answer");
                std::thread::sleep(Duration::from_millis(1));
            }
            self.frame(shown, focused);
            assert!(self.watch.ask.is_none());
            true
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

    /// Longer than any wait between two asks.
    #[cfg(unix)]
    const LATER: Duration = Duration::from_secs(60);

    #[test]
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn a_hidden_folder_is_asked_about_once() {
        let mut s = Stage::new("sizes-hidden");
        assert!(s.asks(LATER, false, true), "ready when it is shown");
        assert_eq!(s.folder.totals().map(|t| t.total), Some(3));
        assert!(!s.asks(LATER, false, true));
        // Changed while hidden: still not asked, and no frame is due.
        s.folder = listed(&s.root);
        assert!(!s.asks(LATER, false, true));
        assert_eq!(s.frame(false, true), Duration::MAX);
        // Shown: what is due is asked at once, and goes on.
        std::fs::write(s.root.join("sub/b"), b"de").unwrap();
        assert!(s.asks(Duration::ZERO, true, true));
        assert_eq!(s.folder.totals().map(|t| t.total), Some(5));
        assert!(!s.asks(Duration::ZERO, true, true), "not due yet");
        assert!(s.asks(LATER, true, true));
    }

    #[test]
    #[cfg(unix)]
    fn an_unused_window_asks_for_the_first_sizes_only() {
        let mut s = Stage::new("sizes-behind");
        assert!(s.asks(LATER, true, false), "the first sizes still come");
        assert!(s.folder.totals().is_some());
        assert!(!s.asks(LATER, true, false));
        assert_eq!(s.frame(true, false), Duration::MAX);
        // Its listing changed: a new subfolder has no size otherwise.
        s.folder = listed(&s.root);
        assert!(s.asks(Duration::ZERO, true, false));
        assert!(!s.asks(LATER, true, false));
        // Used again: at once.
        assert!(s.asks(Duration::ZERO, true, true));
        assert!(s.frame(true, true) < Duration::MAX, "and again later");
    }
}
