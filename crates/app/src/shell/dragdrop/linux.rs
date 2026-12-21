//! Drag and drop on Linux.
//!
//! A drag starts inside the app: the pointer is egui's, the rules and the
//! highlight are the ones Windows' drop target uses, and the drop goes the
//! same way (a `Dropped` for the file-operation queue).

use super::{choose, drop_op, Allowed, Dropped, Keys, Kind, Zone};
use crowbar_fs_engine::Volumes;
use std::io;
use std::path::{Path, PathBuf};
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
    pub fn new(load: Arc<Load>, ctx: &egui::Context) -> Judge {
        let ctx = ctx.clone();
        Judge {
            what: load.what(),
            volumes: Volumes::start(move || ctx.request_repaint()),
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
        let (into, row) = zone.target_at(at);
        let kind = self.pick(&into, keys)?;
        let (copy, moving) = self.fits(&into);
        let fits = match kind {
            Kind::Copy => copy,
            Kind::Move => moving,
        };
        fits.then_some(Plan { kind, into, row })
    }

    /// Highlights where the drop would go and says what it would do.
    pub fn show(&self, zone: &mut Zone, at: egui::Pos2, plan: Option<&Plan>) {
        zone.hover = plan.and_then(|p| p.row);
        zone.says = Some(Says {
            at,
            does: plan.map(|p| (p.kind, p.into.clone())),
            what: self.what.clone(),
        });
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

/// Nothing to undo without a drop target.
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
        let ctx = egui::Context::default();
        let mut judge = Judge::new(Arc::new(load(&["/left/a.txt"])), &ctx);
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

        let mut zone = zone;
        judge.show(&mut zone, pos2(50.0, 15.0), Some(&on_row));
        assert_eq!(zone.hover, Some((1, 4)));
        let says = zone.says.clone().unwrap();
        assert_eq!(says.does, Some((Kind::Move, PathBuf::from("/left/sub"))));
        assert_eq!(says.what, "a.txt");
        clear(&mut zone);
        assert!(zone.hover.is_none() && zone.says.is_none());
    }
}
