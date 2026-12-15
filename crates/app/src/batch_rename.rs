//! Batch rename: the window's state, and a worker thread ("crowbar-rename")
//! that works out the preview and does the renaming, so typing a rule never
//! waits on the disk or on 100,000 names (140 ms there).
//!
//! The preview follows the rules as they are typed: each change sends the
//! compiled rules, the worker skips to the newest, and the window shows the
//! preview of the rules it has. Renaming does only the items whose new name
//! is fine; what it did can be undone from the window.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::rename::{self, Compiled, Done, Item, Preview, Rules, Taken};

enum Job {
    Preview(u64, Arc<Compiled>),
    Apply(Vec<(PathBuf, PathBuf)>),
    Undo(Vec<Done>),
}

enum Answer {
    Preview(u64, Vec<Preview>),
    /// What was renamed, and what failed (the item's path, why).
    Applied(Vec<Done>, Vec<(PathBuf, String)>),
    Undone(Vec<(PathBuf, String)>),
}

/// Where the window is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    Editing,
    Renaming,
    /// Renamed; what can be undone, and what failed.
    Renamed {
        done: Vec<Done>,
        failed: Vec<(PathBuf, String)>,
    },
    Undoing,
    Undone {
        failed: Vec<(PathBuf, String)>,
    },
}

/// What the window asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameAsk {
    Rename,
    Undo,
    Dismiss,
}

pub struct BatchRename {
    pub items: Arc<Vec<Item>>,
    /// The rules as typed.
    pub rules: Rules,
    /// Why Find is not a valid regular expression.
    pub error: Option<String>,
    /// The newest preview the worker sent; `fresh` when it is of `rules`.
    pub preview: Vec<Preview>,
    pub fresh: bool,
    pub stage: Stage,
    sent: Option<Rules>,
    /// What is being undone.
    undoing: Vec<Done>,
    /// The items' paths after the last rename or undo, not yet taken.
    landed: Vec<PathBuf>,
    /// What was done to the disk, for the undo history.
    note: Option<BatchNote>,
    generation: u64,
    jobs: Sender<Job>,
    answers: Receiver<Answer>,
}

/// How many will change, and how many cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub ok: usize,
    pub problems: usize,
}

impl BatchRename {
    /// Opens the window for `items`, in the order shown (the counter's).
    pub fn open(items: Vec<Item>, ctx: &egui::Context) -> std::io::Result<BatchRename> {
        let (jobs, job_rx) = crossbeam_channel::unbounded::<Job>();
        let (answer_tx, answers) = crossbeam_channel::unbounded();
        let repaint = ctx.clone();
        let items = Arc::new(items);
        let worker_items = items.clone();
        thread::Builder::new()
            .name("crowbar-rename".into())
            .spawn(move || work(&worker_items, &job_rx, &answer_tx, &repaint))?;
        let mut batch = BatchRename {
            preview: vec![
                Preview {
                    new: None,
                    problem: None
                };
                items.len()
            ],
            items,
            rules: Rules::default(),
            error: None,
            fresh: false,
            stage: Stage::Editing,
            sent: None,
            undoing: Vec::new(),
            landed: Vec::new(),
            note: None,
            generation: 0,
            jobs,
            answers,
        };
        batch.update();
        Ok(batch)
    }

    /// Sends the rules when they changed; takes answers in.
    pub fn update(&mut self) {
        if self.stage == Stage::Editing && self.sent.as_ref() != Some(&self.rules) {
            self.sent = Some(self.rules.clone());
            match self.rules.compile() {
                Ok(compiled) => {
                    self.error = None;
                    self.generation += 1;
                    self.fresh = false;
                    let _ = self
                        .jobs
                        .send(Job::Preview(self.generation, Arc::new(compiled)));
                }
                Err(e) => self.error = Some(e),
            }
        }
        while let Ok(answer) = self.answers.try_recv() {
            match answer {
                Answer::Preview(generation, preview) => {
                    if generation == self.generation {
                        self.fresh = true;
                    }
                    if generation <= self.generation {
                        self.preview = preview;
                    }
                }
                Answer::Applied(done, failed) => {
                    self.landed = done.iter().map(|d| d.to.clone()).collect();
                    if !done.is_empty() {
                        self.note = Some(BatchNote::Renamed(pairs(&done)));
                    }
                    self.stage = Stage::Renamed { done, failed };
                }
                Answer::Undone(failed) => {
                    self.note = Some(BatchNote::Undone(pairs(&self.undoing)));
                    self.landed = std::mem::take(&mut self.undoing)
                        .into_iter()
                        .filter(|d| !failed.iter().any(|(at, _)| *at == d.to))
                        .map(|d| d.from)
                        .collect();
                    self.stage = Stage::Undone { failed };
                }
            }
        }
    }

