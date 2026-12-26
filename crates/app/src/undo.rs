//! Undo and redo of file operations (Ctrl+Z, Ctrl+Y), across every tab: what
//! each operation did, and the operation that takes it back or does it again.
//!
//! An operation is recorded once it ends, from what it reported item by item
//! (so a cancelled or half-failed one is undone as far as it got). Permanent
//! deletes are not recorded: nothing can bring them back.

use crowbar_fs_engine::{BinItem, JobId, Op, OpId};
use std::path::{Path, PathBuf};

/// How many steps back are kept.
const KEEP: usize = 100;

/// One step that can be undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Copies made into `dest`: `(source, copy)`.
    Copy {
        made: Vec<(PathBuf, PathBuf)>,
        dest: PathBuf,
    },
    /// Items moved: `(where it was, where it is)`.
    Move {
        moved: Vec<(PathBuf, PathBuf)>,
    },
    /// Items renamed: `(old path, new path)`.
    Rename {
        renamed: Vec<(PathBuf, PathBuf)>,
    },
    NewFolder {
        path: PathBuf,
    },
    /// A file made empty, or from `template`.
    NewFile {
        path: PathBuf,
        template: Option<PathBuf>,
    },
    /// Items sent to the Recycle Bin: `(where it was, its bin item)`.
    Recycle {
        items: Vec<(PathBuf, BinItem)>,
    },
}

impl Action {
    /// The operation that takes it back. Copies, new folders and files go to the
    /// Recycle Bin, never away for good.
    pub fn undo_op(&self) -> Op {
        let back = |pairs: &[(PathBuf, PathBuf)]| -> Vec<(PathBuf, PathBuf)> {
            pairs.iter().map(|(a, b)| (b.clone(), a.clone())).collect()
        };
        match self {
            Action::Copy { made, .. } => Op::Delete {
                items: made.iter().map(|(_, copy)| copy.clone()).collect(),
                recycle: true,
            },
            Action::Move { moved } => Op::MoveTo { pairs: back(moved) },
            Action::Rename { renamed } => Op::Renames {
                pairs: back(renamed),
            },
            Action::NewFolder { path } | Action::NewFile { path, .. } => Op::Delete {
                items: vec![path.clone()],
                recycle: true,
            },
            Action::Recycle { items } => Op::Restore {
                items: items
                    .iter()
                    .map(|(was, bin)| (bin.clone(), was.clone()))
                    .collect(),
            },
        }
    }

    /// The operation that does it again.
    pub fn redo_op(&self) -> Op {
        match self {
            Action::Copy { made, dest } => Op::Copy {
                sources: made.iter().map(|(source, _)| source.clone()).collect(),
                dest: dest.clone(),
            },
            Action::Move { moved } => Op::MoveTo {
                pairs: moved.clone(),
            },
            Action::Rename { renamed } => Op::Renames {
                pairs: renamed.clone(),
            },
            Action::NewFile { path, template } => Op::NewFile {
                parent: path.parent().map(Path::to_path_buf).unwrap_or_default(),
                name: path.file_name().map(ToOwned::to_owned).unwrap_or_default(),
                template: template.clone(),
            },
            Action::NewFolder { path } => Op::NewFolder {
                parent: path.parent().map(Path::to_path_buf).unwrap_or_default(),
                name: path.file_name().map(ToOwned::to_owned).unwrap_or_default(),
            },
            Action::Recycle { items } => Op::Delete {
                items: items.iter().map(|(was, _)| was.clone()).collect(),
                recycle: true,
            },
        }
    }

