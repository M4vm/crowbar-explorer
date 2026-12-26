//! Filesystem engine: fast directory listing, background streaming, folder sizes
//! and file operations.
//!
//! Every backend implements [`Lister`] and returns the same [`Entry`] type, so the
//! benchmark can compare them fairly and the UI never cares which one is in use.
//!
//! Backends (fastest first; see docs/BENCHMARKS.md):
//! - [`NtQueryLister`] (Windows): `NtQueryDirectoryFile` + `FileFullDirectoryInformation`
//!   into a buffer of a chosen size. The default, with a 64 KB buffer.
//! - [`FindFirstLister`] (Windows): `FindFirstFileExW` + `FindExInfoBasic` +
//!   `FIND_FIRST_EX_LARGE_FETCH`.
//! - [`StdLister`]: portable baseline using `std::fs::read_dir`.
//!
//! On top of any backend:
//! - [`list_in_background`]: lists on its own thread and streams batches over a
//!   channel, cancelled when the [`Listing`] is dropped.
//! - [`folder_size`]: parallel, work-stealing recursive size of a folder tree.
//!
//! [`watch_folder`] reports when a folder changes, so a UI can re-list it.
//!
//! [`FileOps`] runs copy, move, delete (Recycle Bin or permanent), rename, new
//! folder and open on its own thread, through the Windows shell; [`CopyQueue`]
//! copies and moves with pause, resume and verify. [`locks`] finds the
//! programs using a file. [`rename`] renames many items by rules (regular
//! expressions, counters, case), with a preview. [`archive`] lists ZIP, 7z, RAR and
//! TAR files as folders and extracts from them.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub use std::ops::ControlFlow;

/// Whether this process runs as root (Linux). Programs are then not
/// started: they would run as root too ([`Op::Open`] and the like fail).
pub fn is_root() -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: no arguments, and it cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Opens the regular file at `path` for reading; a link is followed.
///
/// Every file of the user's is opened with this. On Linux opening a named
/// pipe waits until a program writes to it, perhaps forever, and opening a
/// device can do something: `O_NONBLOCK` does not wait, and what was opened
/// is asked, not the path before it, which may be something else by then.
pub fn open_regular(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    #[cfg(target_os = "linux")]
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
pub mod accent;
pub mod apps;
pub mod archive;
#[cfg(target_os = "linux")]
mod clock;
mod disk;
#[cfg(windows)]
mod find_first;
#[cfg(unix)]
pub mod icon_theme;
#[cfg(target_os = "linux")]
mod index_mounts;
#[cfg_attr(windows, allow(dead_code))]
mod links;
pub mod locks;
#[cfg(target_os = "linux")]
mod mounts;
#[cfg(windows)]
mod ntquery;
mod ops;
#[cfg(target_os = "linux")]
pub mod properties;
mod queue;
#[cfg(target_os = "linux")]
mod readers;
#[cfg(any(windows, test))]
pub mod recycle_bin;
pub mod rename;
mod stream;
pub mod templates;
#[cfg(target_os = "linux")]
pub mod trash;
pub mod uri;
#[cfg(target_os = "linux")]
mod volumes;
mod walk;
mod watch;
#[cfg(windows)]
mod win;

#[cfg(target_os = "linux")]
pub use clock::{local_date_time, local_time, long_date, time_of_day};
#[cfg(target_os = "linux")]
pub use disk::disk_space;
pub use disk::is_spinning_root;
#[cfg(windows)]
pub use find_first::FindFirstLister;
#[cfg(target_os = "linux")]
pub use index_mounts::IndexMounts;
#[cfg(not(windows))]
pub use links::leads_to_folder;
#[cfg(target_os = "linux")]
pub use mounts::{
    disks, mount, mounts_stamp, network_share, other_disks, shares, unmounted, Disk, Mounts, Share,
    Unmounted,
};
#[cfg(windows)]
pub use ntquery::NtQueryLister;
#[cfg(windows)]
pub use ops::shell_path;
pub use ops::{BinItem, FileOps, How, Op, OpEvent, OpId, OpsOptions};
pub use queue::{
    CopyQueue, JobId, JobView, JobWatch, Kind as CopyKind, Outcome as CopyOutcome,
    Phase as CopyPhase, Problem as CopyProblem,
};
pub use stream::{list_in_background, ListEvent, Listing};
#[cfg(target_os = "linux")]
pub use volumes::Volumes;
pub use walk::{
    child_sizes, folder_size, folder_size_here, on_walk_threads, size_tree, ChildSizes, FolderSize,
    SizeTree, TreeItem,
};
pub use watch::{watch_folder, WatchEvent, Watcher};

/// One directory entry, with all the metadata the details view needs.
///
/// Backends must fill everything from the listing call itself: no extra
/// per-file metadata syscalls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    /// True for folders, including links to folders (as Explorer shows them);
    /// on Linux not those to a network share that does not answer.
    pub is_dir: bool,
    /// Size in bytes. Zero for directories (folder sizes come from [`folder_size`]).
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    /// A symlink, junction or other link to somewhere else. Walkers must not
    /// descend into it: a junction can point at its own parent and loop forever.
    pub link: bool,
    /// The file's data is not on this disk (a OneDrive or other cloud
    /// placeholder, or an offline file): reading it would start a download.
    /// Nothing may open it for its contents (thumbnails, previews, hashes).
    pub cloud: bool,
    /// The name to show, where it is not the item's own: in Windows' Recycle
    /// Bin (see `recycle_bin`). `name` stays what its path is made of.
    pub shown: Option<Box<OsString>>,
}

