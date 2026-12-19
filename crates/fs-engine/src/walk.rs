//! Parallel recursive folder sizes.
//!
//! One rayon task per subfolder: a thread lists a folder, spawns a task for each
//! subfolder it finds, and idle threads steal queued tasks from busy ones. Each
//! task adds its folder's totals to shared atomics once, not once per file.

use crate::{ControlFlow, Lister};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;

/// Totals for a folder tree. The root folder itself is not counted in `dirs`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FolderSize {
    /// Sum of file sizes (logical size, not size on disk).
    pub bytes: u64,
    pub files: u64,
    /// Subfolders, including links to folders (which are counted, not entered).
    pub dirs: u64,
    /// Subfolders that could not be listed (access denied, deleted meanwhile...).
    /// Whatever they contain is missing from the totals.
    pub errors: u64,
}

#[derive(Default)]
struct Totals {
    bytes: AtomicU64,
    files: AtomicU64,
    dirs: AtomicU64,
    errors: AtomicU64,
}

impl Totals {
    fn add(&self, bytes: u64, files: u64, dirs: u64) {
        // Relaxed: these are independent counters, read only after the scope ends.
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.files.fetch_add(files, Ordering::Relaxed);
        self.dirs.fetch_add(dirs, Ordering::Relaxed);
    }

    fn snapshot(&self) -> FolderSize {
        FolderSize {
            bytes: self.bytes.load(Ordering::Relaxed),
            files: self.files.load(Ordering::Relaxed),
            dirs: self.dirs.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }
}

/// Totals the folder tree under `root` in parallel on the current rayon pool
/// (run it inside `ThreadPool::install` to choose the pool).
///
/// Never follows links (symlinks, junctions), so it cannot loop and counts each
/// file once. Blocks until done: call it from a background thread, never the UI.
///
/// Errors if `root` itself cannot be listed, or with `ErrorKind::Interrupted` if
/// `cancel` was set before the walk finished.
pub fn folder_size(
    lister: &dyn Lister,
    root: &Path,
    cancel: &AtomicBool,
) -> io::Result<FolderSize> {
    let totals = Totals::default();
    rayon::scope(|s| visit(s, lister, root.to_path_buf(), &totals, &|_| false, cancel))?;
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "folder size cancelled",
        ));
    }
    Ok(totals.snapshot())
}

/// A folder's total and that of each folder in it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChildSizes {
    /// Everything under the folder, in bytes.
    pub total: u64,
    /// Each subfolder's total; none where it was not sized (not allowed to
    /// list it, or not on a disk of this computer). Links are left out.
    pub folders: Vec<(OsString, Option<u64>)>,
}

/// The size of each folder in `root`, by walking: what the details view
/// shows where no index keeps the totals.
///
/// Stays on local disks: network shares, FUSE mounts and `/proc`-like
/// filesystems are not entered, and `root` being on one is
/// `ErrorKind::Unsupported`. Runs on a small thread pool of its own, so long
/// walks do not hold up other parallel work. Blocks until done; otherwise
/// as [`folder_size`].
pub fn child_sizes(
    lister: &dyn Lister,
    root: &Path,
    cancel: &AtomicBool,
) -> io::Result<ChildSizes> {
    #[cfg(target_os = "linux")]
    {
        let mounts = crate::mounts::Mounts::read();
        // Links resolved, so that mount points are met by their own path.
        let root = std::fs::canonicalize(root)?;
        if !mounts.is_local(&root) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "not on a disk of this computer",
            ));
        }
        child_sizes_skipping(lister, &root, &|dir| mounts.is_foreign_mount(dir), cancel)
    }
    #[cfg(not(target_os = "linux"))]
    child_sizes_skipping(lister, root, &|_| false, cancel)
}

/// Threads for [`child_sizes`]: enough to keep an SSD busy, few enough to
/// leave the rest of the computer alone.
const SIZE_THREADS: usize = 4;

fn size_pool() -> io::Result<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads(cores.min(SIZE_THREADS))
            .thread_name(|i| format!("crowbar-walk-{i}"))
            .build()
            .ok()
    })
    .as_ref()
    .ok_or_else(|| io::Error::other("cannot start the threads that add up sizes"))
}

fn child_sizes_skipping(
    lister: &dyn Lister,
    root: &Path,
    skip: Skip<'_>,
    cancel: &AtomicBool,
) -> io::Result<ChildSizes> {
    let mut total = 0;
    let mut names = Vec::new();
    lister.list(root, &mut |batch| {
        for entry in batch {
            if !entry.is_dir {
                total += entry.size;
            } else if !entry.link {
                names.push(entry.name);
            }
        }
        ControlFlow::Continue(())
    })?;
    // None once a folder itself could not be listed.
    let sums: Vec<(Totals, AtomicBool)> = names.iter().map(|_| Default::default()).collect();
    size_pool()?.scope(|s| {
        for (name, (totals, unknown)) in names.iter().zip(&sums) {
            let dir = root.join(name);
            s.spawn(move |s| {
                if skip(&dir) || visit(s, lister, dir, totals, skip, cancel).is_err() {
                    unknown.store(true, Ordering::Relaxed);
                }
            });
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "folder sizes cancelled",
        ));
    }
    let folders: Vec<_> = names
        .into_iter()
        .zip(sums)
        .map(|(name, (totals, unknown))| {
            let known = !unknown.into_inner();
            (name, known.then(|| totals.snapshot().bytes))
        })
        .collect();
    total += folders.iter().filter_map(|(_, size)| *size).sum::<u64>();
    Ok(ChildSizes { total, folders })
}

