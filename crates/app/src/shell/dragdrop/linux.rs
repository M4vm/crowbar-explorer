//! Drag and drop on Linux.
//!
//! A drag starts inside the app: the pointer is egui's, the rules and the
//! highlight are the ones Windows' drop target uses, and the drop goes the
//! same way (a `Dropped` for the file-operation queue). Where the desktop
//! takes drags (`wayland.rs`, `x11.rs`) it is handed over at once, so the files can go
//! to other programs too, and comes back to us as a drag from outside does.
//! Where it does not, the drag goes on inside the app.

// Next to this file, not in a folder of its name.
#[path = "wayland.rs"]
mod wayland;
#[path = "x11.rs"]
mod x11;

use super::{choose, drop_op, Allowed, Dropped, Keys, Kind, Zone};
use crowbar_fs_engine::Volumes;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// The drag over the window, as the label under the pointer says it.
#[derive(Debug, Clone, PartialEq)]
pub struct Says {
    /// The pointer, in window points.
    pub at: egui::Pos2,
    /// What a drop here would do, and into which folder; none if nothing.
    pub does: Option<(Kind, PathBuf)>,
    /// What is dragged: a name, or how many items.
    pub what: String,
}

/// The files of a drag.
#[derive(Debug)]
pub struct Load {
    pub paths: Vec<PathBuf>,
    pub allowed: Allowed,
}

impl Load {
    /// `paths` with what their source allows. Items in the trash are only
    /// copied: each has a record that must keep matching it.
    pub fn new(paths: Vec<PathBuf>, mut allowed: Allowed) -> Load {
        if any_in_trash(&paths) {
            allowed.moving = false;
        }
        Load { paths, allowed }
    }

    /// Whether `kind` into `dest` is allowed and would do something: the
    /// answer `drop_op` gives, without making the operation.
    fn fits(&self, dest: &Path, kind: Kind) -> bool {
        let allowed = match kind {
            Kind::Copy => self.allowed.copy,
            Kind::Move => self.allowed.moving,
        };
        allowed
            && takes_files(dest)
            && !self.paths.is_empty()
            && !self.paths.iter().any(|p| dest.starts_with(p))
            && (kind == Kind::Copy || self.paths.iter().any(|p| p.parent() != Some(dest)))
    }

    /// "report.txt", or "3 items".
    fn what(&self) -> String {
        match self.paths.as_slice() {
            // Display only.
            [one] => one
                .file_name()
                .unwrap_or(one.as_os_str())
                .display()
                .to_string(),
            many => format!("{} items", crate::format::thousands(many.len() as u64)),
        }
    }
}

/// Whether files can go into `dest`: not into the background of search
/// results (no folder), an archive (read-only) or the trash (Del does that).
fn takes_files(dest: &Path) -> bool {
    !dest.as_os_str().is_empty()
        && !crowbar_fs_engine::archive::is_inside(dest)
        && crowbar_fs_engine::trash::bin_of(dest).is_none()
}

/// At most this much of another program's file list is read, and this many
/// files taken from it. A longer list is refused, not cut short.
const MAX_LIST: usize = 16 * 1024 * 1024;
const MAX_FILES: usize = 100_000;

/// The files in a `text/uri-list` from another program: local, absolute and
/// spelled plainly (no `..`, so the folder rules hold). None if there are
/// none, or too many.
fn files_in(list: &[u8]) -> Option<Vec<PathBuf>> {
    let text = std::str::from_utf8(list).ok()?;
    let mut files = Vec::new();
    for path in crate::shell::clipboard::desktop::parse_uris(text) {
        let plain = path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
        let whole = !path.as_os_str().as_encoded_bytes().contains(&0);
        if plain && whole && path.is_absolute() && path.file_name().is_some() {
            if files.len() == MAX_FILES {
                return None;
            }
            // Without a slash at the end or doubled ones.
            files.push(path.components().collect());
        }
    }
    (!files.is_empty()).then_some(files)
}

