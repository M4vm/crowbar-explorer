//! "Who's using it?": the programs holding the chosen files, looked up and
//! acted on off the UI thread.
//!
//! Each lookup or action runs on a short-lived thread ("crowbar-locks") and
//! answers over a channel; only the newest lookup's answer is kept, and an
//! older lookup (or any, once the window closes) stops after its current
//! batch: a big folder can take minutes under C:\Windows. After
//! "Close", the list is looked up again a few times while the program
//! closes (it may ask to save first).

use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::locks::{self, Found, Locker};

/// Looked up again after "Close": a program asking to save takes a while.
const AFTER_CLOSE: [Duration; 5] = [
    Duration::from_millis(1_500),
    Duration::from_secs(4),
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// What the window asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum LocksAsk {
    Refresh,
    Show(Locker),
    Close(Locker),
    /// Ask before ending.
    ConfirmEnd(Locker),
    End(Locker),
    KeepRunning,
    Dismiss,
}

enum Answer {
    /// Items checked so far, of how many.
    Progress(u64, usize, usize),
    Found(u64, Result<Found, String>),
    Did(Result<String, String>),
    /// "End task" is done: what became of the program.
    Ended(Result<String, String>),
}

pub struct Locks {
    pub paths: Vec<PathBuf>,
    /// The newest lookup's answer.
    pub found: Option<Result<Found, String>>,
    pub looking: bool,
    /// Checked so far, of how many, while looking.
    pub progress: Option<(usize, usize)>,
    /// The program "End task" waits to be confirmed for (id, start time).
    pub confirm_end: Option<(u32, u64)>,
    /// What the last action did, or why it failed.
    pub note: Option<Result<String, String>>,
    generation: u64,
    /// Set to stop the running lookup.
    stop: Arc<AtomicBool>,
    rechecks: Vec<Instant>,
    tx: Sender<Answer>,
    rx: Receiver<Answer>,
    repaint: egui::Context,
}

impl Locks {
    /// Opens the window for `paths` and starts looking.
    pub fn open(paths: Vec<PathBuf>, ctx: &egui::Context) -> Locks {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut locks = Locks {
            paths,
            found: None,
            looking: false,
            progress: None,
            confirm_end: None,
            note: None,
            generation: 0,
            stop: Arc::new(AtomicBool::new(false)),
            rechecks: Vec::new(),
            tx,
            rx,
            repaint: ctx.clone(),
        };
        locks.look();
        locks
    }

    /// "“report.docx”", or "3 items".
    pub fn what(&self) -> String {
        match self.paths.as_slice() {
            [one] => one.file_name().map_or_else(
                || one.display().to_string(),
                // Display only.
                |n| format!("\u{201C}{}\u{201D}", n.to_string_lossy()),
            ),
            many => format!("{} items", crate::format::thousands(many.len() as u64)),
        }
    }

    fn look(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.stop = Arc::new(AtomicBool::new(false));
        self.generation += 1;
        self.looking = true;
        self.progress = None;
        let (generation, paths) = (self.generation, self.paths.clone());
        let (stop, tx, repaint) = (self.stop.clone(), self.tx.clone(), self.repaint.clone());
        self.spawn(move || {
            let mut progress = |done, total| {
                let _ = tx.send(Answer::Progress(generation, done, total));
                repaint.request_repaint_after(crate::ui::TICK);
                if stop.load(Ordering::Relaxed) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            };
            Answer::Found(
                generation,
                locks::who_uses_with(&paths, &mut progress).map_err(|e| e.to_string()),
            )
        });
    }

    fn spawn(&self, work: impl FnOnce() -> Answer + Send + 'static) {
        let (tx, repaint) = (self.tx.clone(), self.repaint.clone());
        let started = thread::Builder::new()
            .name("crowbar-locks".into())
            .spawn(move || {
                let _ = tx.send(work());
                repaint.request_repaint();
            });
        if let Err(e) = started {
            let _ = self.tx.send(Answer::Did(Err(format!("Cannot look: {e}"))));
        }
    }

    /// Takes answers in; looks again when a recheck is due.
    pub fn poll(&mut self, now: Instant) {
        while let Ok(answer) = self.rx.try_recv() {
            match answer {
                Answer::Progress(g, done, total) if g == self.generation => {
                    self.progress = Some((done, total));
                }
                Answer::Progress(..) => {}
                Answer::Found(g, found) if g == self.generation => {
                    self.looking = false;
                    self.found = Some(found);
                }
                Answer::Found(..) => {}
                Answer::Ended(note) => {
                    // A lookup running now may have seen the program before
                    // it ended: a new one takes its place.
                    if note.is_err() {
                        self.rechecks = AFTER_CLOSE.iter().map(|d| now + *d).collect();
                    }
                    self.note = Some(note);
                    self.look();
                }
                Answer::Did(note) => {
                    self.note = Some(note);
                    if self.rechecks.is_empty() && !self.looking {
                        self.look();
                    }
                }
            }
        }
        let due = self.rechecks.first().is_some_and(|&t| t <= now);
        if due && !self.looking {
            self.rechecks.remove(0);
            self.look();
        }
        if let Some(&next) = self.rechecks.first() {
            self.repaint
                .request_repaint_after(next.saturating_duration_since(now));
        }
        // Nobody holds it any more: no need to keep looking.
        let free = matches!(&self.found, Some(Ok(f)) if f.lockers.is_empty());
        if free && !self.looking {
            self.rechecks.clear();
        }
    }

