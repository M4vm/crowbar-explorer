//! The "Open folders in Crowbar" switch (View menu, command palette): where
//! it stands, the question before turning it on, and the registry work on a
//! thread of its own (explorer_default.rs). The registry is the only record:
//! nothing of this is kept in settings.txt, so `--unset-explorer`, the
//! uninstaller and another copy of Crowbar always agree with what shows.
//! On Linux it is the desktop's settings instead (file_manager.rs).
//!
//! Keys left behind are offered to be fixed: pointing at a Crowbar that is
//! gone (moved or deleted: a double-click then shows "Application not
//! found" and the folder does not open), or half there.

#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

use crate::explorer_default::Status;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, TryRecvError};

/// What the registry said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub status: Status,
    /// Another program's default for folders or Win+E.
    pub taken_by: Option<OsString>,
    /// Keys left behind, to offer to fix.
    pub stale: Option<Stale>,
    /// Turned on, but another program answers "Show in folder" until the
    /// next login (Linux).
    pub later: bool,
}

/// Keys that break opening folders, or may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stale {
    /// They start a Crowbar that is not there any more.
    Gone(OsString),
    /// Some keys there, some not, or changed since.
    Partial,
}

/// Whether `status` leaves keys behind; `exists` checks a file (disk I/O:
/// on the registry thread). Another Crowbar that is there is no fault:
/// two copies can take turns (the switch shows off in this one).
pub fn stale(status: &Status, exists: impl Fn(&Path) -> bool) -> Option<Stale> {
    match status {
        Status::Elsewhere(exe) if !exists(Path::new(exe)) => Some(Stale::Gone(exe.clone())),
        Status::Partial => Some(Stale::Partial),
        _ => None,
    }
}

/// What landed from the registry thread, to tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// Turned on or off.
    Done(String),
    /// Could not read or change it.
    Failed(String),
}

pub struct ExplorerSwitch {
    /// Last read; `None` until the first read lands.
    status: Option<Status>,
    /// Another program's default for folders or Win+E, read with it.
    taken_by: Option<OsString>,
    /// Keys left behind, from the last read.
    stale: Option<Stale>,
    /// The offer to fix them was closed, for this run.
    dismissed: bool,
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
            stale: None,
            dismissed: false,
            asking: false,
            running: None,
        }
    }

    /// Whether the switch shows, and whether it is on: `None` before the
    /// first read, or if it failed.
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

    /// Keys left behind to offer to fix (status bar), unless closed or a
    /// change is running.
    pub fn offer(&self) -> Option<&Stale> {
        if self.dismissed || self.busy() {
            return None;
        }
        self.stale.as_ref()
    }

    /// Not now: the offer comes back at the next start.
    pub fn dismiss(&mut self) {
        self.dismissed = true;
    }

    /// Reads where things stand, on a thread.
    pub fn read(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        self.start(ctx, None, read_registry);
        #[cfg(target_os = "linux")]
        self.start(ctx, None, crate::file_manager::read);
        #[cfg(not(any(windows, target_os = "linux")))]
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
        #[cfg(target_os = "linux")]
        self.start(ctx, Some(on), move || crate::file_manager::turn(on));
        #[cfg(not(any(windows, target_os = "linux")))]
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
            (change, Ok(read)) => {
                let reached = Some(read.status.clone()) == change.map(want);
                self.status = Some(read.status);
                self.taken_by = read.taken_by;
                self.stale = read.stale;
                match change {
                    None => None,
                    Some(_) if !reached => Some(Note::Failed(format!(
                        "Open folders in Crowbar: {} not match afterwards",
                        if cfg!(windows) {
                            "the registry does"
                        } else {
                            "the settings do"
                        }
                    ))),
                    Some(on) => Some(Note::Done(done(on, read.later))),
                }
            }
            // A failed first read hides the switch; say nothing.
            (None, Err(_)) => None,
            (Some(_), Err(e)) => Some(Note::Failed(format!("Open folders in Crowbar: {e}"))),
        }
    }
}

/// What turning it on or off did, in words.
#[cfg(target_os = "linux")]
fn done(on: bool, later: bool) -> String {
    let said = crate::file_manager::said(on, later);
    if on && !later {
        return format!("{said} To undo: View \u{25B8} Open folders in Crowbar");
    }
    said.into()
}