/// Says which folders not to enter.
type Skip<'s> = &'s (dyn Fn(&Path) -> bool + Sync);

/// Lists one folder, adds its files to `totals`, and spawns a task per subfolder.
fn visit<'s>(
    scope: &rayon::Scope<'s>,
    lister: &'s dyn Lister,
    dir: PathBuf,
    totals: &'s Totals,
    skip: Skip<'s>,
    cancel: &'s AtomicBool,
) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    let (mut bytes, mut files, mut dirs) = (0u64, 0u64, 0u64);
    let result = lister.list(&dir, &mut |batch| {
        for entry in batch {
            if !entry.is_dir {
                files += 1;
                bytes += entry.size;
                continue;
            }
            dirs += 1;
            if !entry.link {
                let sub = dir.join(&entry.name);
                if skip(&sub) {
                    continue;
                }
                scope.spawn(move |s| {
                    if visit(s, lister, sub, totals, skip, cancel).is_err() {
                        totals.errors.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        }
        if cancel.load(Ordering::Relaxed) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    totals.add(bytes, files, dirs);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listers;
    use std::fs;

    fn tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("crowbar-walk-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("top.bin"), [0u8; 7]).unwrap();
        fs::write(root.join("a/one.bin"), [0u8; 10]).unwrap();
        fs::write(root.join("a/two.bin"), [0u8; 20]).unwrap();
        fs::write(root.join("a/b/c/deep.bin"), [0u8; 5]).unwrap();
        for i in 0..600 {
            fs::write(root.join(format!("a/b/f{i}")), [0u8; 1]).unwrap();
        }
        root
    }

    const EXPECTED: FolderSize = FolderSize {
        bytes: 7 + 10 + 20 + 5 + 600,
        files: 4 + 600,
        dirs: 4, // a, a/b, a/b/c, empty
        errors: 0,
    };

    #[test]
    fn totals_match_for_every_backend() {
        let root = tree("totals");
        let no = AtomicBool::new(false);
        for lister in listers() {
            let got = folder_size(lister.as_ref(), &root, &no).unwrap();
            assert_eq!(got, EXPECTED, "{}", lister.name());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn each_subfolder_gets_its_own_total() {
        let root = tree("children");
        let lister = crate::default_lister();
        let no = AtomicBool::new(false);
        let mut got = child_sizes(lister.as_ref(), &root, &no).unwrap();
        got.folders.sort();
        assert_eq!(got.total, EXPECTED.bytes);
        assert_eq!(
            got.folders,
            [("a".into(), Some(635)), ("empty".into(), Some(0))]
        );
        // A skipped folder has no size, at the top or deeper down.
        let skip = |p: &Path| p.ends_with("empty") || p.ends_with("a/b");
        let mut got = child_sizes_skipping(lister.as_ref(), &root, &skip, &no).unwrap();
        got.folders.sort();
        assert_eq!(got.total, 37);
        assert_eq!(
            got.folders,
            [("a".into(), Some(30)), ("empty".into(), None)]
        );
        let stopped = child_sizes(lister.as_ref(), &root, &AtomicBool::new(true));
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
        fs::remove_dir_all(&root).unwrap();
    }

    /// `/proc` is no disk: not sized itself, nor in the folder above it.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_is_not_sized() {
        let no = AtomicBool::new(false);
        let lister = crate::default_lister();
        let err = child_sizes(lister.as_ref(), Path::new("/proc/self"), &no).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn single_thread_pool_gives_the_same_totals() {
        let root = tree("onethread");
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let no = AtomicBool::new(false);
        let got = pool.install(|| folder_size(crate::default_lister().as_ref(), &root, &no));
        assert_eq!(got.unwrap(), EXPECTED);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_root_is_an_error_and_cancel_is_interrupted() {
        let lister = crate::default_lister();
        let missing = std::env::temp_dir().join("crowbar-walk-does-not-exist");
        assert!(folder_size(lister.as_ref(), &missing, &AtomicBool::new(false)).is_err());

        let root = tree("cancel");
        let err = folder_size(lister.as_ref(), &root, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        fs::remove_dir_all(&root).unwrap();
    }

    /// A junction back to the root would loop forever if followed.
    #[cfg(windows)]
    #[test]
    fn junctions_are_counted_not_followed() {
        let root = tree("junction");
        // cmd's mklink needs backslashes, so build the path one part at a time.
        let link = root.join("a").join("b").join("loop");
        crate::tests::make_junction(&link, &root);
        let no = AtomicBool::new(false);
        for lister in listers() {
            let got = folder_size(lister.as_ref(), &root, &no).unwrap();
            let expected = FolderSize {
                dirs: EXPECTED.dirs + 1,
                ..EXPECTED
            };
            assert_eq!(got, expected, "{}", lister.name());
        }
        // Remove the junction first so remove_dir_all cannot wander through it.
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }
}