/// Looks each folder up once: a drag is mostly from one.
fn any_in_trash(paths: &[PathBuf]) -> bool {
    let mut last = None;
    paths.iter().any(|path| {
        let folder = path.parent();
        if last == Some(folder) {
            return false;
        }
        last = Some(folder);
        crowbar_fs_engine::trash::bin_of(path).is_some()
    })
}

/// What a drop would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub kind: Kind,
    pub into: PathBuf,
    /// The folder row it is on (its pane, and the row).
    row: Option<(u64, usize)>,
}

/// Decides what a drag does where it is; one for each drag.
pub struct Judge {
    pub load: Arc<Load>,
    what: String,
    volumes: Volumes,
    /// The last folder asked about, and whether a copy and a move into it
    /// fit: going through every path again each frame would be slow.
    last: Option<(PathBuf, bool, bool)>,
}

impl Judge {
    /// `notify` runs when the answer may have changed (a drive was found).
    pub fn new(load: Arc<Load>, notify: impl Fn() + Send + 'static) -> Judge {
        Judge {
            what: load.what(),
            volumes: Volumes::start(notify),
            load,
            last: None,
        }
    }

    /// Whether a copy and a move into `dest` would do something.
    fn fits(&mut self, dest: &Path) -> (bool, bool) {
        if let Some((folder, copy, moving)) = &self.last {
            if folder == dest {
                return (*copy, *moving);
            }
        }
        let copy = self.load.fits(dest, Kind::Copy);
        let moving = self.load.fits(dest, Kind::Move);
        self.last = Some((dest.to_path_buf(), copy, moving));
        (copy, moving)
    }

    /// What Windows' rules pick for a drop into `dest` with `keys` held,
    /// whether or not it would do something.
    fn pick(&self, dest: &Path, keys: Keys) -> Option<Kind> {
        let first = self.load.paths.first()?;
        choose(keys, self.load.allowed, self.volumes.same(first, dest))
    }

    /// The drop at `at` (window points) with `keys` held.
    pub fn plan(&mut self, zone: &Zone, at: egui::Pos2, keys: Keys) -> Option<Plan> {
        let (into, _) = zone.target_at(at);
        let kind = self.pick(&into, keys)?;
        self.plan_kind(zone, at, kind)
    }

    /// The drop at `at` that does `kind`, picked by the desktop.
    fn plan_kind(&mut self, zone: &Zone, at: egui::Pos2, kind: Kind) -> Option<Plan> {
        let (into, row) = zone.target_at(at);
        let (copy, moving) = self.fits(&into);
        let fits = match kind {
            Kind::Copy => copy,
            Kind::Move => moving,
        };
        fits.then_some(Plan { kind, into, row })
    }

    /// What to tell the desktop we take at `at`, and which it should pick if
    /// no key says otherwise. None: nothing. All the source allows is named
    /// when any of it does something: a move into the files' own folder does
    /// not, but Ctrl makes a copy there, and only the desktop knows of Ctrl.
    fn takes(&mut self, zone: &Zone, at: egui::Pos2) -> Option<(Allowed, Kind)> {
        let (into, _) = zone.target_at(at);
        let (copy, moving) = self.fits(&into);
        let first = self.pick(&into, Keys::default())?;
        (copy || moving).then_some((self.load.allowed, first))
    }

    /// Highlights where the drop would go and says what it would do. True
    /// when that changed.
    pub fn show(&self, zone: &mut Zone, at: egui::Pos2, plan: Option<&Plan>) -> bool {
        let hover = plan.and_then(|p| p.row);
        let says = Some(Says {
            at,
            does: plan.map(|p| (p.kind, p.into.clone())),
            what: self.what.clone(),
        });
        let changed = zone.hover != hover || zone.says != says;
        zone.hover = hover;
        zone.says = says;
        changed
    }

    /// The operation for a drop of `kind` into `into`, if it is allowed.
    fn dropped_into(&self, into: PathBuf, kind: Kind) -> Option<Dropped> {
        let fits = self.load.fits(&into, kind);
        let plan = Plan {
            kind,
            into,
            row: None,
        };
        fits.then(|| self.dropped(plan)).flatten()
    }