#[cfg(not(target_os = "linux"))]
fn done(on: bool, _later: bool) -> String {
    if on {
        "Folders, drives and Win+E now open in Crowbar. \
         To undo: View \u{25B8} Open folders in Crowbar"
            .into()
    } else {
        "Folders, drives and Win+E open in File Explorer again".into()
    }
}

fn want(on: bool) -> Status {
    if on {
        Status::On
    } else {
        Status::Off
    }
}

/// On the registry thread.
#[cfg(windows)]
fn read_registry() -> io::Result<Read> {
    let status = crate::explorer_default::current()?;
    let taken_by =
        crate::explorer_default::taken_by(&crate::explorer_default::Registry::classes())?;
    // On the "crowbar-registry" thread: one look at a local exe path.
    #[allow(clippy::disallowed_methods)]
    let exists = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file());
    let stale = stale(&status, exists);
    Ok(Read {
        status,
        taken_by,
        stale,
        later: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn read(status: Status, taken_by: Option<OsString>, stale: Option<Stale>) -> Read {
        Read {
            status,
            taken_by,
            stale,
            later: false,
        }
    }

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
        s.start(&ctx, None, || {
            Ok(read(Status::Off, Some("openinfiles".into()), None))
        });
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
        s.start(&ctx, Some(true), || Ok(read(Status::On, None, None)));
        let Some(Note::Done(text)) = wait(&mut s) else {
            panic!("no note");
        };
        assert!(text.contains("now open in Crowbar"), "{text}");
        assert_eq!(s.on(), Some(true));
        s.start(&ctx, Some(false), || Ok(read(Status::Off, None, None)));
        assert!(
            matches!(wait(&mut s), Some(Note::Done(t)) if t.ends_with("again") || t.ends_with("again."))
        );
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
        s.start(&ctx, Some(false), || Ok(read(Status::Off, None, None)));
        go.send(()).unwrap();
        assert!(matches!(wait(&mut s), Some(Note::Failed(_))));
        assert_eq!(s.on(), None, "nothing known: still hidden");
        // Written but not what was asked: said too.
        s.start(&ctx, Some(true), || Ok(read(Status::Partial, None, None)));
        assert!(matches!(wait(&mut s), Some(Note::Failed(t)) if t.contains("not match")));
        assert_eq!(s.on(), Some(false));
        // A failed first read says nothing.
        let mut quiet = ExplorerSwitch::new();
        quiet.start(&ctx, None, || Err(io::Error::other("no")));
        assert_eq!(wait(&mut quiet), None);
    }

    #[test]
    fn a_gone_crowbar_or_a_half_setup_is_stale() {
        let here = |_: &Path| true;
        let gone = |_: &Path| false;
        let other = Status::Elsewhere(r"D:\old\crowbar.exe".into());
        assert_eq!(stale(&other, here), None, "another copy that is there");
        assert_eq!(
            stale(&other, gone),
            Some(Stale::Gone(r"D:\old\crowbar.exe".into()))
        );
        assert_eq!(stale(&Status::Partial, here), Some(Stale::Partial));
        assert_eq!(stale(&Status::On, gone), None);
        assert_eq!(stale(&Status::Off, gone), None);
    }

    #[test]
    fn the_offer_shows_until_closed_or_fixed() {
        let ctx = egui::Context::default();
        let mut s = ExplorerSwitch::new();
        s.start(&ctx, None, || {
            Ok(read(Status::Partial, None, Some(Stale::Partial)))
        });
        assert_eq!(s.offer(), None, "not while reading");
        wait(&mut s);
        assert_eq!(s.offer(), Some(&Stale::Partial));
        // Fix: turned on, the next read is clean.
        s.start(&ctx, Some(true), || Ok(read(Status::On, None, None)));
        assert_eq!(s.offer(), None, "not while fixing");
        assert!(matches!(wait(&mut s), Some(Note::Done(_))));
        assert_eq!(s.offer(), None);
        // Closed: gone for this run.
        let mut t = ExplorerSwitch::new();
        t.start(&ctx, None, || {
            Ok(read(Status::Off, None, Some(Stale::Gone("x".into()))))
        });
        wait(&mut t);
        assert!(t.offer().is_some());
        t.dismiss();
        assert_eq!(t.offer(), None);
    }
}