/// Whether Windows file attributes mark a file whose data is elsewhere:
/// recall on data access or on open (cloud placeholders), or offline.
pub fn is_cloud(attributes: u32) -> bool {
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x4_0000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    attributes
        & (FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
        != 0
}

/// What a backend hands each batch to. Return [`ControlFlow::Break`] to stop the
/// listing early (the user navigated away); the backend then returns `Ok(())`.
pub type Sink<'a> = dyn FnMut(Vec<Entry>) -> ControlFlow<()> + 'a;

/// A directory listing backend.
pub trait Lister: Send + Sync {
    /// Short name used in benchmark output.
    fn name(&self) -> &str;

    /// List `dir`, handing batches of at most [`BATCH_SIZE`] entries to `sink` as
    /// they arrive. `.` and `..` are never included.
    ///
    /// Streaming in batches lets the UI show the first rows within milliseconds.
    fn list(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()>;

    /// [`list`](Self::list) for a walk through a whole tree, which enters no
    /// links: one to a folder may come as a file, as finding out takes time.
    /// An item whose details cannot be read makes an error, once all others
    /// are listed.
    fn list_in_walk(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
        self.list(dir, sink)
    }

    /// Convenience: collect the whole listing.
    fn list_all(&self, dir: &Path) -> io::Result<Vec<Entry>> {
        let mut out = Vec::new();
        self.list(dir, &mut |batch| {
            out.extend(batch);
            ControlFlow::Continue(())
        })?;
        Ok(out)
    }
}

/// How many entries a backend should hand over per batch.
pub const BATCH_SIZE: usize = 512;

/// Groups entries into batches of [`BATCH_SIZE`] for a sink. Every backend uses it,
/// so batching and early stop behave the same everywhere.
pub(crate) struct Batcher<'a, 's> {
    batch: Vec<Entry>,
    sink: &'a mut Sink<'s>,
}

impl<'a, 's> Batcher<'a, 's> {
    pub(crate) fn new(sink: &'a mut Sink<'s>) -> Self {
        Self {
            batch: Vec::with_capacity(BATCH_SIZE),
            sink,
        }
    }

    /// Adds one entry; hands over a full batch. `Break` means stop listing.
    pub(crate) fn push(&mut self, entry: Entry) -> ControlFlow<()> {
        self.batch.push(entry);
        if self.batch.len() < BATCH_SIZE {
            return ControlFlow::Continue(());
        }
        let full = std::mem::replace(&mut self.batch, Vec::with_capacity(BATCH_SIZE));
        (self.sink)(full)
    }

    /// Hands over what there is, before something that may take a while.
    fn flush(&mut self) -> ControlFlow<()> {
        if self.batch.is_empty() {
            return ControlFlow::Continue(());
        }
        (self.sink)(std::mem::take(&mut self.batch))
    }

    /// Hands over the last, partial batch.
    pub(crate) fn finish(mut self) {
        if !self.batch.is_empty() {
            let _ = (self.sink)(std::mem::take(&mut self.batch));
        }
    }
}

/// Portable baseline. Note: `DirEntry::metadata()` costs an extra syscall per file
/// on some platforms, which is exactly what the Windows backends avoid. On Linux
/// a few threads make them for a large folder on a local disk.
pub struct StdLister;

impl Lister for StdLister {
    fn name(&self) -> &str {
        "std::fs::read_dir"
    }

    fn list(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
        #[cfg(not(windows))]
        {
            let links = links::Links::of(dir);
            std_list(dir, &links.shares_here(), Some(&links), sink)
        }
        #[cfg(windows)]
        self.list_in_walk(dir, sink)
    }

    fn list_in_walk(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        let shares = mounts::shares_in(dir);
        #[cfg(not(target_os = "linux"))]
        let shares = Vec::new();
        std_list(dir, &shares, None, sink)
    }
}

/// `shares`: the names in `dir` that are not looked at. They are network
/// shares, and one that hangs would hold up the listing of the folder it is
/// mounted in. They have no date. `links` finds out which links lead to
/// folders; none in a walk ([`Lister::list_in_walk`]).
fn std_list(
    dir: &Path,
    shares: &[OsString],
    links: Option<&links::Links>,
    sink: &mut Sink<'_>,
) -> io::Result<()> {
    let mut rows = Rows {
        batcher: Batcher::new(sink),
        waiting: Vec::new(),
        asked: Vec::new(),
        unread: None,
    };
    let look = |item: std::fs::DirEntry| look_at(&item, shares, links);
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut names = std::fs::read_dir(dir)?;
    #[cfg(target_os = "linux")]
    if let Some(links) = links {
        // The first rows, all of a small folder's, as fast as can be.
        for item in names.by_ref().take(BATCH_SIZE) {
            if rows.take(look(item?)).is_break() {
                return Ok(());
            }
        }
        if links.on_local_disk() {
            if readers::in_order(names, look, |found| rows.take(found))?.is_break() {
                return Ok(());
            }
            return rows.finish();
        }
    }
    for item in names {
        if rows.take(look(item?)).is_break() {
            return Ok(());
        }
    }
    rows.finish()
}

/// What looking at one item gave.
enum Found {
    Item(Entry),
    /// In a walk: its details could not be read.
    Unread(Entry, io::Error),
    /// Deleted since its name was read.
    Gone,
    /// A link into a network share and what to ask about it, when all else is
    /// listed. Boxed: rare, and the others are moved faster without its size.
    OnShare(Box<(Entry, (PathBuf, PathBuf))>),
}

/// What the listing shows of `item`; see [`std_list`] for the rest. On Linux
/// it runs on several threads at once for a large folder.
fn look_at(item: &std::fs::DirEntry, shares: &[OsString], links: Option<&links::Links>) -> Found {
    let name = item.file_name();
    if shares.contains(&name) {
        return Found::Item(unknown(item, name));
    }
    // On Windows this comes from the directory listing itself, no extra syscall.
    let meta = match item.metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Found::Gone,
        // In a folder whose names may be read but nothing more (`r--`),
        // or damaged: there all the same.
        Err(e) if links.is_none() => return Found::Unread(unknown(item, name), e),
        Err(_) => return Found::Item(unknown(item, name)),
    };
    let flags = std_flags(&name, &meta);
    let mut entry = Entry {
        name,
        is_dir: flags.is_dir,
        size: if flags.is_dir { 0 } else { meta.len() },
        modified: meta.modified().ok(),
        hidden: flags.hidden,
        link: meta.file_type().is_symlink(),
        cloud: flags.cloud,
        shown: None,
    };
    if let Some(links) = links.filter(|_| entry.link) {
        match links.look(&entry.name) {
            links::Leads::Folder => as_folder(&mut entry),
            links::Leads::Elsewhere => {}
            links::Leads::Share { share, path } => {
                return Found::OnShare(Box::new((entry, (share, path))))
            }
        }
    }
    Found::Item(entry)
}

/// The rows of one listing on their way to the sink.
struct Rows<'a, 's> {
    batcher: Batcher<'a, 's>,
    /// Links into network shares, and what to ask about each.
    waiting: Vec<Entry>,
    asked: Vec<(PathBuf, PathBuf)>,
    /// In a walk: why the details of an item could not be read, the first time.
    unread: Option<io::Error>,
}

impl Rows<'_, '_> {
    fn take(&mut self, found: Found) -> ControlFlow<()> {
        match found {
            Found::Item(entry) => self.batcher.push(entry),
            Found::Unread(entry, e) => {
                self.unread.get_or_insert(e);
                self.batcher.push(entry)
            }
            // The rest is still there.
            Found::Gone => ControlFlow::Continue(()),
            Found::OnShare(link) => {
                let (entry, ask) = *link;
                self.waiting.push(entry);
                self.asked.push(ask);
                ControlFlow::Continue(())
            }
        }
    }

    fn finish(mut self) -> io::Result<()> {
        if !self.waiting.is_empty() {
            if self.batcher.flush().is_break() {
                return Ok(());
            }
            for (mut entry, is_dir) in self.waiting.into_iter().zip(links::ask(&self.asked)) {
                if is_dir {
                    as_folder(&mut entry);
                }
                if self.batcher.push(entry).is_break() {
                    return Ok(());
                }
            }
        }
        self.batcher.finish();
        self.unread.map_or(Ok(()), Err)
    }
}

/// A link that leads to a folder counts as one.
fn as_folder(link: &mut Entry) {
    link.is_dir = true;
    link.size = 0;
}

/// What the listing itself says of `item`, without asking for its details.
fn unknown(item: &std::fs::DirEntry, name: OsString) -> Entry {
    let kind = item.file_type().ok();
    Entry {
        is_dir: kind.is_some_and(|t| t.is_dir()),
        size: 0,
        modified: None,
        hidden: name.as_encoded_bytes().starts_with(b"."),
        link: kind.is_some_and(|t| t.is_symlink()),
        cloud: false,
        name,
        shown: None,
    }
}

struct StdFlags {
    is_dir: bool,
    hidden: bool,
    cloud: bool,
}

/// On Windows, read the attributes like the native backends do, so a junction
/// counts as a directory there too (`Metadata::is_dir` says false for links).
#[cfg(windows)]
fn std_flags(_name: &std::ffi::OsStr, meta: &std::fs::Metadata) -> StdFlags {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    let attrs = meta.file_attributes();
    StdFlags {
        is_dir: attrs & FILE_ATTRIBUTE_DIRECTORY != 0,
        hidden: attrs & FILE_ATTRIBUTE_HIDDEN != 0,
        cloud: is_cloud(attrs),
    }
}

#[cfg(not(windows))]
fn std_flags(name: &std::ffi::OsStr, meta: &std::fs::Metadata) -> StdFlags {
    StdFlags {
        is_dir: meta.is_dir(),
        hidden: name.as_encoded_bytes().starts_with(b"."),
        cloud: false,
    }
}

/// All backends available on this platform. The first one is the default.
///
/// Order, from docs/BENCHMARKS.md: `NtQueryDirectoryFile` 64 KB (fastest overall with
/// early first rows), `FindFirstFileExW` (documented Win32 fallback), the larger
/// `NtQueryDirectoryFile` buffers (kept for benchmarking), then `std` (portable baseline).
pub fn listers() -> Vec<Box<dyn Lister>> {
    vec![
        #[cfg(windows)]
        Box::new(NtQueryLister::new(64 * 1024)),
        #[cfg(windows)]
        Box::new(FindFirstLister),
        #[cfg(windows)]
        Box::new(NtQueryLister::new(256 * 1024)),
        #[cfg(windows)]
        Box::new(NtQueryLister::new(1024 * 1024)),
        Box::new(StdLister),
    ]
}

/// The default backend for this platform (the first of [`listers`]).
pub fn default_lister() -> Box<dyn Lister> {
    #[cfg(windows)]
    return Box::new(NtQueryLister::new(64 * 1024));
    #[cfg(not(windows))]
    return Box::new(StdLister);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Creates a directory junction (no admin rights needed, unlike symlinks).
    #[cfg(windows)]
    pub(crate) fn make_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A pipe nobody writes to is refused, by a link too; not waited for.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_regular_files_are_opened() {
        use std::io::Read;
        let dir = temp_dir("regular");
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        let pipe = dir.join("pipe");
        let mode = rustix::fs::Mode::from_raw_mode(0o600);
        let fifo = rustix::fs::FileType::Fifo;
        rustix::fs::mknodat(rustix::fs::CWD, &pipe, fifo, mode, 0).unwrap();
        std::os::unix::fs::symlink("pipe", dir.join("to pipe")).unwrap();
        std::os::unix::fs::symlink("a.txt", dir.join("to file")).unwrap();

        let (done, opened) = crossbeam_channel::bounded(1);
        let at = dir.clone();
        std::thread::spawn(move || {
            let open = |name: &str| {
                let mut text = String::new();
                open_regular(&at.join(name))?.read_to_string(&mut text)?;
                Ok::<_, io::Error>(text)
            };
            let names = ["a.txt", "to file", "pipe", "to pipe", "."];
            let _ = done.send(names.map(|n| open(n).map_err(|e| e.kind())));
        });
        let not = || Err(io::ErrorKind::InvalidInput);
        assert_eq!(
            opened.recv_timeout(std::time::Duration::from_secs(10)),
            Ok([Ok("hello".into()), Ok("hello".into()), not(), not(), not()])
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Links to folders are folders, the rest are files; a walk need not know.
    #[cfg(target_os = "linux")]
    #[test]
    fn links_to_folders_are_folders() {
        let dir = temp_dir("linkdirs");
        fs::create_dir_all(dir.join("real/sub")).unwrap();
        fs::write(dir.join("file"), b"hello").unwrap();
        let links = [
            ("to folder", "real", true),
            ("to link", "to folder", true),
            ("below a link", "to folder/sub", true),
            ("up and down", "real/../real/./sub", true),
            ("up from a link", "below a link/../sub", true),
            ("itself", ".", true),
            ("absolute", "/usr/../", true),
            ("to file", "file", false),
            ("below a file", "file/x", false),
            ("broken", "nowhere", false),
            ("loop", "loop", false),
        ];
        for (name, target, _) in links {
            std::os::unix::fs::symlink(target, dir.join(name)).unwrap();
        }
        let got = StdLister.list_all(&dir).unwrap();
        for (name, _, is_dir) in links {
            let e = got.iter().find(|e| e.name == name).unwrap();
            assert_eq!((e.is_dir, e.link), (is_dir, true), "{name}");
            assert!(!is_dir || e.size == 0, "{name}");
            assert_eq!(leads_to_folder(&dir.join(name)), is_dir, "{name}");
            // What the kernel says.
            assert_eq!(dir.join(name).is_dir(), is_dir, "{name}");
        }
        // Shown by a link, the folder's own links are found all the same.
        std::os::unix::fs::symlink("../real", dir.join("real/back")).unwrap();
        let by_link = StdLister.list_all(&dir.join("to folder")).unwrap();
        assert!(by_link.iter().all(|e| e.is_dir), "{by_link:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Of a folder with mode `r--` the names show; adding up its sizes fails.
    #[cfg(target_os = "linux")]
    #[test]
    fn names_show_where_nothing_else_may_be_read() {
        use std::os::unix::fs::PermissionsExt;
        if is_root() {
            return; // may read everything
        }
        let dir = temp_dir("namesonly");
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("file"), b"hello").unwrap();
        std::os::unix::fs::symlink("sub", dir.join("link")).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o400)).unwrap();
        let listed = StdLister.list_all(&dir);
        let mut in_walk = 0;
        let walked = StdLister.list_in_walk(&dir, &mut |batch| {
            in_walk += batch.len();
            ControlFlow::Continue(())
        });
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let mut got = listed.unwrap();
        got.sort_by(|a, b| a.name.cmp(&b.name));
        let seen: Vec<_> = got
            .iter()
            .map(|e| (e.name.to_str().unwrap(), e.is_dir, e.link, e.modified))
            .collect();
        let (file, link) = (("file", false, false, None), ("link", false, true, None));
        assert_eq!(seen, [file, link, ("sub", true, false, None)]);
        assert_eq!(in_walk, 3);
        assert_eq!(walked.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The folder a dead share is mounted in is listed all the same.
    #[test]
    fn a_share_is_listed_without_asking_it() {
        let dir = temp_dir("sharelist");
        fs::create_dir(dir.join("nas")).unwrap();
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        let mut got = Vec::new();
        std_list(&dir, &["nas".into()], None, &mut |batch| {
            got.extend(batch);
            ControlFlow::Continue(())
        })
        .unwrap();
        got.sort_by(|a, b| a.name.cmp(&b.name));
        let seen: Vec<_> = got
            .iter()
            .map(|e| (e.is_dir, e.size, e.modified.is_some()))
            .collect();
        assert_eq!(seen, [(false, 5, true), (true, 0, false)]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_backend_sees_the_same_entries() {
        let dir = temp_dir("same");
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        fs::write(dir.join("ünïcødé ✓ 日本.txt"), b"x").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        #[cfg(windows)]
        make_junction(&dir.join("junction"), &dir.join("sub"));
        for i in 0..1500 {
            fs::write(dir.join(format!("f{i}.bin")), b"").unwrap();
        }

        let mut reference: Option<Vec<Entry>> = None;
        for lister in listers() {
            let mut got = lister.list_all(&dir).unwrap();
            got.sort_by(|a, b| a.name.cmp(&b.name));
            let expected = if cfg!(windows) { 1504 } else { 1503 };
            assert_eq!(got.len(), expected, "{}", lister.name());
            assert!(!got.iter().find(|e| e.name == "sub").unwrap().link);
            #[cfg(windows)]
            {
                let j = got.iter().find(|e| e.name == "junction").unwrap();
                assert!(j.is_dir && j.link, "{}: {j:?}", lister.name());
            }
            let a = got.iter().find(|e| e.name == "a.txt").unwrap();
            assert_eq!(a.size, 5);
            assert!(got.iter().find(|e| e.name == "sub").unwrap().is_dir);
            match &reference {
                None => reference = Some(got),
                // Every field must match, not just the names.
                Some(r) => assert_eq!(r, &got, "{} differs from the reference", lister.name()),
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A busy folder: what is deleted while it is listed is left out, and does
    /// not end the listing.
    #[test]
    fn a_file_deleted_while_listing_is_left_out() {
        let dir = temp_dir("deleted");
        // Enough for several threads, on Linux.
        for i in 0..BATCH_SIZE * 8 {
            fs::write(dir.join(format!("{i}")), b"").unwrap();
        }
        for lister in listers() {
            let mut got = Vec::new();
            let result = lister.list(&dir, &mut |batch| {
                if got.is_empty() {
                    // Every other one the first batch does not have.
                    let later = |e: &fs::DirEntry| batch.iter().all(|b| b.name != e.file_name());
                    let files = fs::read_dir(&dir).unwrap().map(Result::unwrap);
                    for file in files.filter(later).step_by(2) {
                        fs::remove_file(file.path()).unwrap();
                    }
                }
                got.extend(batch);
                ControlFlow::Continue(())
            });
            assert!(result.is_ok(), "{}: {result:?}", lister.name());
            let left = fs::read_dir(&dir).unwrap().map(Result::unwrap);
            for file in left {
                let name = file.file_name();
                assert!(got.iter().any(|e| e.name == name), "{name:?} is missing");
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Several threads show what one does: the same rows in the same order,
    /// links into a share last, in batches as large.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_large_folder_is_listed_as_by_one_thread() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = fs::canonicalize(temp_dir("large")).unwrap();
        let (dir, nas) = (root.join("dir"), root.join("nas"));
        fs::create_dir_all(nas.join("photos")).unwrap();
        fs::write(nas.join("file"), b"x").unwrap();
        fs::create_dir(&dir).unwrap();
        for i in 0..BATCH_SIZE * 8 {
            // As good as random, and the same each time.
            let random = i.wrapping_mul(0x9E37_79B9) >> 7;
            let at = dir.join(format!(
                "{}{i}",
                if random.is_multiple_of(11) { "." } else { "" }
            ));
            match random % 16 {
                0 => fs::create_dir(at).unwrap(),
                1 => symlink(".", at).unwrap(),
                2 => symlink("nowhere", at).unwrap(),
                3 => symlink("../nas/photos", at).unwrap(),
                4 => symlink("../nas/file", at).unwrap(),
                _ => fs::write(at, vec![b'x'; random % 100]).unwrap(),
            }
        }
        let links = links::Links::with_shares(&dir, vec![nas]);
        let shares: Vec<OsString> = (0..40).map(|i| (i * 100).to_string().into()).collect();
        for mode in [0o700, 0o400] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            let (mut want, mut last) = (Vec::new(), Vec::new());
            for item in fs::read_dir(&dir).unwrap() {
                match look_at(&item.unwrap(), &shares, Some(&links)) {
                    Found::Item(entry) => want.push(entry),
                    Found::OnShare(link) => {
                        let (mut entry, (_, path)) = *link;
                        if path.is_dir() {
                            as_folder(&mut entry);
                        }
                        last.push(entry);
                    }
                    Found::Unread(..) | Found::Gone => panic!(),
                }
            }
            assert!(mode != 0o700 || last.len() > 100);
            let mut sizes: Vec<usize> = want.chunks(BATCH_SIZE).map(<[_]>::len).collect();
            sizes.extend(last.chunks(BATCH_SIZE).map(<[_]>::len));
            want.append(&mut last);
            let (mut got, mut got_sizes) = (Vec::new(), Vec::new());
            let listed = std_list(&dir, &shares, Some(&links), &mut |batch| {
                got_sizes.push(batch.len());
                got.extend(batch);
                ControlFlow::Continue(())
            });
            assert!(listed.is_ok(), "{listed:?}");
            assert_eq!(got.len(), BATCH_SIZE * 8);
            assert!(got == want, "mode {mode:o}");
            assert_eq!(got_sizes, sizes);
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn default_backend_is_the_benchmark_winner() {
        let expected = if cfg!(windows) {
            "NtQueryDirectoryFile 64 KB"
        } else {
            "std::fs::read_dir"
        };
        assert_eq!(listers()[0].name(), expected);
    }

    #[test]
    fn missing_folder_is_an_error() {
        let dir = temp_dir("missing").join("does-not-exist");
        for lister in listers() {
            assert!(lister.list_all(&dir).is_err(), "{}", lister.name());
        }
    }

    #[test]
    fn long_paths_work() {
        // Well past the 260-character MAX_PATH limit.
        let mut dir = temp_dir("long");
        let root = dir.clone();
        for i in 0..6 {
            dir.push(format!("{i}-{}", "x".repeat(60)));
        }
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("deep.txt"), b"abc").unwrap();
        assert!(dir.as_os_str().len() > 300);
        for lister in listers() {
            let got = lister.list_all(&dir).unwrap();
            assert_eq!(got.len(), 1, "{}", lister.name());
            assert_eq!(got[0].name, "deep.txt");
            assert_eq!(got[0].size, 3);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// The smallest buffer forces many syscalls per listing, with records split
    /// across them; the result must still match the reference exactly.
    #[cfg(windows)]
    #[test]
    fn small_ntquery_buffer_matches_std() {
        let dir = temp_dir("smallbuf");
        for i in 0..800 {
            fs::write(dir.join(format!("{i:04}-{}", "n".repeat(i % 200))), b"ab").unwrap();
        }
        let sorted = |l: &dyn Lister| {
            let mut v = l.list_all(&dir).unwrap();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };
        let small = NtQueryLister::new(NtQueryLister::MIN_BUFFER);
        assert_eq!(sorted(&small), sorted(&StdLister));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cloud_attributes_are_recognised() {
        assert!(is_cloud(0x40_0000)); // recall on data access (OneDrive online-only)
        assert!(is_cloud(0x4_0000)); // recall on open
        assert!(is_cloud(0x1000 | 0x20)); // offline, archive
        assert!(!is_cloud(0x20)); // archive only
        assert!(!is_cloud(0x10 | 0x2)); // hidden folder
        assert!(!is_cloud(0x8_0000)); // pinned: always kept on this device
    }

    #[cfg(windows)]
    #[test]
    fn hidden_flag_comes_from_attributes() {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};

        let dir = temp_dir("hidden");
        let file = dir.join("secret.txt");
        fs::write(&file, b"").unwrap();
        fs::write(dir.join("plain.txt"), b"").unwrap();
        let wide: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is a NUL-terminated path that outlives the call.
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN) }.unwrap();
        for lister in listers() {
            let got = lister.list_all(&dir).unwrap();
            let hidden = |n: &str| got.iter().find(|e| e.name == n).unwrap().hidden;
            assert!(hidden("secret.txt"), "{}", lister.name());
            assert!(!hidden("plain.txt"), "{}", lister.name());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn batches_are_bounded() {
        let dir = temp_dir("batch");
        for i in 0..(BATCH_SIZE * 6 + 3) {
            fs::write(dir.join(format!("f{i}")), b"").unwrap();
        }
        for lister in listers() {
            let mut sizes = Vec::new();
            lister
                .list(&dir, &mut |b| {
                    sizes.push(b.len());
                    ControlFlow::Continue(())
                })
                .unwrap();
            assert!(
                sizes.iter().all(|&s| s > 0 && s <= BATCH_SIZE),
                "{}",
                lister.name()
            );
            assert_eq!(sizes.iter().sum::<usize>(), BATCH_SIZE * 6 + 3);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
