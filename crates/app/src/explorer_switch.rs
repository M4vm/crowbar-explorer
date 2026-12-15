//! The "Open folders in Crowbar" switch (View menu, command palette): where
//! it stands, the question before turning it on, and the registry work on a
//! thread of its own (explorer_default.rs). The registry is the only record:
//! nothing of this is kept in settings.txt, so `--unset-explorer`, the
//! uninstaller and another copy of Crowbar always agree with what shows.

use crate::explorer_default::Status;
use std::ffi::OsString;
use std::io;
use std::sync::mpsc::{channel, Receiver, TryRecvError};

/// What the registry said: the status and another program's default.
pub type Read = (Status, Option<OsString>);

/// What landed from the registry thread, to tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// Turned on or off.
    Done(String),
    /// Could not read or change it.
    Failed(String),
}

pub struct ExplorerSwitch {
    /// Last read; `None` until the first read lands, and always on Linux.
    status: Option<Status>,
    /// Another program's default for folders or Win+E, read with it.
    taken_by: Option<OsString>,
    /// The question before turning it on shows.
    pub asking: bool,
    /// A read or change running: what it was (`Some(on)` for a change).
    running: Option<(Option<bool>, Receiver<io::Result<Read>>)>,
}

impl Default for ExplorerSwitch {
    fn default() -> Self {
        Self::new()
    }
}

impl ExplorerSwitch {
    pub fn new() -> Self {
        Self {
            status: None,
            taken_by: None,
            asking: false,
            running: None,
        }
    }

    /// Whether the switch shows, and whether it is on: `None` before the
    /// first read, or where there is no File Explorer.
    pub fn on(&self) -> Option<bool> {
        self.status.as_ref().map(|s| *s == Status::On)
    }

    /// A read or change is running.
    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    pub fn taken_by(&self) -> Option<&OsString> {
        self.taken_by.as_ref()
    }

    /// Reads where things stand, on a thread.
    pub fn read(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        self.start(ctx, None, read_registry);
        #[cfg(not(windows))]
        let _ = ctx;
    }

    /// Turns it on (after the question) or off, on a thread.
    pub fn turn(&mut self, ctx: &egui::Context, on: bool) {
        self.asking = false;
        #[cfg(windows)]
        self.start(ctx, Some(on), move || {
            if on {
                crate::explorer_default::turn_on()?;
            } else {
                crate::explorer_default::turn_off()?;
            }
            read_registry()
        });
        #[cfg(not(windows))]
        let _ = (ctx, on);
    }

    /// Runs `job` on the registry thread; one at a time.
    fn start(
        &mut self,
        ctx: &egui::Context,
        change: Option<bool>,
        job: impl FnOnce() -> io::Result<Read> + Send + 'static,
    ) {
        if self.busy() {
            return;
        }
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("crowbar-registry".into())
            .spawn(move || {
                let _ = tx.send(job());
                ctx.request_repaint();
            });
        if spawned.is_ok() {
            self.running = Some((change, rx));
        }
    }

    /// Takes what landed, once per frame.
    pub fn poll(&mut self) -> Option<Note> {
        let (change, rx) = self.running.as_ref()?;
        let change = *change;
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(io::Error::other("the registry thread stopped")),
        };
        self.running = None;
        self.land(change, result)
    }

    fn land(&mut self, change: Option<bool>, result: io::Result<Read>) -> Option<Note> {
        match (change, result) {
            (change, Ok((status, taken_by))) => {
                let reached = Some(status.clone()) == change.map(want);
                self.status = Some(status);
                self.taken_by = taken_by;
                match change {
                    None => None,
                    Some(_) if !reached => Some(Note::Failed(
                        "Open folders in Crowbar: the registry does not match afterwards".into(),
                    )),
                    Some(true) => Some(Note::Done(
                        "Folders, drives and Win+E now open in Crowbar. \
                         To undo: View \u{25B8} Open folders in Crowbar"
                            .into(),
                    )),
                    Some(false) => Some(Note::Done(
                        "Folders, drives and Win+E open in File Explorer again".into(),
                    )),
                }
            }
            // A failed first read hides the switch; say nothing.
            (None, Err(_)) => None,
            (Some(_), Err(e)) => Some(Note::Failed(format!("Open folders in Crowbar: {e}"))),
        }
    }
}

fn want(on: bool) -> Status {
    if on {
        Status::On
    } else {
        Status::Off
    }
}

#[cfg(windows)]
fn read_registry() -> io::Result<Read> {
    let status = crate::explorer_default::current()?;
    let taken_by =
        crate::explorer_default::taken_by(&crate::explorer_default::Registry::classes())?;
    Ok((status, taken_by))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Waits for the job's answer, as frames would.
    fn wait(s: &mut ExplorerSwitch) -> Option<Note> {
        let until = Instant::now() + Duration::from_secs(5);
        while s.busy() && Instant::now() < until {
            if let Some(note) = s.poll() {
                return Some(note);
            }
            std::thread::yield_now();
        }
        None
    }

    #[test]
    fn a_read_shows_the_switch_and_says_nothing() {
        let ctx = egui::Context::default();
        let mut s = ExplorerSwitch::new();
        assert_eq!(s.on(), None, "hidden until read");
        s.start(&ctx, None, || Ok((Status::Off, Some("openinfiles".into()))));
        assert!(s.busy());
        assert_eq!(wait(&mut s), None);
        assert!(!s.busy());
        assert_eq!(s.on(), Some(false));
        assert_eq!(s.taken_by(), Some(&OsString::from("openinfiles")));
    }

    #[test]
    fn turning_on_and_off_says_so() {
        let ctx = egui::Context::default();
        let mut s = ExplorerSwitch::new();
        s.asking = true;
        s.start(&ctx, Some(true), || Ok((Status::On, None)));
        let Some(Note::Done(text)) = wait(&mut s) else {
            panic!("no note");
        };
        assert!(text.contains("now open in Crowbar"), "{text}");
        assert_eq!(s.on(), Some(true));
        s.start(&ctx, Some(false), || Ok((Status::Off, None)));
        assert!(matches!(wait(&mut s), Some(Note::Done(t)) if t.contains("File Explorer again")));
        assert_eq!(s.on(), Some(false));
    }

    #[test]
    fn failures_are_said_and_one_job_runs_at_a_time() {
        let ctx = egui::Context::default();
        let mut s = ExplorerSwitch::new();
        let (go, wait_go) = channel::<()>();
        s.start(&ctx, Some(true), move || {
            let _ = wait_go.recv();
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        // A second press while the first runs does nothing.
        s.start(&ctx, Some(false), || Ok((Status::Off, None)));
        go.send(()).unwrap();
        assert!(matches!(wait(&mut s), Some(Note::Failed(_))));
        assert_eq!(s.on(), None, "nothing known: still hidden");
        // Written but not what was asked: said too.
        s.start(&ctx, Some(true), || Ok((Status::Partial, None)));
        assert!(matches!(wait(&mut s), Some(Note::Failed(t)) if t.contains("does not match")));
        assert_eq!(s.on(), Some(false));
        // A failed first read says nothing.
        let mut quiet = ExplorerSwitch::new();
        quiet.start(&ctx, None, || Err(io::Error::other("no")));
        assert_eq!(wait(&mut quiet), None);
    }
}
