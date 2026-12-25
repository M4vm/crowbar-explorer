//! Parallel recursive folder sizes.
//!
//! One rayon task per subfolder: a thread lists a folder, spawns a task for each
//! subfolder it finds, and idle threads steal queued tasks from busy ones. Each
//! task adds its folder's totals to shared atomics once, not once per file.

#[cfg(target_os = "linux")]
use crate::mounts::Mounts;
use crate::{ControlFlow, Lister};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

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

/// Totals the folder tree under `root` in parallel, on threads of its own
/// ([`on_walk_threads`]).
///
/// Never follows links (symlinks, junctions), so it cannot loop and counts each
/// file once. On Linux network shares below `root` are not entered (one that
/// hangs would never end), nor are `/proc` and the like; `root` itself may be
/// on one. Blocks until done: call it from a background thread, never the UI.
///
/// Errors if `root` itself cannot be listed, or with `ErrorKind::Interrupted` if
/// `cancel` was set before the walk finished.
pub fn folder_size(
    lister: &dyn Lister,
    root: &Path,
    cancel: &AtomicBool,
) -> io::Result<FolderSize> {
    on_walk_threads(|| folder_size_here(lister, root, cancel))?
}

/// [`folder_size`] on the current rayon pool: for the benchmark, which runs
/// it inside `ThreadPool::install` to choose the number of threads.
pub fn folder_size_here(
    lister: &dyn Lister,
    root: &Path,
    cancel: &AtomicBool,
) -> io::Result<FolderSize> {
    #[cfg(target_os = "linux")]
    {
        let mounts = crate::mounts::Mounts::read();
        // Links resolved, so that mount points are met by their own path.
        let root = std::fs::canonicalize(root)?;
        let outside = mounts.outside(&root);
        folder_size_skipping(lister, &root, &|dir| outside.contains(&dir), cancel)
    }
    #[cfg(not(target_os = "linux"))]
    folder_size_skipping(lister, root, &|_| false, cancel)
}

fn folder_size_skipping(
    lister: &dyn Lister,
    root: &Path,
    skip: Skip<'_>,
    cancel: &AtomicBool,
) -> io::Result<FolderSize> {
    let totals = Totals::default();
    rayon::scope(|s| visit(s, lister, root.to_path_buf(), &totals, skip, cancel))?;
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

/// A file or folder of a [`SizeTree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeItem {
    /// Its folder's place in the list: always before it (the first item is
    /// the folder walked, and its own parent).
    pub parent: u32,
    pub name: OsString,
    pub is_dir: bool,
    /// A file's size, or everything below a folder.
    pub size: u64,
}

/// Everything below a folder with its size, but for the smaller files of
/// folders with very many: those only count in the folder's total.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SizeTree {
    pub items: Vec<TreeItem>,
    /// Folders that could not be listed.
    pub unread: u64,
}

/// The files of one folder a [`SizeTree`] names: its largest.
const NAMED_FILES: usize = 2_000;

/// Walks everything below `root` for a map of its sizes, where no index has
/// them. `seen` counts the files and folders met so far. Links are not
/// followed, and other file systems mounted below `root` are not entered.
/// Blocks until done, on threads of its own ([`on_walk_threads`]).
pub fn size_tree(
    lister: &dyn Lister,
    root: &Path,
    seen: &AtomicU64,
    cancel: &AtomicBool,
) -> io::Result<SizeTree> {
    #[cfg(target_os = "linux")]
    {
        let root = std::fs::canonicalize(root)?;
        size_tree_among(&Mounts::read(), lister, &root, seen, cancel)
    }
    #[cfg(not(target_os = "linux"))]
    size_tree_skipping(lister, root, &|_| false, NAMED_FILES, seen, cancel)
}

/// [`size_tree`] of a `root` with its links resolved.
#[cfg(target_os = "linux")]
fn size_tree_among(
    mounts: &Mounts,
    lister: &dyn Lister,
    root: &Path,
    seen: &AtomicU64,
    cancel: &AtomicBool,
) -> io::Result<SizeTree> {
    size_tree_skipping(
        lister,
        root,
        &|dir| mounts.is_foreign_mount(dir),
        NAMED_FILES,
        seen,
        cancel,
    )
}

/// What the tasks of a [`size_tree`] share.
struct Growing<'s> {
    lister: &'s dyn Lister,
    skip: Skip<'s>,
    /// The most files named in one folder.
    named: usize,
    seen: &'s AtomicU64,
    cancel: &'s AtomicBool,
    items: Mutex<Vec<TreeItem>>,
    unread: AtomicU64,
}

