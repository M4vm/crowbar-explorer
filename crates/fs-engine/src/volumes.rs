//! Whether two paths are on the same drive, for drag and drop (a drop moves
//! within a drive and copies to another one). Asking never waits: the disk
//! is looked at on a thread of its own, and until it has answered (or if a
//! network share never does) the mount points in the paths decide.

use crate::mounts::Mounts;
use crossbeam_channel::Sender;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// A path to look up: an item (itself, if it is a link) or a folder things
/// go into (where a link leads).
type Ask = (PathBuf, bool);

#[derive(Default)]
struct Found {
    mounts: OnceLock<Mounts>,
    /// Each path's device; none while it is being looked up.
    devices: Mutex<HashMap<Ask, Option<u64>>>,
}

/// The drives of the paths of one drag. Its thread ends with it.
pub struct Volumes {
    found: Arc<Found>,
    ask: Sender<Ask>,
}

impl Volumes {
    /// `notify` runs whenever an answer may have changed.
    pub fn start(notify: impl Fn() + Send + 'static) -> Volumes {
        let found = Arc::new(Found::default());
        let (ask, asked) = crossbeam_channel::unbounded::<Ask>();
        let shared = Arc::clone(&found);
        // Without the thread nothing is ever found: every drop then copies.
        let _ = std::thread::Builder::new()
            .name("crowbar-volumes".into())
            .spawn(move || {
                let _ = shared.mounts.set(Mounts::read());
                notify();
                for (path, item) in asked {
                    let meta = if item {
                        std::fs::symlink_metadata(&path)
                    } else {
                        std::fs::metadata(&path)
                    };
                    if let Ok(meta) = meta {
                        let mut devices = shared
                            .devices
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        devices.insert((path, item), Some(meta.dev()));
                        drop(devices);
                        notify();
                    }
                }
            });
        Volumes { found, ask }
    }

    /// Whether moving `item` into `folder` stays on its drive, as far as is
    /// known now. False when nothing is known: a copy is the safe guess.
    pub fn same(&self, item: &Path, folder: &Path) -> bool {
        match (self.device(item, true), self.device(folder, false)) {
            (Some(a), Some(b)) => a == b,
            _ => self
                .found
                .mounts
                .get()
                .is_some_and(|m| m.point_of(item) == m.point_of(folder)),
        }
    }

    fn device(&self, path: &Path, item: bool) -> Option<u64> {
        let mut devices = self
            .found
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ask = (path.to_path_buf(), item);
        if let Some(&known) = devices.get(&ask) {
            return known;
        }
        devices.insert(ask.clone(), None);
        let _ = self.ask.send(ask);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_folder_is_on_its_own_drive_and_proc_is_on_another() {
        let (send, told) = crossbeam_channel::unbounded();
        let volumes = Volumes::start(move || {
            let _ = send.send(());
        });
        let here = std::env::temp_dir();
        let same = |a: &Path, b: &Path| {
            // Asked, then answered: the mounts, and both devices.
            let first = volumes.same(a, b);
            while told.recv_timeout(Duration::from_millis(300)).is_ok() {}
            let _ = first;
            volumes.same(a, b)
        };
        assert!(same(&here, &here));
        assert!(!same(Path::new("/proc/self/status"), &here));
        // Not there: the mount points say.
        assert!(same(&here.join("no such file"), &here));
    }
}
