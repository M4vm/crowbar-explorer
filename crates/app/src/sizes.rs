//! Folder sizes for the open folder, from the index.
//!
//! The index (the helper, or this process when elevated) keeps every folder's
//! total current. [`SizesWatch`] asks for the open folder's subfolders once
//! its listing is done, and again every [`REFRESH`] while it stays open, so a
//! download or a delete deep inside shows up within seconds. Each answer
//! takes a few milliseconds of the helper's time (one pass over the volume's
//! folders) and nothing of the UI thread's: asking, and comparing the answer
//! with the last one, run on threads of their own, and the folder model is
//! updated only when something changed (29,000 folders take the UI thread
//! about 6 ms to update: docs/BENCHMARKS.md).

use crate::folder::FolderModel;
use crate::search::{Searcher, Source};
use crossbeam_channel::Receiver;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the open folder's sizes are asked for again.
pub const REFRESH: Duration = Duration::from_secs(2);
/// How long to wait after an error (folder not indexed, drive still loading).
const RETRY: Duration = Duration::from_secs(3);

/// A folder's total and its subfolders' totals, by name, and the
/// subfolders that hold a project (see [`crowbar_index::Badge`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSizes {
    pub total: u64,
    pub folders: HashMap<OsString, u64>,
    pub badges: HashMap<OsString, crowbar_index::Badge>,
}

impl FolderSizes {
    /// The total of subfolder `name`; 0 if the index does not know it (yet).
    pub fn of(&self, name: &OsStr) -> u64 {
        self.folders.get(name).copied().unwrap_or(0)
    }
}

/// What came back, already compared with the last answer.
enum Answer {
    Same,
    New(FolderSizes),
    Failed,
}

struct Ask {
    model: u64,
    path: PathBuf,
    answer: Receiver<Answer>,
}

/// Keeps the open folder's sizes current.
#[derive(Default)]
pub struct SizesWatch {
    ask: Option<Ask>,
    /// The model the last answer was for, and when to ask again.
    next: Option<(u64, Instant)>,
    /// The last sizes, for the folder they belong to: a refreshed listing of
    /// the same folder shows them at once, before its own answer.
    last: Option<(PathBuf, Arc<FolderSizes>)>,
    /// How long the last answer took to arrive, for the benchmark line.
    took: Option<Duration>,
    asked_at: Option<Instant>,
}

impl SizesWatch {
    /// Call once per frame with the shown folder.
    pub fn step(
        &mut self,
        folder: &mut FolderModel,
        searcher: &Searcher,
        ctx: &egui::Context,
        now: Instant,
    ) {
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
                    let wait = match (result, ask) {
                        (Answer::Same, Some(ask)) if ask.model == folder.id() => REFRESH,
                        (Answer::New(sizes), Some(ask)) if ask.model == folder.id() => {
                            folder.set_folder_sizes(&sizes);
                            self.last = Some((ask.path, Arc::new(sizes)));
                            REFRESH
                        }
                        (Answer::Failed, _) => RETRY,
                        _ => Duration::ZERO, // for a folder we left
                    };
                    self.next = Some((folder.id(), now + wait));
                }
                Err(crossbeam_channel::TryRecvError::Empty) => return,
                Err(crossbeam_channel::TryRecvError::Disconnected) => self.ask = None,
            }
        }
        if !matches!(searcher.source(), Source::Helper | Source::InProcess) {
            return;
        }
        let due = match self.next {
            Some((model, at)) if model == folder.id() => at,
            _ => now,
        };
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
        let sizes = searcher.folder_sizes(&path, || {});
        let (reply, answer) = crossbeam_channel::bounded(1);
        let notify = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("crowbar-sizes-compare".into())
            .spawn(move || {
                let answer = match sizes.recv() {
                    Ok(Ok(s)) if previous.as_deref() == Some(&s) => Answer::Same,
                    Ok(Ok(s)) => Answer::New(s),
                    _ => Answer::Failed,
                };
                let _ = reply.send(answer);
                notify.request_repaint();
            });
        if spawned.is_err() {
            self.next = Some((folder.id(), now + RETRY));
            return;
        }
        self.asked_at = Some(now);
        self.ask = Some(Ask {
            model: folder.id(),
            answer,
            path,
        });
    }

    /// How long the last answer took, from asking to arriving.
    pub fn took(&self) -> Option<Duration> {
        self.took
    }
}