    /// "copy", "rename"...: for "Undo copy".
    pub fn verb(&self) -> &'static str {
        match self {
            Action::Copy { .. } => "copy",
            Action::Move { .. } => "move",
            Action::Rename { .. } => "rename",
            Action::NewFolder { .. } => "new folder",
            Action::NewFile { .. } => "new file",
            Action::Recycle { .. } => "delete",
        }
    }

    /// What it was done to: “name”, or "3 items".
    pub fn what(&self) -> String {
        let names: Vec<&Path> = match self {
            Action::Copy { made, .. } => made.iter().map(|(_, to)| to.as_path()).collect(),
            Action::Move { moved: pairs } | Action::Rename { renamed: pairs } => {
                pairs.iter().map(|(from, _)| from.as_path()).collect()
            }
            Action::NewFolder { path } | Action::NewFile { path, .. } => vec![path.as_path()],
            Action::Recycle { items } => items.iter().map(|(was, _)| was.as_path()).collect(),
        };
        match names.as_slice() {
            [one] => {
                let name = one.file_name().unwrap_or(one.as_os_str());
                format!("\u{201C}{}\u{201D}", name.to_string_lossy())
            }
            many => format!("{} items", many.len()),
        }
    }

    /// "rename of “a.txt”": for the palette and messages.
    pub fn describe(&self) -> String {
        format!("{} of {}", self.verb(), self.what())
    }
}

/// What kind of step an operation makes, if it can be undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Copy,
    Move,
    Rename,
    NewFolder,
    NewFile,
    Recycle,
}

/// What an operation's step is, and where its copies go (for a new file,
/// the template it is made from, or empty).
#[derive(Debug, Clone)]
pub struct Plan {
    kind: Kind,
    dest: PathBuf,
}

impl Plan {
    /// None for what cannot be undone (opening, permanent deletes).
    pub fn of(op: &Op) -> Option<Plan> {
        let (kind, dest) = match op {
            Op::Copy { dest, .. } => (Kind::Copy, dest.clone()),
            Op::Move { .. } | Op::MoveTo { .. } => (Kind::Move, PathBuf::new()),
            Op::Rename { .. } | Op::Renames { .. } => (Kind::Rename, PathBuf::new()),
            Op::NewFolder { .. } => (Kind::NewFolder, PathBuf::new()),
            Op::NewFile { template, .. } => (Kind::NewFile, template.clone().unwrap_or_default()),
            Op::Delete { recycle: true, .. } => (Kind::Recycle, PathBuf::new()),
            Op::Delete { recycle: false, .. }
            | Op::Open { .. }
            | Op::Restore { .. }
            | Op::PutBack { .. }
            | Op::EmptyTrash { .. }
            | Op::OpenWith { .. }
            | Op::Terminal { .. }
            | Op::Run { .. } => return None,
        };
        Some(Plan { kind, dest })
    }

    /// A copy queue job.
    pub fn job(moving: bool, dest: &Path) -> Plan {
        Plan {
            kind: if moving { Kind::Move } else { Kind::Copy },
            dest: dest.to_path_buf(),
        }
    }
}

/// Why an operation runs.
#[derive(Debug, Clone)]
pub enum Origin {
    /// The user asked for it: once done, it can be undone, and what was
    /// undone before can no longer be redone.
    New(Plan),
    /// It takes `Action` back: once done, the action can be redone.
    Undo(Action),
    /// It does an undone step again: once done, it can be undone again.
    Redo(Plan),
}

/// A running operation: one of the file operations, or a copy queue job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    Op(OpId),
    Job(JobId),
}

/// How an operation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Done,
    /// The user stopped it.
    Cancelled,
    /// With an error; perhaps after doing a part.
    Failed,
}

impl Ended {
    pub fn of(result: &std::io::Result<()>) -> Ended {
        match result {
            Ok(()) => Ended::Done,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ended::Cancelled,
            Err(_) => Ended::Failed,
        }
    }
}

/// One item an operation changed.
#[derive(Debug, Clone)]
enum Change {
    Made { from: Option<PathBuf>, to: PathBuf },
    Recycled { from: PathBuf, bin: BinItem },
}

#[derive(Debug)]
struct Pending {
    track: Track,
    origin: Origin,
    changes: Vec<Change>,
}

#[derive(Debug, Default)]
pub struct History {
    undo: Vec<Action>,
    redo: Vec<Action>,
    pending: Vec<Pending>,
    /// The step whose undo failed last: failing again drops it.
    failed: Option<Action>,
}

impl History {
    /// Watches an operation that started.
    pub fn track(&mut self, track: Track, origin: Origin) {
        self.pending.push(Pending {
            track,
            origin,
            changes: Vec::new(),
        });
    }

    /// The operation made, moved or renamed an item (`from`: what it was).
    pub fn made(&mut self, track: Track, from: Option<PathBuf>, to: PathBuf) {
        if let Some(p) = self.pending.iter_mut().find(|p| p.track == track) {
            p.changes.push(Change::Made { from, to });
        }
    }