fn size_tree_skipping(
    lister: &dyn Lister,
    root: &Path,
    skip: Skip<'_>,
    named: usize,
    seen: &AtomicU64,
    cancel: &AtomicBool,
) -> io::Result<SizeTree> {
    let top = TreeItem {
        parent: 0,
        name: OsString::new(),
        is_dir: true,
        size: 0,
    };
    let growing = Growing {
        lister,
        skip,
        named,
        seen,
        cancel,
        items: Mutex::new(vec![top]),
        unread: AtomicU64::new(0),
    };
    on_walk_threads(|| rayon::scope(|s| grow(s, &growing, root.to_path_buf(), 0)))??;
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "size map cancelled",
        ));
    }
    let mut items = growing
        .items
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    // Folders come before what is in them: from the end, each total is
    // complete when it is added to the folder above.
    for at in (1..items.len()).rev() {
        if items[at].is_dir {
            let (above, size) = (items[at].parent as usize, items[at].size);
            items[above].size += size;
        }
    }
    Ok(SizeTree {
        items,
        unread: growing.unread.into_inner(),
    })
}

/// Lists the folder that is item `at`, adds what is in it, and spawns a task
/// per subfolder. The folder's own size is that of its files, for now.
fn grow<'s>(scope: &rayon::Scope<'s>, g: &'s Growing<'s>, dir: PathBuf, at: u32) -> io::Result<()> {
    let (mut files, mut folders) = (Vec::new(), Vec::new());
    let mut bytes = 0u64;
    let listed = g.lister.list_in_walk(&dir, &mut |batch| {
        g.seen.fetch_add(batch.len() as u64, Ordering::Relaxed);
        for entry in batch {
            if !entry.is_dir {
                bytes += entry.size;
                files.push((entry.size, entry.name));
            } else if !entry.link {
                folders.push(entry.name);
            }
        }
        if g.cancel.load(Ordering::Relaxed) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    if g.cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    files.sort_unstable_by_key(|&(size, _)| std::cmp::Reverse(size));
    files.truncate(g.named);
    let first = {
        let mut items = g.items.lock().unwrap_or_else(PoisonError::into_inner);
        items[at as usize].size = bytes;
        let item = |name, is_dir, size| TreeItem {
            parent: at,
            name,
            is_dir,
            size,
        };
        items.extend(
            files
                .into_iter()
                .map(|(size, name)| item(name, false, size)),
        );
        let first = items.len();
        items.extend(folders.iter().map(|name| item(name.clone(), true, 0)));
        first as u32
    };
    for (sub, name) in (first..).zip(folders) {
        let dir = dir.join(name);
        if (g.skip)(&dir) {
            continue;
        }
        scope.spawn(move |s| {
            if grow(s, g, dir, sub).is_err() {
                g.unread.fetch_add(1, Ordering::Relaxed);
            }
        });
    }
    listed
}

/// The most threads one walk gets: more than this was not measured.
const WALK_THREADS: usize = 12;

/// Runs `work`, a walk the user waits for, with threads of its own for the
/// rayon calls in it. Not rayon's global pool, which the UI thread waits for
/// when it filters or sorts: a walk would hold it up to its end. Nor a pool
/// shared with other walks: rayon starts new work only once the work before
/// it is done, so a long walk (or a disk that hangs) would hold up all others.
/// The threads end with the walk; starting them takes well under a millisecond.
pub fn on_walk_threads<T: Send>(work: impl FnOnce() -> T + Send) -> io::Result<T> {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(cores.min(WALK_THREADS))
        .thread_name(|i| format!("crowbar-walk-{i}"))
        .build()
        .map_err(io::Error::other)?;
    Ok(pool.install(work))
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
            .thread_name(|i| format!("crowbar-sizes-{i}"))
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
    lister.list_in_walk(root, &mut |batch| {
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
    let result = lister.list_in_walk(&dir, &mut |batch| {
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

    #[test]
    fn a_size_tree_adds_up_and_names_the_largest() {
        let root = tree("sizetree");
        let (seen, no) = (AtomicU64::new(0), AtomicBool::new(false));
        let lister = crate::default_lister();
        let all = &|_: &Path| false;
        let got = size_tree_skipping(lister.as_ref(), &root, all, 200, &seen, &no).unwrap();
        assert_eq!((got.items[0].size, got.unread), (EXPECTED.bytes, 0));
        assert_eq!(seen.into_inner(), EXPECTED.files + EXPECTED.dirs);
        let find = |name: &str| {
            let at = got.items.iter().position(|i| i.name == name).unwrap();
            (at as u32, &got.items[at])
        };
        let (a, b, c) = (find("a"), find("b"), find("c"));
        assert_eq!((a.1.size, b.1.size, c.1.size), (635, 605, 5));
        assert_eq!((b.1.parent, c.1.parent), (a.0, b.0));
        // 600 files of a byte in b: only some are named, all are counted.
        let named = got.items.iter().filter(|i| i.parent == b.0 && !i.is_dir);
        assert_eq!(named.count(), 200);
        for (at, item) in got.items.iter().enumerate().skip(1) {
            assert!((item.parent as usize) < at);
        }
        let stopped = AtomicBool::new(true);
        let err = size_tree(lister.as_ref(), &root, &AtomicU64::new(0), &stopped).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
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

    /// The size of `/` does not hold what `/proc` says it has, but what was
    /// asked for by name is entered.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folders_size_leaves_out_proc_below_it() {
        /// `/` with three folders, each with a file.
        struct Few(Mutex<Vec<PathBuf>>);
        impl Lister for Few {
            fn name(&self) -> &'static str {
                "few"
            }
            fn list(&self, dir: &Path, sink: &mut crate::Sink<'_>) -> io::Result<()> {
                self.0.lock().unwrap().push(dir.to_path_buf());
                let entry = |name: &str, is_dir| crate::Entry {
                    name: name.into(),
                    is_dir,
                    size: if is_dir { 0 } else { 1 },
                    modified: None,
                    hidden: false,
                    link: false,
                    cloud: false,
                };
                let entries = if dir == Path::new("/") {
                    vec![entry("proc", true), entry("a", true), entry("b", true)]
                } else {
                    vec![entry("file", false)]
                };
                let _ = sink(entries);
                Ok(())
            }
        }
        let few = Few(Mutex::default());
        let no = AtomicBool::new(false);
        let all = folder_size(&few, Path::new("/"), &no).unwrap();
        assert_eq!((all.bytes, all.dirs, all.errors), (2, 3, 0));
        let proc = PathBuf::from("/proc");
        assert!(!few.0.lock().unwrap().contains(&proc));
        assert_eq!(folder_size(&few, &proc, &no).unwrap().bytes, 1);
    }

    /// Maps of a share that hangs, one after another, leave threads for the
    /// sizes of a local folder.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_share_that_hangs_does_not_stop_other_sizes() {
        /// Hangs until the test ends.
        struct Dead(
            crossbeam_channel::Receiver<()>,
            crossbeam_channel::Sender<()>,
        );
        impl Lister for Dead {
            fn name(&self) -> &'static str {
                "dead"
            }
            fn list(&self, _: &Path, _: &mut crate::Sink<'_>) -> io::Result<()> {
                let _ = self.1.send(());
                let _ = self.0.recv();
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        let root = tree("deadshare");
        let (end, ended) = crossbeam_channel::bounded::<()>(0);
        let (hung, hanging) = crossbeam_channel::unbounded();
        let walks: Vec<_> = (0..SIZE_THREADS)
            .map(|_| {
                let dead = Dead(ended.clone(), hung.clone());
                std::thread::spawn(move || {
                    let mounts = Mounts::parse(b"nas:/x /mnt/nas nfs4 rw 0 0\n");
                    let (seen, no) = (AtomicU64::new(0), AtomicBool::new(false));
                    size_tree_among(&mounts, &dead, Path::new("/mnt/nas/a"), &seen, &no)
                })
            })
            .collect();
        let wait = std::time::Duration::from_secs(20);
        for _ in &walks {
            hanging.recv_timeout(wait).unwrap();
        }
        let (done, sized) = crossbeam_channel::bounded(1);
        let at = root.clone();
        std::thread::spawn(move || {
            let lister = crate::default_lister();
            let _ = done.send(child_sizes(lister.as_ref(), &at, &AtomicBool::new(false)));
        });
        let got = sized.recv_timeout(wait);
        drop(end);
        for walk in walks {
            assert!(walk.join().unwrap().is_err());
        }
        assert_eq!(got.unwrap().unwrap().total, EXPECTED.bytes);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn single_thread_pool_gives_the_same_totals() {
        let root = tree("onethread");
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let no = AtomicBool::new(false);
        let got = pool.install(|| folder_size_here(crate::default_lister().as_ref(), &root, &no));
        assert_eq!(got.unwrap(), EXPECTED);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Lists as the default does, noting which threads it ran on.
    struct Noting(Box<dyn Lister>, Mutex<Vec<String>>);

    impl Lister for Noting {
        fn name(&self) -> &str {
            "noting"
        }

        fn list(&self, dir: &Path, sink: &mut crate::Sink<'_>) -> io::Result<()> {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("unnamed").to_owned();
            self.1.lock().unwrap().push(name);
            self.0.list(dir, sink)
        }
    }

    /// The UI thread waits for rayon's shared threads, and the sizes shown
    /// for those of [`child_sizes`]: a long walk runs on neither.
    #[test]
    fn long_walks_run_on_threads_of_their_own() {
        let root = tree("threads");
        let no = AtomicBool::new(false);
        let lister = Noting(crate::default_lister(), Mutex::default());
        let ran_on = || std::mem::take(&mut *lister.1.lock().unwrap());
        folder_size(&lister, &root, &no).unwrap();
        let sized = ran_on();
        size_tree(&lister, &root, &AtomicU64::new(0), &no).unwrap();
        let mapped = ran_on();
        for threads in [sized, mapped] {
            assert_eq!(threads.len(), 5, "each folder once");
            let own = |t: &String| t.starts_with("crowbar-walk-");
            assert!(threads.iter().all(own), "{threads:?}");
        }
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