    /// The operation for the app to carry out.
    pub fn dropped(&self, plan: Plan) -> Option<Dropped> {
        let op = drop_op(&self.load.paths, &plan.into, plan.kind)?;
        Some(Dropped {
            op,
            into: plan.into,
        })
    }
}

/// The drag is over: no highlight, no label.
pub fn clear(zone: &mut Zone) {
    zone.hover = None;
    zone.says = None;
}

/// The zone; a panic elsewhere leaves plain data, still usable.
pub fn lock(zone: &Mutex<Zone>) -> std::sync::MutexGuard<'_, Zone> {
    zone.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who has the drag of our own files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    /// The app: the desktop was asked and has not taken it (it may never).
    Here,
    /// The desktop: the pointer and the button are its own.
    Away,
    /// Nobody: it was dropped or given up.
    Over,
}

/// A drag of our own files, as the UI and the desktop's thread both see it.
#[derive(Debug, Default)]
pub struct Flight {
    stage: AtomicU8,
}

impl Flight {
    pub fn stage(&self) -> Stage {
        match self.stage.load(Ordering::Acquire) {
            0 => Stage::Here,
            1 => Stage::Away,
            _ => Stage::Over,
        }
    }

    /// The desktop has it now.
    fn leave_app(&self) {
        // Over stays over.
        let _ = self.stage.compare_exchange(
            Stage::Here as u8,
            Stage::Away as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    fn land(&self) {
        self.stage.store(Stage::Over as u8, Ordering::Release);
    }
}

/// Drags to and from other programs, where the desktop can.
pub enum Desktop {
    Wayland(wayland::Desktop),
    X11(x11::Desktop),
    /// Drags stay in the app, silently.
    None,
}

impl Desktop {
    /// For the app's window.
    pub fn start(
        cc: &eframe::CreationContext<'_>,
        zone: &Arc<Mutex<Zone>>,
        drops: &crossbeam_channel::Sender<Dropped>,
    ) -> Desktop {
        use raw_window_handle::{
            HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
        };
        let display = cc.display_handle().map(|h| h.as_raw());
        let window = cc.window_handle().map(|h| h.as_raw());
        let (zone, drops, ctx) = (Arc::clone(zone), drops.clone(), cc.egui_ctx.clone());
        let started = match (display, window) {
            (Ok(RawDisplayHandle::Wayland(display)), Ok(RawWindowHandle::Wayland(window))) => {
                let (display, surface) = (display.display.as_ptr(), window.surface.as_ptr());
                // SAFETY: both come from the live window. eframe drops the
                // app, and this with it, before its window and event loop,
                // and dropping it waits for the thread that uses them.
                unsafe { wayland::Desktop::start(display, surface, zone, drops, ctx) }
                    .map(Desktop::Wayland)
            }
            (_, Ok(RawWindowHandle::Xlib(window))) => {
                // Window numbers have 29 bits.
                x11::Desktop::start(window.window as u32, zone, drops, ctx).map(Desktop::X11)
            }
            (_, Ok(RawWindowHandle::Xcb(window))) => {
                x11::Desktop::start(window.window.get(), zone, drops, ctx).map(Desktop::X11)
            }
            _ => return Desktop::None,
        };
        started.unwrap_or(Desktop::None)
    }

    /// Hands a drag of `load` to the desktop. The `Flight` stays `Here` if
    /// it does not take it.
    pub fn drag(&self, load: &Arc<Load>) -> Arc<Flight> {
        let flight = Arc::new(Flight::default());
        match self {
            Desktop::Wayland(desktop) => desktop.drag(load, &flight),
            Desktop::X11(desktop) => desktop.drag(load, &flight),
            Desktop::None => {}
        }
        flight
    }

    /// What winit says of files from other programs, each frame: some are
    /// over the window, or were just dropped on it. On X11 only.
    pub fn files(&self, over: bool, dropped: bool) {
        if let Desktop::X11(desktop) = self {
            desktop.files(over, dropped);
        }
    }

    /// What brings the window to the front, from any thread, given the
    /// desktop's leave.
    pub fn raiser(&self) -> crate::one_window::Raise {
        match self {
            Desktop::Wayland(desktop) => Box::new(desktop.raiser()),
            Desktop::X11(desktop) => Box::new(desktop.raiser()),
            Desktop::None => Box::new(|_| {}),
        }
    }

    /// The window is there, after a start the desktop gave `leave` for
    /// ([`crate::one_window::take_leave`]): it comes to the front, and the
    /// pointer no longer shows a program starting.
    pub fn started(&self, leave: &std::ffi::OsStr) {
        match self {
            Desktop::Wayland(desktop) => desktop.raiser()(Some(leave)),
            Desktop::X11(desktop) => desktop.started(leave),
            Desktop::None => {}
        }
    }

    /// Ends our drag without a drop.
    pub fn cancel(&self) {
        match self {
            Desktop::Wayland(desktop) => desktop.cancel(),
            Desktop::X11(desktop) => desktop.cancel(),
            Desktop::None => {}
        }
    }
}

/// Windows' drop target; here `Desktop` is.
pub struct Registration;

pub fn register(
    _owner: isize,
    _zone: Arc<Mutex<Zone>>,
    _drops: crossbeam_channel::Sender<Dropped>,
    _ctx: egui::Context,
) -> io::Result<Registration> {
    Ok(Registration)
}

#[cfg(test)]
mod tests {
    use super::super::ZoneRow;
    use super::*;
    use egui::{pos2, Rect};

    const BOTH: Allowed = Allowed {
        copy: true,
        moving: true,
    };

    fn load(paths: &[&str]) -> Load {
        Load::new(paths.iter().map(PathBuf::from).collect(), BOTH)
    }

    fn fits(load: &Load, dest: &str) -> (bool, bool) {
        let dest = Path::new(dest);
        (load.fits(dest, Kind::Copy), load.fits(dest, Kind::Move))
    }

    #[test]
    fn drops_that_would_do_nothing_or_harm_are_refused() {
        let load = load(&["/top/photos", "/top/a.txt"]);
        // Onto itself, or below itself.
        assert_eq!(fits(&load, "/top/photos"), (false, false));
        assert_eq!(fits(&load, "/top/photos/2024"), (false, false));
        // Its own folder: a copy makes a second one, a move does nothing.
        assert_eq!(fits(&load, "/top"), (true, false));
        // Names that only start alike, or differ in case, are other folders.
        assert_eq!(fits(&load, "/top/photos-old"), (true, true));
        assert_eq!(fits(&load, "/top/Photos"), (true, true));
        // Search results' background, and archives.
        assert_eq!(fits(&load, ""), (false, false));
        assert_eq!(fits(&load, "/top/old.zip"), (false, false));
        assert_eq!(fits(&load, "/top/old.zip/in"), (false, false));
    }

    #[test]
    fn what_fits_is_what_the_operation_does() {
        let load = load(&["/top/photos", "/top/a.txt"]);
        for dest in ["/top", "/top/photos", "/top/photos/x", "/else"] {
            let dest = Path::new(dest);
            for kind in [Kind::Copy, Kind::Move] {
                let op = drop_op(&load.paths, dest, kind);
                assert_eq!(load.fits(dest, kind), op.is_some(), "{dest:?} {kind:?}");
            }
        }
    }

    #[test]
    fn the_trash_takes_nothing_and_gives_copies() {
        // The home trash, by name only.
        let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let data = data.unwrap_or(home.join(".local/share"));
        let bin = data.join("Trash/files");
        let inside = Load::new(vec![bin.join("a.txt")], BOTH);
        assert!(inside.allowed.copy && !inside.allowed.moving);
        assert_eq!(
            fits(&load(&["/top/a"]), bin.to_str().unwrap()),
            (false, false)
        );
    }

    #[test]
    fn a_drag_goes_where_the_pointer_is() {
        let mut judge = Judge::new(Arc::new(load(&["/left/a.txt"])), || {});
        let zone = Zone {
            folder: PathBuf::from("/left"),
            scale: 1.0,
            panes: vec![
                (
                    1,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 100.0)),
                    "/left".into(),
                ),
                (
                    2,
                    Rect::from_min_max(pos2(100.0, 0.0), pos2(200.0, 100.0)),
                    "/right".into(),
                ),
            ],
            rows: vec![ZoneRow {
                pane: 1,
                flat: 4,
                rect: Rect::from_min_max(pos2(0.0, 10.0), pos2(100.0, 20.0)),
                path: PathBuf::from("/left/sub"),
            }],
            ..Zone::default()
        };
        let ctrl = Keys {
            ctrl: true,
            shift: false,
        };
        let shift = Keys {
            ctrl: false,
            shift: true,
        };
        let on_row = judge.plan(&zone, pos2(50.0, 15.0), shift).unwrap();
        assert_eq!(on_row.into, Path::new("/left/sub"));
        assert_eq!((on_row.kind, on_row.row), (Kind::Move, Some((1, 4))));
        // The other pane; and its own folder, where only a copy does something.
        let other = judge.plan(&zone, pos2(150.0, 50.0), ctrl).unwrap();
        assert_eq!((other.kind, other.row), (Kind::Copy, None));
        assert_eq!(other.into, Path::new("/right"));
        assert_eq!(judge.plan(&zone, pos2(50.0, 80.0), shift), None);
        assert!(judge.plan(&zone, pos2(50.0, 80.0), ctrl).is_some());

        // The desktop is told of both where Ctrl would make a copy, and of
        // nothing where nothing would happen.
        let (all, _) = judge.takes(&zone, pos2(50.0, 80.0)).unwrap();
        assert!(all.copy && all.moving);
        assert_eq!(judge.plan_kind(&zone, pos2(50.0, 80.0), Kind::Move), None);
        assert!(judge.dropped_into("/left".into(), Kind::Move).is_none());
        assert!(judge.dropped_into("/right".into(), Kind::Move).is_some());

        let mut zone = zone;
        assert!(judge.show(&mut zone, pos2(50.0, 15.0), Some(&on_row)));
        assert!(!judge.show(&mut zone, pos2(50.0, 15.0), Some(&on_row)));
        assert_eq!(zone.hover, Some((1, 4)));
        let says = zone.says.clone().unwrap();
        assert_eq!(says.does, Some((Kind::Move, PathBuf::from("/left/sub"))));
        assert_eq!(says.what, "a.txt");
        clear(&mut zone);
        assert!(zone.hover.is_none() && zone.says.is_none());
    }