    /// Carries out what the window asked; false when it should close.
    pub fn ask(&mut self, ask: LocksAsk, now: Instant) -> bool {
        match ask {
            LocksAsk::Refresh => {
                self.note = None;
                self.look();
            }
            LocksAsk::Show(l) => self.spawn(move || {
                Answer::Did(
                    locks::show(&l)
                        .map(|()| String::new())
                        .map_err(|e| format!("Cannot show {}: {e}", l.name)),
                )
            }),
            LocksAsk::Close(l) => {
                self.rechecks = AFTER_CLOSE.iter().map(|d| now + *d).collect();
                self.spawn(move || {
                    Answer::Did(
                        locks::close(&l)
                            .map(|_| {
                                let more = if cfg!(windows) {
                                    " It may ask to save first."
                                } else {
                                    ""
                                };
                                format!("Asked {} to close.{more}", l.name)
                            })
                            .map_err(|e| format!("Cannot close {}: {e}", l.name)),
                    )
                });
            }
            LocksAsk::ConfirmEnd(l) => self.confirm_end = Some((l.pid, l.started)),
            LocksAsk::KeepRunning => self.confirm_end = None,
            LocksAsk::End(l) => {
                self.confirm_end = None;
                self.rechecks.clear();
                self.spawn(move || {
                    Answer::Ended(
                        locks::end(&l)
                            .map(|()| format!("Ended {}.", l.name))
                            .map_err(|e| format!("Cannot end {}: {e}", l.name)),
                    )
                });
            }
            LocksAsk::Dismiss => return false,
        }
        true
    }
}

impl Drop for Locks {
    fn drop(&mut self) {
        // The window closed: a lookup still running stops.
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_found(locks: &mut Locks) {
        for _ in 0..200 {
            locks.poll(Instant::now());
            if !locks.looking {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("no answer");
    }

    #[test]
    fn names_what_it_looks_at() {
        let ctx = egui::Context::default();
        let one = Locks::open(vec![PathBuf::from("C:/a/report.docx")], &ctx);
        assert_eq!(one.what(), "\u{201C}report.docx\u{201D}");
        let two = Locks::open(vec![PathBuf::from("a"), PathBuf::from("b")], &ctx);
        assert_eq!(two.what(), "2 items");
    }

    #[test]
    fn looks_on_a_thread_and_keeps_the_newest_answer() {
        let ctx = egui::Context::default();
        let dir = std::env::temp_dir();
        let mut locks = Locks::open(vec![dir.join("crowbar-locks-nothing-here")], &ctx);
        assert!(locks.looking);
        // A second lookup before the first answers: only its answer counts.
        assert!(locks.ask(LocksAsk::Refresh, Instant::now()));
        wait_found(&mut locks);
        let found = locks.found.as_ref().expect("an answer");
        if cfg!(any(windows, target_os = "linux")) {
            assert_eq!(found.as_ref().map(|f| f.lockers.len()), Ok(0));
        } else {
            assert!(found.is_err(), "not looked up here");
        }
        assert!(!locks.ask(LocksAsk::Dismiss, Instant::now()));
    }

    #[test]
    fn end_waits_to_be_confirmed() {
        let ctx = egui::Context::default();
        let mut locks = Locks::open(Vec::new(), &ctx);
        let l = Locker {
            pid: 7,
            started: 9,
            name: "Word".into(),
            service: None,
            kind: locks::LockerKind::Window,
            windowed: true,
            exe: None,
        };
        locks.ask(LocksAsk::ConfirmEnd(l.clone()), Instant::now());
        assert_eq!(locks.confirm_end, Some((7, 9)));
        locks.ask(LocksAsk::KeepRunning, Instant::now());
        assert_eq!(locks.confirm_end, None);
    }

    /// The lookup that ran while the program was ended may still list it.
    #[test]
    fn a_program_ended_during_a_lookup_does_not_stay_listed() {
        let ctx = egui::Context::default();
        let mut locks = Locks::open(Vec::new(), &ctx);
        let before = locks.generation;
        assert!(locks.looking);
        let seen = Found {
            lockers: vec![Locker {
                pid: 7,
                started: 9,
                name: "Word".into(),
                service: None,
                kind: locks::LockerKind::Window,
                windowed: true,
                exe: None,
            }],
            ..Found::default()
        };
        let (tx, now) = (locks.tx.clone(), Instant::now());
        tx.send(Answer::Ended(Ok("Ended Word.".into()))).unwrap();
        tx.send(Answer::Found(before, Ok(seen))).unwrap();
        locks.poll(now);
        assert_ne!(locks.generation, before, "looks again");
        wait_found(&mut locks);
        let lockers = locks
            .found
            .as_ref()
            .unwrap()
            .as_ref()
            .map(|f| f.lockers.len());
        assert_ne!(lockers, Ok(1));
        assert_eq!(locks.note, Some(Ok("Ended Word.".into())));
        // One that takes long to end is looked for a while longer.
        tx.send(Answer::Ended(Err("it is still ending".into())))
            .unwrap();
        locks.poll(now);
        assert!(!locks.rechecks.is_empty());
    }

    #[test]
    fn close_looks_again_while_the_program_closes() {
        let ctx = egui::Context::default();
        let mut locks = Locks::open(Vec::new(), &ctx);
        wait_found(&mut locks);
        let l = Locker {
            // No such process: the close fails, the lookups still run.
            pid: u32::MAX - 1,
            started: 1,
            name: "Nobody".into(),
            service: None,
            kind: locks::LockerKind::Window,
            windowed: true,
            exe: None,
        };
        let now = Instant::now();
        locks.ask(LocksAsk::Close(l), now);
        assert_eq!(locks.rechecks.len(), AFTER_CLOSE.len());
        // The first recheck is due: it looks again.
        locks.poll(now + AFTER_CLOSE[0]);
        assert!(locks.looking);
        assert_eq!(locks.rechecks.len(), AFTER_CLOSE.len() - 1);
    }
}