    /// What the window did to the disk, once: for the undo history.
    pub fn take_note(&mut self) -> Option<BatchNote> {
        self.note.take()
    }

    /// The items' paths after a rename or undo, once: to select them.
    pub fn take_landed(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.landed)
    }

    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for p in &self.preview {
            if p.ok() {
                c.ok += 1;
            } else if p.problem.is_some() {
                c.problems += 1;
            }
        }
        c
    }

    /// Renaming can start: the preview is of these rules, and something
    /// changes.
    pub fn can_rename(&self) -> bool {
        self.stage == Stage::Editing && self.fresh && self.error.is_none() && self.counts().ok > 0
    }

    /// Acts on `ask`; false when the window should close.
    pub fn ask(&mut self, ask: RenameAsk) -> bool {
        match ask {
            RenameAsk::Rename if self.can_rename() => {
                let renames: Vec<(PathBuf, PathBuf)> = self
                    .items
                    .iter()
                    .zip(&self.preview)
                    .filter(|(_, p)| p.ok())
                    .filter_map(|(item, p)| {
                        let new = p.new.as_deref()?;
                        Some((item.path.clone(), item.path.with_file_name(new)))
                    })
                    .collect();
                self.stage = Stage::Renaming;
                let _ = self.jobs.send(Job::Apply(renames));
                true
            }
            RenameAsk::Undo => {
                if let Stage::Renamed { done, .. } = &self.stage {
                    let done = done.clone();
                    self.undoing = done.clone();
                    self.stage = Stage::Undoing;
                    let _ = self.jobs.send(Job::Undo(done));
                }
                true
            }
            RenameAsk::Rename => true,
            // Stays open while the disk is being changed: what was done
            // must be known.
            RenameAsk::Dismiss => matches!(self.stage, Stage::Renaming | Stage::Undoing),
        }
    }
}

/// What the window did to the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchNote {
    /// Renamed: `(old path, new path)`.
    Renamed(Vec<(PathBuf, PathBuf)>),
    /// Its own Undo took these renames back.
    Undone(Vec<(PathBuf, PathBuf)>),
}

fn pairs(done: &[Done]) -> Vec<(PathBuf, PathBuf)> {
    done.iter()
        .map(|d| (d.from.clone(), d.to.clone()))
        .collect()
}