    #[test]
    fn another_programs_list_gives_only_plain_local_files() {
        let list = b"# a comment\r\nfile:///home/me/a%20b.txt\r\nfile:///home/me/dir/\r\n\
            https://example.org/x\r\nfile://host/share\r\nsftp://host/x\r\nrelative\r\n\
            file:///home/me/../you/x\r\nfile:///a%00b\r\nfile:///\r\nfile:///home//me/./c\r\n";
        let files = files_in(list).unwrap();
        let want = ["/home/me/a b.txt", "/home/me/dir", "/home/me/c"].map(PathBuf::from);
        assert_eq!(files, want);
        // Byte for byte: no slash at the end.
        assert_eq!(files[1].as_os_str(), "/home/me/dir");
        assert_eq!(files_in(b""), None);
        assert_eq!(files_in(b"\xff\xfe"), None);
        assert_eq!(files_in(b"trash:/x\r\n"), None);
        let many = |n: usize| "file:///x\n".repeat(n).into_bytes();
        assert_eq!(files_in(&many(MAX_FILES)).unwrap().len(), MAX_FILES);
        assert_eq!(files_in(&many(MAX_FILES + 1)), None);
    }

    #[test]
    fn a_drag_over_does_not_come_back() {
        let flight = Flight::default();
        assert_eq!(flight.stage(), Stage::Here);
        flight.leave_app();
        assert_eq!(flight.stage(), Stage::Away);
        flight.land();
        flight.leave_app();
        assert_eq!(flight.stage(), Stage::Over);
    }
}