    /// The operation sent `from` to the Recycle Bin.
    pub fn recycled(&mut self, track: Track, from: PathBuf, bin: BinItem) {
        if let Some(p) = self.pending.iter_mut().find(|p| p.track == track) {
            p.changes.push(Change::Recycled { from, bin });
        }
    }

    /// The operation ended. Records what it did; for an undo or a redo, says
    /// what it took back or did again.
    pub fn finished(&mut self, track: Track, ended: Ended) -> Option<String> {
        let at = self.pending.iter().position(|p| p.track == track)?;
        let Pending {
            origin, changes, ..
        } = self.pending.remove(at);
        match origin {
            Origin::New(plan) => {
                if let Some(action) = action(&plan, changes) {
                    self.redo.clear();
                    self.push_undo(action);
                }
                None
            }
            Origin::Redo(plan) => {
                let action = action(&plan, changes)?;
                let note = format!("Redone: {}", action.describe());
                self.push_undo(action);
                Some(note)
            }
            // Something came back: it can be done again. Nothing at all
            // (cancelled, or it failed outright): it is still to undo, but
            // one that keeps failing must not stand before the older ones.
            Origin::Undo(action) => {
                if ended == Ended::Done || !changes.is_empty() {
                    let note = format!("Undone: {}", action.describe());
                    self.redo.push(action);
                    Some(note)
                } else if ended == Ended::Failed && self.failed.as_ref() == Some(&action) {
                    self.failed = None;
                    Some(format!(
                        "Skipped: the {} cannot be undone",
                        action.describe()
                    ))
                } else {
                    if ended == Ended::Failed {
                        self.failed = Some(action.clone());
                    }
                    self.push_undo(action);
                    None
                }
            }
        }
    }

    /// A step done outside the operations (the batch rename window's own).
    pub fn record(&mut self, action: Action) {
        self.redo.clear();
        self.push_undo(action);
    }

    /// The batch rename window undid `action` itself: it is no longer to
    /// undo.
    pub fn forget(&mut self, action: &Action) {
        if let Some(at) = self.undo.iter().rposition(|a| a == action) {
            self.undo.remove(at);
        }
    }

    pub fn next_undo(&self) -> Option<&Action> {
        self.undo.last()
    }

    pub fn next_redo(&self) -> Option<&Action> {
        self.redo.last()
    }

    pub fn take_undo(&mut self) -> Option<Action> {
        self.undo.pop()
    }

    pub fn take_redo(&mut self) -> Option<Action> {
        self.redo.pop()
    }

    fn push_undo(&mut self, action: Action) {
        if self.undo.len() == KEEP {
            self.undo.remove(0);
        }
        self.undo.push(action);
    }
}