/// The worker: the newest preview only, renames in order. Ends when the
/// window goes (its sender drops).
fn work(items: &[Item], jobs: &Receiver<Job>, answers: &Sender<Answer>, repaint: &egui::Context) {
    let taken = Taken::default();
    while let Ok(first) = jobs.recv() {
        let mut batch = vec![first];
        batch.extend(jobs.try_iter());
        let last_preview = batch.iter().rposition(|j| matches!(j, Job::Preview(..)));
        for (i, job) in batch.into_iter().enumerate() {
            let answer = match job {
                Job::Preview(_, _) if Some(i) != last_preview => continue,
                Job::Preview(generation, rules) => {
                    let preview = rename::preview(items, &rules, &|dir, name| taken.has(dir, name));
                    Answer::Preview(generation, preview)
                }
                Job::Apply(renames) => {
                    let mut done = Vec::new();
                    let mut failed = Vec::new();
                    for (result, (from, _)) in rename::apply(&renames).into_iter().zip(&renames) {
                        match result {
                            Ok(d) => done.push(d),
                            Err(e) => failed.push((from.clone(), e.to_string())),
                        }
                    }
                    taken.forget();
                    Answer::Applied(done, failed)
                }
                Job::Undo(done) => {
                    let failed = rename::undo(&done)
                        .into_iter()
                        .zip(&done)
                        .filter_map(|(r, d)| r.err().map(|e| (d.to.clone(), e.to_string())))
                        .collect();
                    taken.forget();
                    Answer::Undone(failed)
                }
            };
            if answers.send(answer).is_err() {
                return;
            }
            repaint.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-batch-{name}-{}", std::process::id()));
        #[allow(clippy::disallowed_methods)] // Test setup.
        {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            for n in ["IMG_1.jpg", "IMG_2.jpg", "notes.txt"] {
                std::fs::write(dir.join(n), n).unwrap();
            }
        }
        dir
    }

    #[allow(clippy::disallowed_methods)] // Test checks.
    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn wait(batch: &mut BatchRename, done: impl Fn(&BatchRename) -> bool) {
        let start = Instant::now();
        while !done(batch) {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(5));
            batch.update();
        }
    }

    #[test]
    fn renames_what_is_fine_and_undoes_it() {
        let dir = scratch("apply");
        let items = ["IMG_1.jpg", "IMG_2.jpg", "notes.txt"]
            .iter()
            .map(|n| Item {
                path: dir.join(n),
                is_dir: false,
            })
            .collect();
        let mut batch = BatchRename::open(items, &egui::Context::default()).unwrap();
        wait(&mut batch, |b| b.fresh);
        assert!(!batch.can_rename(), "no rules, nothing changes");

        // "notes" would become "Trip", which IMG_ items also become: the
        // counter keeps them apart.
        batch.rules.find = "IMG_".into();
        batch.rules.replace = "Trip {n:2} ".into();
        batch.update();
        wait(&mut batch, |b| b.fresh);
        assert_eq!(batch.counts(), Counts { ok: 2, problems: 0 });
        assert_eq!(batch.preview[0].new.as_deref(), Some("Trip 01 1.jpg"));

        // A bad expression stops renaming until fixed.
        batch.rules.regex = true;
        batch.rules.find = "(".into();
        batch.update();
        assert!(batch.error.is_some() && !batch.can_rename());
        batch.rules.find = r"IMG_(\d)".into();
        batch.rules.replace = "photo $1".into();
        batch.update();
        wait(&mut batch, |b| b.fresh);
        assert!(batch.can_rename());

        assert!(batch.ask(RenameAsk::Rename));
        assert!(batch.ask(RenameAsk::Dismiss), "stays open while renaming");
        wait(&mut batch, |b| matches!(b.stage, Stage::Renamed { .. }));
        assert_eq!(names(&dir), ["notes.txt", "photo 1.jpg", "photo 2.jpg"]);
        assert_eq!(
            batch.take_landed(),
            [dir.join("photo 1.jpg"), dir.join("photo 2.jpg")]
        );
        assert!(batch.take_landed().is_empty(), "taken once");

        batch.ask(RenameAsk::Undo);
        wait(&mut batch, |b| matches!(b.stage, Stage::Undone { .. }));
        assert_eq!(batch.stage, Stage::Undone { failed: Vec::new() });
        assert_eq!(names(&dir), ["IMG_1.jpg", "IMG_2.jpg", "notes.txt"]);
        assert_eq!(
            batch.take_landed(),
            [dir.join("IMG_1.jpg"), dir.join("IMG_2.jpg")]
        );
        assert!(!batch.ask(RenameAsk::Dismiss), "closes once done");
        #[allow(clippy::disallowed_methods)] // Test cleanup.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_already_in_the_folder_are_not_used() {
        let dir = scratch("taken");
        let items = vec![Item {
            path: dir.join("IMG_1.jpg"),
            is_dir: false,
        }];
        let mut batch = BatchRename::open(items, &egui::Context::default()).unwrap();
        // IMG_2.jpg is outside the batch.
        batch.rules.find = "1".into();
        batch.rules.replace = "2".into();
        batch.update();
        wait(&mut batch, |b| b.fresh);
        assert_eq!(batch.counts(), Counts { ok: 0, problems: 1 });
        assert!(!batch.can_rename());
        #[allow(clippy::disallowed_methods)] // Test cleanup.
        let _ = std::fs::remove_dir_all(&dir);
    }
}
