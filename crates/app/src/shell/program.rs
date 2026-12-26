//! Where this program is, to start it again: for another window, and for one
//! as root. An upgrade replaces the file while it runs, and Linux then calls
//! the running one "/usr/bin/crowbar-explorer (deleted)".

use std::io;
use std::path::PathBuf;

/// The program to start for another window. Looks at the disk: not for the
/// UI thread.
pub fn path() -> io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    return linux::again(&std::env::current_exe()?, linux::RUNNING.as_ref());
    #[cfg(not(target_os = "linux"))]
    std::env::current_exe()
}

/// The program to start as root: only one that nobody but root and this user
/// can have written, or put in its place. Looks at the disk.
#[cfg(target_os = "linux")]
pub fn path_for_root() -> io::Result<PathBuf> {
    linux::unshared(&path()?)
}

#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // Not on the UI thread: see `path`.
mod linux {
    use std::ffi::OsStr;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    /// The program running, also when its file is gone.
    pub const RUNNING: &str = "/proc/self/exe";

    /// Where packages and `install.sh --system` put it.
    const INSTALLED: [&str; 2] = [
        "/usr/bin/crowbar-explorer",
        "/usr/local/bin/crowbar-explorer",
    ];

    /// `exe` (what the system calls the program `running`) if that is still
    /// its file, else what took its place, else the installed one.
    pub fn again(exe: &Path, running: &Path) -> io::Result<PathBuf> {
        let file = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
        if file(exe).is_some_and(|f| Some(f) == file(running)) {
            return Ok(exe.to_path_buf());
        }
        let name = exe.as_os_str().as_bytes();
        let was = name.strip_suffix(b" (deleted)").unwrap_or(name);
        let was = Path::new(OsStr::from_bytes(was));
        let runs = |p: &&Path| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        };
        let places = std::iter::once(was).chain(INSTALLED.iter().map(Path::new));
        places.into_iter().find(runs).map_or_else(
            || {
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "Crowbar is no longer at {}: install it again",
                        was.display()
                    ),
                ))
            },
            |p| Ok(p.to_path_buf()),
        )
    }

    /// `program`, its links followed, if only root and this user can change
    /// it or a folder on the way to it.
    pub fn unshared(program: &Path) -> io::Result<PathBuf> {
        // Our own entry there belongs to whom we run as.
        let us = std::fs::metadata("/proc/self")?;
        let path = std::fs::canonicalize(program)?;
        for part in path.ancestors() {
            let m = std::fs::symlink_metadata(part)?;
            if others_can_change(m.uid(), m.gid(), m.mode(), m.is_dir(), (us.uid(), us.gid())) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "other users can change {}, and {} would run as root",
                        part.display(),
                        path.display()
                    ),
                ));
            }
        }
        Ok(path)
    }

    /// Whether someone other than root and us (user, group) can write the
    /// file, or put another in the folder.
    fn others_can_change(owner: u32, group: u32, mode: u32, dir: bool, us: (u32, u32)) -> bool {
        // In a sticky folder (/tmp) each may replace only their own.
        let sticky = dir && mode & 0o1000 != 0;
        // A group with the user's own number is theirs alone, by custom.
        let own_group = group == 0 || (group == us.1 && us.0 == us.1);
        let group_writes = mode & 0o020 != 0 && !own_group;
        let writes = group_writes || mode & 0o002 != 0;
        (owner != 0 && owner != us.0) || (writes && !sticky)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::fd::AsRawFd;

        /// An empty folder, removed when dropped.
        struct Scratch(PathBuf);

        impl Scratch {
            fn new(name: &str) -> Scratch {
                let name = format!("crowbar-program-{name}-{}", std::process::id());
                let dir = std::env::temp_dir().join(name);
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                Scratch(dir.canonicalize().unwrap())
            }

            fn program(&self, text: &str) -> PathBuf {
                let (new, at) = (self.0.join("new"), self.0.join("crowbar"));
                std::fs::write(&new, text).unwrap();
                set_mode(&new, 0o755);
                std::fs::rename(&new, &at).unwrap();
                at
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn set_mode(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        /// As an upgrade does it. An open file stands in for the program
        /// running: /proc names both the same way.
        #[test]
        fn after_an_upgrade_the_new_program_is_started() {
            let dir = Scratch::new("upgrade");
            let at = dir.program("old");
            let open = std::fs::File::open(&at).unwrap();
            let running = PathBuf::from(format!("/proc/self/fd/{}", open.as_raw_fd()));
            let called = || std::fs::read_link(&running).unwrap();
            assert_eq!(again(&called(), &running).unwrap(), at);
            dir.program("new");
            assert!(called().to_string_lossy().ends_with(" (deleted)"));
            assert_eq!(again(&called(), &running).unwrap(), at);
            // Somebody's file with the name the system gives is not it.
            std::fs::write(called(), "x").unwrap();
            set_mode(&called(), 0o755);
            assert_eq!(again(&called(), &running).unwrap(), at);
            // Nothing there: the installed one, or it says so.
            std::fs::remove_file(&at).unwrap();
            match again(&called(), &running) {
                Ok(found) => assert!(INSTALLED.iter().any(|i| Path::new(i) == found)),
                Err(e) => assert!(e.to_string().contains(&*at.to_string_lossy()), "{e}"),
            }
        }

        #[test]
        fn root_runs_nothing_others_can_write() {
            let us = (1000, 1000);
            let can = |owner, group, mode, dir| others_can_change(owner, group, mode, dir, us);
            assert!(!can(0, 0, 0o755, false), "a package's");
            assert!(!can(0, 0, 0o775, true));
            assert!(!can(1000, 1000, 0o775, false), "ours, our group");
            assert!(can(1000, 100, 0o775, false), "a group with others in it");
            assert!(others_can_change(1000, 100, 0o775, false, (1000, 100)));
            assert!(can(1001, 1001, 0o755, false), "another user's");
            assert!(can(1000, 1000, 0o757, true));
            assert!(!can(0, 0, 0o1777, true), "/tmp");
            assert!(can(0, 0, 0o1777, false), "sticky says nothing of a file");
        }

        #[test]
        fn a_program_in_a_shared_folder_is_not_run_as_root() {
            let dir = Scratch::new("shared");
            let at = dir.program("x");
            let named = |e: io::Error, part: &Path| {
                e.to_string()
                    .contains(&format!("change {}", part.display()))
            };
            if unshared(&at).is_err() {
                return; // The folder for temporary files is itself shared.
            }
            assert_eq!(unshared(&at).unwrap(), at);
            set_mode(&at, 0o777);
            assert!(named(unshared(&at).unwrap_err(), &at));
            set_mode(&at, 0o755);
            set_mode(&dir.0, 0o777);
            assert!(named(unshared(&at).unwrap_err(), &dir.0));
            // Nor through a link from a folder that is fine.
            let own = Scratch::new("own");
            let link = own.0.join("crowbar");
            std::os::unix::fs::symlink(&at, &link).unwrap();
            assert!(named(unshared(&link).unwrap_err(), &dir.0));
        }
    }
}