/// The step an operation of `plan` made, from what it reported.
fn action(plan: &Plan, changes: Vec<Change>) -> Option<Action> {
    let mut pairs = Vec::new();
    let mut made = Vec::new();
    let mut recycled = Vec::new();
    for change in changes {
        match change {
            Change::Made {
                from: Some(from),
                to,
            } => pairs.push((from, to)),
            Change::Made { from: None, to } => made.push(to),
            Change::Recycled { from, bin } => recycled.push((from, bin)),
        }
    }
    let some = |pairs: Vec<(PathBuf, PathBuf)>| (!pairs.is_empty()).then_some(pairs);
    match plan.kind {
        Kind::Copy => some(pairs).map(|made| Action::Copy {
            made,
            dest: plan.dest.clone(),
        }),
        Kind::Move => some(pairs).map(|moved| Action::Move { moved }),
        Kind::Rename => some(pairs).map(|renamed| Action::Rename { renamed }),
        Kind::NewFolder => made
            .into_iter()
            .next()
            .map(|path| Action::NewFolder { path }),
        Kind::NewFile => made.into_iter().next().map(|path| Action::NewFile {
            path,
            template: (!plan.dest.as_os_str().is_empty()).then(|| plan.dest.clone()),
        }),
        Kind::Recycle => (!recycled.is_empty()).then_some(Action::Recycle { items: recycled }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn rename(history: &mut History, id: OpId, from: &str, to: &str) {
        let op = Op::Rename {
            item: p(from),
            new_name: p(to).file_name().unwrap().to_owned(),
        };
        history.track(Track::Op(id), Origin::New(Plan::of(&op).unwrap()));
        history.made(Track::Op(id), Some(p(from)), p(to));
        history.finished(Track::Op(id), Ended::Done);
    }

    #[test]
    fn undo_then_redo_then_a_new_step_drops_the_redo() {
        let mut h = History::default();
        rename(&mut h, 1, "C:/a/x.txt", "C:/a/y.txt");
        let step = h.next_undo().unwrap().clone();
        assert_eq!(step.describe(), "rename of \u{201C}x.txt\u{201D}");
        assert_eq!(
            step.undo_op(),
            Op::Renames {
                pairs: vec![(p("C:/a/y.txt"), p("C:/a/x.txt"))]
            }
        );

        // Undo: once it ran, it can be redone.
        let undo = h.take_undo().unwrap();
        h.track(Track::Op(2), Origin::Undo(undo));
        assert!(h.next_undo().is_none() && h.next_redo().is_none());
        h.made(Track::Op(2), Some(p("C:/a/y.txt")), p("C:/a/x.txt"));
        let note = h.finished(Track::Op(2), Ended::Done);
        assert_eq!(
            note.as_deref(),
            Some("Undone: rename of \u{201C}x.txt\u{201D}")
        );
        assert_eq!(h.next_redo(), Some(&step));

        // Redo: undoable again, from what the redo did.
        let redo = h.take_redo().unwrap();
        let op = redo.redo_op();
        h.track(Track::Op(3), Origin::Redo(Plan::of(&op).unwrap()));
        h.made(Track::Op(3), Some(p("C:/a/x.txt")), p("C:/a/y.txt"));
        let note = h.finished(Track::Op(3), Ended::Done);
        assert_eq!(
            note.as_deref(),
            Some("Redone: rename of \u{201C}x.txt\u{201D}")
        );
        assert_eq!(h.next_undo(), Some(&step));

        // Undo again, then something new: nothing left to redo.
        let undo = h.take_undo().unwrap();
        h.track(Track::Op(4), Origin::Undo(undo));
        h.finished(Track::Op(4), Ended::Done);
        assert!(h.next_redo().is_some());
        rename(&mut h, 5, "C:/a/z.txt", "C:/a/w.txt");
        assert!(h.next_redo().is_none());
    }

    #[test]
    fn an_undo_that_did_nothing_stays_to_undo() {
        let mut h = History::default();
        rename(&mut h, 1, "C:/a/x.txt", "C:/a/y.txt");
        let undo = h.take_undo().unwrap();
        h.track(Track::Op(2), Origin::Undo(undo));
        assert_eq!(h.finished(Track::Op(2), Ended::Cancelled), None);
        assert!(h.next_undo().is_some());
        assert!(h.next_redo().is_none());
    }

    #[test]
    fn an_undo_that_keeps_failing_lets_the_older_ones_through() {
        let mut h = History::default();
        rename(&mut h, 1, "C:/a/x.txt", "C:/a/y.txt");
        rename(&mut h, 2, "C:/a/1.txt", "C:/a/2.txt");
        let older = h.undo[0].clone();
        // Once may be a disk not plugged in: it can be tried again.
        for (id, ended, left) in [
            (3, Ended::Failed, 2),
            (4, Ended::Cancelled, 2),
            (5, Ended::Failed, 1),
        ] {
            let undo = h.take_undo().unwrap();
            h.track(Track::Op(id), Origin::Undo(undo));
            let note = h.finished(Track::Op(id), ended);
            assert_eq!(note.is_some(), left == 1);
            assert_eq!(h.undo.len(), left);
        }
        assert_eq!(h.next_undo(), Some(&older));
        assert!(h.next_redo().is_none());
    }

    #[test]
    fn copies_and_new_folders_go_to_the_bin_and_come_back() {
        let mut h = History::default();
        let copy = Op::Copy {
            sources: vec![p("C:/src/a"), p("C:/src/b")],
            dest: p("C:/dst"),
        };
        h.track(Track::Job(7), Origin::New(Plan::of(&copy).unwrap()));
        h.made(Track::Job(7), Some(p("C:/src/a")), p("C:/dst/a"));
        // "b" failed: only "a" was made.
        h.finished(Track::Job(7), Ended::Failed);
        let step = h.next_undo().unwrap();
        assert_eq!(step.what(), "\u{201C}a\u{201D}");
        assert_eq!(
            step.undo_op(),
            Op::Delete {
                items: vec![p("C:/dst/a")],
                recycle: true
            }
        );
        assert_eq!(
            step.redo_op(),
            Op::Copy {
                sources: vec![p("C:/src/a")],
                dest: p("C:/dst")
            }
        );

        let folder = Op::NewFolder {
            parent: p("C:/dst"),
            name: "New folder".into(),
        };
        h.track(Track::Op(8), Origin::New(Plan::of(&folder).unwrap()));
        h.made(Track::Op(8), None, p("C:/dst/New folder (2)"));
        h.finished(Track::Op(8), Ended::Done);
        let step = h.next_undo().unwrap();
        assert_eq!(step.verb(), "new folder");
        assert_eq!(
            step.redo_op(),
            Op::NewFolder {
                parent: p("C:/dst"),
                name: "New folder (2)".into()
            }
        );
    }

    #[test]
    fn a_new_file_goes_to_the_bin_and_comes_back_from_its_template() {
        for template in [None, Some(p("C:/t/letter.odt"))] {
            let mut h = History::default();
            let op = Op::NewFile {
                parent: p("C:/dst"),
                name: "letter.odt".into(),
                template,
            };
            h.track(Track::Op(1), Origin::New(Plan::of(&op).unwrap()));
            h.made(Track::Op(1), None, p("C:/dst/letter.odt"));
            h.finished(Track::Op(1), Ended::Done);
            let step = h.next_undo().unwrap();
            assert_eq!(step.redo_op(), op);
            assert_eq!(
                step.undo_op(),
                Op::Delete {
                    items: vec![p("C:/dst/letter.odt")],
                    recycle: true
                }
            );
        }
    }

    #[test]
    fn moves_go_back_to_their_old_names() {
        let mut h = History::default();
        let op = Op::Move {
            sources: vec![p("C:/a/one.txt")],
            dest: p("C:/b"),
        };
        h.track(Track::Op(1), Origin::New(Plan::of(&op).unwrap()));
        h.made(Track::Op(1), Some(p("C:/a/one.txt")), p("C:/b/one (2).txt"));
        h.finished(Track::Op(1), Ended::Done);
        assert_eq!(
            h.next_undo().unwrap().undo_op(),
            Op::MoveTo {
                pairs: vec![(p("C:/b/one (2).txt"), p("C:/a/one.txt"))]
            }
        );
    }

    #[test]
    fn permanent_deletes_and_empty_steps_are_not_kept() {
        let gone = Op::Delete {
            items: vec![p("C:/a")],
            recycle: false,
        };
        assert!(Plan::of(&gone).is_none());
        let mut h = History::default();
        let op = Op::Copy {
            sources: vec![p("C:/a")],
            dest: p("C:/b"),
        };
        h.track(Track::Op(1), Origin::New(Plan::of(&op).unwrap()));
        h.finished(Track::Op(1), Ended::Failed);
        assert!(h.next_undo().is_none());
    }

    #[test]
    fn the_batch_window_undoing_itself_forgets_the_step() {
        let mut h = History::default();
        let batch = Action::Rename {
            renamed: vec![
                (p("C:/a/1.jpg"), p("C:/a/x1.jpg")),
                (p("C:/a/2.jpg"), p("C:/a/x2.jpg")),
            ],
        };
        h.record(batch.clone());
        assert_eq!(h.next_undo().unwrap().what(), "2 items");
        h.forget(&batch);
        assert!(h.next_undo().is_none());
    }

    #[test]
    fn only_the_newest_steps_are_kept() {
        let mut h = History::default();
        for i in 0..KEEP as u64 + 5 {
            h.record(Action::NewFolder {
                path: p(&format!("C:/f{i}")),
            });
        }
        assert_eq!(h.undo.len(), KEEP);
        assert_eq!(h.undo[0], Action::NewFolder { path: p("C:/f5") });
    }
}
