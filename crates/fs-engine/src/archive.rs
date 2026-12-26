//! Archives as folders: a ZIP, 7z, RAR or TAR file (`.zip`, `.7z`, `.rar`,
//! `.tar`, `.tar.gz`, `.tgz`) is listed like a folder, and paths go on
//! inside it:
//! `C:\photos.zip\2024\beach.jpg`. Read-only: items are extracted to be
//! opened or copied.
//!
//! - A path is inside an archive when one of its components (not the last
//!   resolved on disk) is named like an archive and is a file: [`split`]
//!   goes by the name alone (for the UI, which must not touch the disk), the
//!   listing checks the disk (a real folder named `x.zip` stays a folder).
//! - An archive's index (its folders and files) is read once and kept for
//!   the newest few archives, keyed by path, size and time: a ZIP's central
//!   directory is read without touching the files' data, as are a 7z's
//!   header and a RAR's file headers (through RARLAB's UnRAR); a TAR is
//!   read through once (a `.tar.gz` decompressed on the way).
//! - A 7z or RAR packed "solid" is unpacked from the start of its block to
//!   reach a file: extracting reads the archive in order, once, for all the
//!   files asked for.
//! - Archives protected by a password are refused with an error that says
//!   so.
//! - Online-only (cloud) archives are never read: that would download them.
//! - A path packed more than once (`tar -r` and `tar -u` add newer versions
//!   at the end) is one file, the last one. Different paths that come to
//!   the same name (`a:b` and `a_b`; a file and a folder) are both kept, the
//!   file as " (2)".
//! - Extracting never overwrites (a name taken gets " (2)"), never writes
//!   outside the folder it is given (`..`, drive letters and absolute names
//!   are dropped), and replaces characters Windows refuses in names.
//! - On Unix a file or folder gets the permissions the archive gives it, as
//!   the umask allows; never setuid, setgid or sticky.
//! - Links are made on Unix, once everything else is written, and only those
//!   that stay in the folder extracted to: so nothing is ever written through
//!   one ([`link_target`]). A hard link in a TAR becomes a file of its own.
//! - What is not extracted (another link, a device) is told in
//!   [`Extracted::left_out`].
//!
//! Everything here reads the disk and blocks: call it off the UI thread.

use crate::{Batcher, ControlFlow, Entry, Lister, Sink};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
mod unrar;

/// How many archives' indexes are kept.
const KEEP: usize = 8;

/// The kinds of archive read here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Zip,
    Tar,
    TarGz,
    SevenZ,
    Rar,
}

/// The kind of archive a file name says, if any.
pub fn kind_of(name: &OsStr) -> Option<Kind> {
    let name = name.to_str()?.to_ascii_lowercase();
    if name.ends_with(".zip") {
        Some(Kind::Zip)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some(Kind::TarGz)
    } else if name.ends_with(".tar") {
        Some(Kind::Tar)
    } else if name.ends_with(".7z") {
        Some(Kind::SevenZ)
    } else if name.ends_with(".rar") {
        Some(Kind::Rar)
    } else {
        None
    }
}

/// The archive a path is in (or is), and the path inside it ("" for its
/// top), going by names only. A real folder named like an archive is also
/// taken for one here; [`list`] checks the disk.
pub fn split(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut archive = PathBuf::new();
    let mut components = path.components();
    for c in components.by_ref() {
        archive.push(c);
        if let Component::Normal(name) = c {
            if kind_of(name).is_some() {
                return Some((archive, components.as_path().to_path_buf()));
            }
        }
    }
    None
}

/// Whether `path` is an archive's top or inside one (by names only).
pub fn is_inside(path: &Path) -> bool {
    split(path).is_some()
}

/// What an entry of an archive is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum What {
    #[default]
    File,
    Folder,
    /// To a path. Its data is where it leads to.
    Link,
    /// A link of a RAR, a link where none are made.
    OtherLink,
    /// Another name of a file that is not in the archive.
    NoFile,
    /// A device, a named pipe.
    Device,
}

impl What {
    /// Why it cannot be extracted.
    fn left_out(self) -> Option<&'static str> {
        match self {
            Self::File | Self::Folder | Self::Link => None,
            Self::OtherLink => Some("it is a link"),
            Self::NoFile => Some("it is a link to a file that is not in the archive"),
            Self::Device => Some("it is not a file or folder"),
        }
    }
}

/// A folder or file in an archive.
#[derive(Debug, Clone, Default)]
struct Node {
    name: String,
    size: u64,
    modified: Option<SystemTime>,
    /// For a file: its number in the archive (ZIP index, or TAR order).
    number: usize,
    /// Its permissions, where the archive has them.
    mode: Option<u16>,
    what: What,
}

impl Node {
    fn is_dir(&self) -> bool {
        self.what == What::Folder
    }
}

/// The permissions in a Unix file mode.
fn permissions(mode: u32) -> Option<u16> {
    Some((mode & 0o777) as u16)
}

/// Whether a Unix file mode says the entry is a link, stored as a small file
/// with its target in it. Elsewhere it is unpacked as that, as Explorer does.
fn is_link(mode: Option<u32>) -> bool {
    cfg!(unix) && mode.is_some_and(|m| m & 0o170_000 == 0o120_000)
}

/// Something under an item being extracted, and its path as parts from the
/// item's own name.
struct Under<'a> {
    node: &'a Node,
    parts: Vec<String>,
    /// A folder no file or folder is extracted into.
    bare: bool,
}

/// What was extracted.
#[derive(Debug, Default)]
pub struct Extracted {
    /// The new files and folders, one for each item asked for that has one.
    pub made: Vec<PathBuf>,
    pub left_out: Vec<LeftOut>,
}

/// Something in the archive that was not extracted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    /// Where it would have been, in the folder extracted to.
    pub path: PathBuf,
    pub why: String,
}

/// What an archive holds, by folder.
#[derive(Debug, Default)]
pub struct Index {
    kind: Option<Kind>,
    /// Each folder's items, keyed by its path inside ('/'-joined, lower
    /// case; "" is the top).
    folders: HashMap<String, Vec<Node>>,
    files: usize,
    bytes: u64,
}

impl Index {
    /// How many files, and their size unpacked.
    pub fn totals(&self) -> (usize, u64) {
        (self.files, self.bytes)
    }

    /// The items of the folder at `inner` (a path inside the archive).
    fn folder(&self, inner: &Path) -> io::Result<&[Node]> {
        let key = key_of(inner)?;
        self.folders
            .get(&key)
            .map(Vec::as_slice)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such folder in the archive"))
    }

    /// Everything at or under `inner` (a file or folder inside), a folder
    /// before what is in it.
    fn everything_under(&self, inner: &Path) -> io::Result<Vec<Under<'_>>> {
        let parent = inner.parent().unwrap_or(Path::new(""));
        let name = inner.file_name().and_then(OsStr::to_str).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "not a name in the archive")
        })?;
        let siblings = self.folder(parent)?;
        let node = siblings
            .iter()
            .find(|n| n.name == name)
            .or_else(|| siblings.iter().find(|n| n.name.eq_ignore_ascii_case(name)))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not in the archive"))?;
        let mut out = Vec::new();
        let mut stack = vec![(key_of(parent)?, vec![node.name.clone()], node)];
        while let Some((mut key, parts, node)) = stack.pop() {
            let mut bare = false;
            if node.is_dir() {
                push_key(&mut key, &node.name);
                let items = self
                    .folders
                    .get(&key)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                bare = !items
                    .iter()
                    .any(|n| matches!(n.what, What::File | What::Folder));
                for item in items {
                    let mut parts = parts.clone();
                    parts.push(item.name.clone());
                    stack.push((key.clone(), parts, item));
                }
            }
            out.push(Under { node, parts, bare });
        }
        Ok(out)
    }
}

/// An [`Index`] being read, with what tells entries of the same path, and
/// different ones of the same name, apart.
#[derive(Default)]
struct Builder {
    index: Index,
    /// Every name in use, with its folder's key ([`below`]).
    names: HashMap<String, Taken>,
    /// The files that could not have their own name, by path as the archive
    /// writes it: their folder's key and place there.
    moved: HashMap<String, (String, usize)>,
    /// The next number to try for a name taken.
    numbers: HashMap<String, u32>,
}

/// What has a name.
struct Taken {
    /// A file's place in its folder, or [`FOLDER`].
    at: usize,
    /// The file's path as the archive writes it, where that is not the same
    /// as folder key and name (spares most files a second copy).
    path: Option<String>,
}

/// In [`Taken::at`]: a folder.
const FOLDER: usize = usize::MAX;

impl Builder {
    fn new(kind: Kind) -> Self {
        let mut new = Self::default();
        new.index.kind = Some(kind);
        new.index.folders.insert(String::new(), Vec::new());
        new
    }

    /// The file or link the archive calls `raw_name`, as added last.
    fn find(&self, raw_name: &str) -> Option<&Node> {
        let parts = clean_parts(raw_name);
        let (last, parents) = parts.split_last()?;
        let mut key = String::new();
        for part in parents {
            push_key(&mut key, part);
        }
        let full = below(&key, last);
        let path = written_path(raw_name);
        let own = self
            .names
            .get(&full)
            .filter(|taken| taken.at != FOLDER && taken.path.as_ref().unwrap_or(&full) == &path);
        let (key, at) = match own {
            Some(taken) => (&key, taken.at),
            None => self.moved.get(&path).map(|(key, at)| (key, *at))?,
        };
        self.index.folders.get(key)?.get(at)
    }

    /// Adds the entry the archive calls `raw_name`; `new` is all but its
    /// name.
    fn add(&mut self, raw_name: &str, new: Node) {
        let parts = clean_parts(raw_name);
        let Some((last, parents)) = parts.split_last() else {
            return;
        };
        let mut key = String::new();
        for part in parents {
            key = self.dir(&key, part, None, None);
        }
        if new.is_dir() {
            self.dir(&key, last, new.modified, new.mode);
            return;
        }
        let full = below(&key, last);
        let path = if raw_name == full {
            Cow::Borrowed(raw_name)
        } else {
            Cow::Owned(written_path(raw_name))
        };
        // The same path again: a newer version, which replaces it.
        let taken = self.names.get(&full);
        let earlier = taken.and_then(|taken| {
            if taken.at != FOLDER && taken.path.as_ref().unwrap_or(&full) == path.as_ref() {
                Some((key.clone(), taken.at))
            } else {
                self.moved.get(path.as_ref()).cloned()
            }
        });
        if let Some((key, at)) = earlier {
            let items = self.index.folders.get_mut(&key);
            if let Some(node) = items.and_then(|items| items.get_mut(at)) {
                let others = self.index.bytes.saturating_sub(node.size);
                self.index.bytes = others.saturating_add(new.size);
                let name = std::mem::take(&mut node.name);
                *node = Node { name, ..new };
            }
            return;
        }
        let at = self.index.folders.get(&key).map_or(0, Vec::len);
        let name = if taken.is_some() {
            let name = self.free(&key, last);
            self.moved(&key, &name, at, path.into_owned());
            name
        } else {
            let path = (path != full).then(|| path.into_owned());
            self.names.insert(full, Taken { at, path });
            last.clone()
        };
        self.index.files += 1;
        // A damaged or made-up header can say any size.
        self.index.bytes = self.index.bytes.saturating_add(new.size);
        if let Some(items) = self.index.folders.get_mut(&key) {
            items.push(Node { name, ..new });
        }
    }

    /// The file at place `at` of the folder `key` has `name`, not its own.
    fn moved(&mut self, key: &str, name: &str, at: usize, path: String) {
        self.moved.insert(path.clone(), (key.to_owned(), at));
        let path = Some(path);
        self.names.insert(below(key, name), Taken { at, path });
    }

    /// Makes sure folder `name` is in the folder `parent` (a key), by a
    /// hash lookup; returns its own key. A folder's own entry, when the
    /// archive has one, gives its time and permissions. A file that has the
    /// name makes way: paths go through the folder.
    fn dir(
        &mut self,
        parent: &str,
        name: &str,
        modified: Option<SystemTime>,
        mode: Option<u16>,
    ) -> String {
        let mut own = parent.to_owned();
        push_key(&mut own, name);
        if self.index.folders.contains_key(&own) {
            if modified.is_some() || mode.is_some() {
                let node = self.index.folders.get_mut(parent).and_then(|items| {
                    items
                        .iter_mut()
                        .find(|n| n.is_dir() && n.name.eq_ignore_ascii_case(name))
                });
                if let Some(node) = node {
                    node.modified = node.modified.or(modified);
                    node.mode = node.mode.or(mode);
                }
            }
            return own;
        }
        let full = below(parent, name);
        if self.names.contains_key(&full) {
            // A file: the folder would have been found above.
            let other = self.free(parent, name);
            if let Some(Taken { at, path }) = self.names.remove(&full) {
                self.moved(parent, &other, at, path.unwrap_or_else(|| full.clone()));
                let items = self.index.folders.get_mut(parent);
                if let Some(node) = items.and_then(|items| items.get_mut(at)) {
                    node.name = other;
                }
            }
        }
        let folder = Taken {
            at: FOLDER,
            path: None,
        };
        self.names.insert(full, folder);
        self.index.folders.insert(own.clone(), Vec::new());
        if let Some(items) = self.index.folders.get_mut(parent) {
            items.push(Node {
                name: name.to_owned(),
                size: 0,
                modified,
                number: usize::MAX,
                mode,
                what: What::Folder,
            });
        }
        own
    }

    /// `name`, or the first of "name (2)", "name (3)"... not in use in the
    /// folder `key`.
    fn free(&mut self, key: &str, name: &str) -> String {
        let taken = below(key, name);
        if !self.names.contains_key(&taken) {
            return name.to_owned();
        }
        let next = self.numbers.entry(taken).or_insert(2);
        loop {
            let candidate = numbered(name, *next);
            *next += 1;
            if !self.names.contains_key(&below(key, &candidate)) {
                return candidate;
            }
        }
    }
}

/// `name` in the folder `key`, for [`Builder::names`].
fn below(key: &str, name: &str) -> String {
    let mut full = String::with_capacity(key.len() + 1 + name.len());
    if !key.is_empty() {
        full.push_str(key);
        full.push('/');
    }
    full.push_str(name);
    full
}

/// A path as the archive writes it, but for what changes nothing ("./a",
/// "a//b"): the same for two versions of a file.
fn written_path(raw: &str) -> String {
    let mut path = String::with_capacity(raw.len());
    for part in raw.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(part);
    }
    path
}

/// "report.pdf" and 2: "report (2).pdf".
fn numbered(name: &str, n: u32) -> String {
    let (stem, ext) = crate::rename::split(name, false);
    match ext {
        Some(ext) => format!("{stem} ({n}).{ext}"),
        None => format!("{stem} ({n})"),
    }
}

fn push_key(key: &mut String, part: &str) {
    if !key.is_empty() {
        key.push('/');
    }
    key.push_str(&part.to_lowercase());
}

fn key_of(inner: &Path) -> io::Result<String> {
    let mut key = String::new();
    for c in inner.components() {
        match c {
            Component::Normal(part) => {
                let part = part.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "not a name in the archive")
                })?;
                push_key(&mut key, part);
            }
            Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a path in the archive",
                ))
            }
        }
    }
    Ok(key)
}

/// A name in an archive as safe parts: '\' is a separator too; empty,
/// "." and ".." parts and a drive ("C:") are dropped; each part is a name
/// Windows takes (listed, joined to paths and extracted as such).
fn clean_parts(raw: &str) -> Vec<String> {
    raw.split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .filter(|p| !(p.len() == 2 && p.ends_with(':')))
        .map(safe_name)
        .collect()
}

/// A part as a name Windows takes: refused characters become '_', a
/// trailing dot or space goes, a device name gets a '_' in front.
fn safe_name(part: &str) -> String {
    let mut s: String = part
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    if s.is_empty() {
        s.push('_');
    }
    if crate::rename::check_name(&s) == Some(crate::rename::Problem::Reserved) {
        s.insert(0, '_');
    }
    s
}

struct Cached {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    index: Arc<Index>,
}

fn cache() -> &'static Mutex<Vec<Cached>> {
    static CACHE: OnceLock<Mutex<Vec<Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Forgets every index kept (for benchmarks: the next read is a first).
pub fn forget_all() {
    cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

/// The archive's index, read once and kept while the file is unchanged.
/// `None` when `archive` is not a file (a folder named like an archive).
pub fn index(archive: &Path) -> io::Result<Option<Arc<Index>>> {
    let Some(kind) = archive.file_name().and_then(kind_of) else {
        return Ok(None);
    };
    #[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
    let meta = std::fs::metadata(archive)?;
    if !meta.is_file() {
        return Ok(None);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if crate::is_cloud(meta.file_attributes()) {
            return Err(io::Error::other(
                "the archive is online-only: open it once to download it",
            ));
        }
    }
    let (size, modified) = (meta.len(), meta.modified().ok());
    {
        let mut kept = cache().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = kept
            .iter()
            .position(|c| c.path == archive && c.size == size && c.modified == modified)
        {
            let hit = kept.remove(at);
            let index = hit.index.clone();
            kept.push(hit);
            return Ok(Some(index));
        }
    }
    let index = Arc::new(read_index(archive, kind)?);
    let mut kept = cache().lock().unwrap_or_else(PoisonError::into_inner);
    kept.retain(|c| c.path != archive);
    if kept.len() >= KEEP {
        kept.remove(0);
    }
    kept.push(Cached {
        path: archive.to_path_buf(),
        size,
        modified,
        index: index.clone(),
    });
    Ok(Some(index))
}

fn bad(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("damaged archive: {e}"))
}

fn zip_error(e: zip::result::ZipError) -> io::Error {
    match e {
        zip::result::ZipError::Io(e) => e,
        zip::result::ZipError::UnsupportedArchive(why) => {
            io::Error::new(io::ErrorKind::Unsupported, why)
        }
        zip::result::ZipError::CompressionMethodNotSupported(_) => io::Error::new(
            io::ErrorKind::Unsupported,
            "packed with a method this app can't unpack",
        ),
        other => bad(other),
    }
}

#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn open(archive: &Path) -> io::Result<BufReader<File>> {
    let file = crate::open_regular(archive)?;
    Ok(BufReader::with_capacity(256 * 1024, file))
}

fn read_index(archive: &Path, kind: Kind) -> io::Result<Index> {
    let mut index = Builder::new(kind);
    match kind {
        Kind::Zip => {
            let zip = zip::ZipArchive::new(open(archive)?).map_err(zip_error)?;
            // Files often share a time: each converted once.
            let mut times: HashMap<(u16, u16), Option<SystemTime>> = HashMap::new();
            for i in 0..zip.len() {
                let entry = zip.by_index_data(i).map_err(zip_error)?;
                let name = entry.name().map_err(zip_error)?.into_owned();
                let modified = entry.last_modified().and_then(|t| {
                    *times
                        .entry((t.datepart(), t.timepart()))
                        .or_insert_with(|| {
                            local_time(
                                t.year(),
                                t.month(),
                                t.day(),
                                t.hour(),
                                t.minute(),
                                t.second(),
                            )
                        })
                });
                let mode = entry.unix_mode();
                let what = if entry.is_dir() {
                    What::Folder
                } else if is_link(mode) {
                    What::Link
                } else {
                    What::File
                };
                index.add(
                    &name,
                    Node {
                        size: entry.size(),
                        modified,
                        number: i,
                        mode: mode.and_then(permissions),
                        what,
                        ..Node::default()
                    },
                );
            }
        }
        Kind::Tar | Kind::TarGz => {
            let mut tar = tar_reader(archive, kind)?;
            for (i, entry) in tar.entries().map_err(bad)?.enumerate() {
                let entry = entry.map_err(bad)?;
                let header = entry.header();
                let kind = header.entry_type();
                let what = if kind.is_dir() {
                    What::Folder
                } else if kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse() {
                    What::File
                } else if kind.is_symlink() && cfg!(unix) {
                    What::Link
                } else if kind.is_symlink() {
                    What::OtherLink
                } else if kind.is_hard_link() {
                    What::NoFile // unless the file is found
                } else if kind.is_character_special() || kind.is_block_special() || kind.is_fifo() {
                    What::Device
                } else {
                    continue; // PAX headers
                };
                let mut node = Node {
                    size: if what == What::File { entry.size() } else { 0 },
                    modified: header
                        .mtime()
                        .ok()
                        .map(|s| UNIX_EPOCH + Duration::from_secs(s)),
                    number: i,
                    mode: header.mode().ok().and_then(permissions),
                    what,
                    ..Node::default()
                };
                if what == What::NoFile {
                    // Only ever one in the archive, whatever the path says.
                    let target = entry.link_name_bytes().unwrap_or_default();
                    if let Some(file) = index.find(&text(&target)) {
                        node = file.clone();
                    }
                }
                index.add(&text(&entry.path_bytes()), node);
            }
        }
        Kind::SevenZ => {
            let seven = sevenz_rust2::Archive::read(&mut open(archive)?, &Password::empty())
                .map_err(seven_error)?;
            for (i, entry) in seven.files.iter().enumerate() {
                if entry.is_anti_item() {
                    continue; // marks a deletion, in an update
                }
                let modified = entry
                    .has_last_modified_date
                    .then(|| SystemTime::from(entry.last_modified_date()));
                let mode = seven_mode(entry);
                let what = if entry.is_directory() {
                    What::Folder
                } else if is_link(mode) {
                    What::Link
                } else {
                    What::File
                };
                index.add(
                    entry.name(),
                    Node {
                        size: entry.size(),
                        modified,
                        number: i,
                        mode: mode.and_then(permissions),
                        what,
                        ..Node::default()
                    },
                );
            }
        }
        Kind::Rar => rar_index(archive, &mut index)?,
    }
    Ok(index.index)
}

/// A name in a TAR as text; bytes that are not UTF-8 as `%E9`.
fn text(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        for byte in chunk.invalid() {
            text.push_str(&format!("%{byte:02X}"));
        }
    }
    text
}

/// The Unix file mode of a 7z's entry, if it was packed on Unix.
fn seven_mode(entry: &sevenz_rust2::ArchiveEntry) -> Option<u32> {
    const HAS_MODE: u32 = 0x8000;
    let attributes = entry.windows_attributes;
    (entry.has_windows_attributes && attributes & HAS_MODE != 0).then_some(attributes >> 16)
}

/// Reads a RAR's headers into `index`, through UnRAR.
#[cfg(windows)]
fn rar_index(archive: &Path, index: &mut Builder) -> io::Result<()> {
    let list = unrar_ng::Archive::new(archive)
        .open_for_listing()
        .map_err(rar_error)?;
    let mut any = false;
    for (i, header) in list.enumerate() {
        let header = header.map_err(rar_error)?;
        any = true;
        let Some(name) = header.filename.to_str().map(str::to_owned) else {
            continue;
        };
        index.add(
            &name,
            Node {
                size: header.unpacked_size,
                modified: dos_time(header.file_time),
                number: i,
                what: if header.is_directory() {
                    What::Folder
                } else {
                    What::File
                },
                ..Node::default()
            },
        );
    }
    // UnRAR takes a damaged header for the end: nothing read is
    // told, not shown as an empty folder.
    if !any {
        return Err(bad("no files could be read from the archive"));
    }
    Ok(())
}

/// Reads a RAR's headers into `index`, through UnRAR. Links are not
/// extracted; an entry that shares an earlier one's data gets its number.
#[cfg(target_os = "linux")]
fn rar_index(archive: &Path, index: &mut Builder) -> io::Result<()> {
    use unrar::{Mode, Rar};
    let mut rar = Rar::open(archive, Mode::List)?;
    let mut files: HashMap<Vec<String>, (usize, u64)> = HashMap::new();
    let mut number = 0;
    while let Some(header) = rar.next()? {
        rar.skip()?;
        let i = number;
        number += 1;
        let mut name = header.name;
        if name.is_empty() {
            // Not UTF-8 from its first letter on, in an old RAR.
            name = format!("file {number}");
        }
        let mut node = Node {
            modified: header.modified,
            number: i,
            mode: header.mode.and_then(permissions),
            ..Node::default()
        };
        match header.what {
            unrar::What::Folder => node.what = What::Folder,
            unrar::What::Link => node.what = What::OtherLink,
            unrar::What::File => node.size = header.size,
            unrar::What::SameAs(first) => match files.get(&clean_parts(&first)) {
                Some(&(number, size)) => (node.number, node.size) = (number, size),
                None => node.what = What::NoFile,
            },
        }
        if node.what == What::File {
            files.insert(clean_parts(&name), (node.number, node.size));
        }
        index.add(&name, node);
    }
    // As on Windows: nothing read is told, not shown as an empty folder.
    if number == 0 {
        return Err(bad("no files could be read from the archive"));
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn rar_index(_: &Path, _: &mut Builder) -> io::Result<()> {
    Err(no_rar())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn no_rar() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "RAR is read on Windows and Linux only",
    )
}

use sevenz_rust2::Password;

fn seven_error(e: sevenz_rust2::Error) -> io::Error {
    let text = e.to_string();
    // AES is how 7z protects data: unread here, so a protected archive (or
    // one with hidden names) shows as an unknown method.
    let lower = text.to_ascii_lowercase();
    if lower.contains("password") || lower.contains("aes") {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "the archive is protected by a password",
        )
    } else {
        match e {
            sevenz_rust2::Error::Io(e, _) => e,
            _ => bad(text),
        }
    }
}

#[cfg(windows)]
fn rar_error(e: unrar_ng::error::UnrarError) -> io::Error {
    use unrar_ng::error::Code;
    match e.code {
        Code::MissingPassword | Code::BadPassword => io::Error::new(
            io::ErrorKind::Unsupported,
            "the archive is protected by a password",
        ),
        Code::EOpen => io::Error::new(io::ErrorKind::NotFound, "cannot open the archive"),
        Code::ECreate | Code::EWrite => io::Error::other("cannot write the file"),
        Code::UnknownFormat | Code::BadArchive | Code::BadData => bad(e),
        _ => io::Error::other(e.to_string()),
    }
}

#[cfg(windows)]
/// A DOS date and time (RAR's), as this computer's local time.
fn dos_time(t: u32) -> Option<SystemTime> {
    let (date, time) = ((t >> 16) as u16, t as u16);
    local_time(
        (date >> 9) + 1980,
        ((date >> 5) & 15) as u8,
        (date & 31) as u8,
        (time >> 11) as u8,
        ((time >> 5) & 63) as u8,
        ((time & 31) * 2) as u8,
    )
}

fn tar_reader(archive: &Path, kind: Kind) -> io::Result<tar::Archive<Box<dyn Read>>> {
    let file = open(archive)?;
    let read: Box<dyn Read> = match kind {
        Kind::TarGz => Box::new(Gunzip::new(file)),
        _ => Box::new(file),
    };
    Ok(tar::Archive::new(read))
}

/// A gzip file unpacked to its end: it may be several gzip streams one after
/// another (parallel packers, `cat a.gz b.gz`). What follows the last one is
/// left alone, as `gzip` does; `MultiGzDecoder` takes that for damage.
struct Gunzip<R: BufRead>(Option<flate2::bufread::GzDecoder<Peek<R>>>);

impl<R: BufRead> Gunzip<R> {
    fn new(file: R) -> Self {
        Self(Some(flate2::bufread::GzDecoder::new(Peek {
            head: [0; 3],
            at: 0,
            len: 0,
            rest: file,
        })))
    }
}

impl<R: BufRead> Read for Gunzip<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while let Some(stream) = &mut self.0 {
            let n = stream.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            let after = self.0.take().map(|s| s.into_inner());
            if let Some(next) = after.map(Peek::next_stream).transpose()?.flatten() {
                self.0 = Some(flate2::bufread::GzDecoder::new(next));
            }
        }
        Ok(0)
    }
}

/// A reader with a few bytes already read put back in front.
struct Peek<R> {
    head: [u8; 3],
    at: usize,
    len: usize,
    rest: R,
}

impl<R: BufRead> Peek<R> {
    /// At the next gzip stream, if one follows (after any zeros).
    fn next_stream(mut self) -> io::Result<Option<Self>> {
        loop {
            let buf = self.fill_buf()?;
            let zeros = buf.iter().take_while(|b| **b == 0).count();
            let more = zeros > 0 && zeros == buf.len();
            self.consume(zeros);
            if !more {
                break;
            }
        }
        let mut head = [0; 3];
        let mut len = 0;
        while len < head.len() {
            let n = self.read(&mut head[len..])?;
            if n == 0 {
                break;
            }
            len += n;
        }
        // The magic number, and the one method there is.
        Ok((head[..len] == [0x1f, 0x8b, 8]).then_some(Self {
            head,
            at: 0,
            len,
            rest: self.rest,
        }))
    }
}

impl<R: BufRead> Read for Peek<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let ready = self.fill_buf()?;
        let n = ready.len().min(buf.len());
        buf[..n].copy_from_slice(&ready[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl<R: BufRead> BufRead for Peek<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.at < self.len {
            Ok(&self.head[self.at..self.len])
        } else {
            self.rest.fill_buf()
        }
    }

    fn consume(&mut self, n: usize) {
        if self.at < self.len {
            self.at += n;
        } else {
            self.rest.consume(n);
        }
    }
}

/// A ZIP's time is the wall clock where it was made: taken as this
/// computer's local time, as Explorer does.
fn local_time(y: u16, mo: u8, d: u8, h: u8, mi: u8, s: u8) -> Option<SystemTime> {
    if !(1..=12).contains(&mo) || d == 0 {
        return None;
    }
    #[cfg(windows)]
    let (y, mo, d, h, mi, s) = {
        use windows::Win32::Foundation::SYSTEMTIME;
        use windows::Win32::System::Time::TzSpecificLocalTimeToSystemTime;
        let local = SYSTEMTIME {
            wYear: y,
            wMonth: mo.into(),
            wDayOfWeek: 0,
            wDay: d.into(),
            wHour: h.into(),
            wMinute: mi.into(),
            wSecond: s.into(),
            wMilliseconds: 0,
        };
        let mut utc = SYSTEMTIME::default();
        // SAFETY: both point at SYSTEMTIMEs alive for the call.
        unsafe { TzSpecificLocalTimeToSystemTime(None, &local, &mut utc) }.ok()?;
        (
            utc.wYear,
            utc.wMonth as u8,
            utc.wDay as u8,
            utc.wHour as u8,
            utc.wMinute as u8,
            utc.wSecond as u8,
        )
    };
    #[cfg(target_os = "linux")]
    let secs = {
        // SAFETY: plain data, for which zeros are valid.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = i32::from(y) - 1900;
        tm.tm_mon = i32::from(mo) - 1;
        tm.tm_mday = d.into();
        tm.tm_hour = h.into();
        tm.tm_min = mi.into();
        tm.tm_sec = s.into();
        tm.tm_isdst = -1; // summer time as on that day
                          // SAFETY: a live struct, which it may put in order; thread-safe.
                          // Before 1970 (or on failure, -1) there is no time below.
        #[allow(clippy::useless_conversion)] // 32 bits on some targets.
        i64::from(unsafe { libc::mktime(&mut tm) })
    };
    #[cfg(not(target_os = "linux"))]
    let secs = days_from_civil(i64::from(y), i64::from(mo), i64::from(d)) * 86_400
        + i64::from(h) * 3_600
        + i64::from(mi) * 60
        + i64::from(s);
    u64::try_from(secs)
        .ok()
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

/// Days from 1970-01-01 to a date (Howard Hinnant's algorithm).
#[cfg(any(not(target_os = "linux"), test))]
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The items of `dir` when it is an archive or a folder inside one; `None`
/// when it is not (list it from the disk).
pub fn list(dir: &Path) -> Option<io::Result<Vec<Entry>>> {
    let (archive, inner) = split(dir)?;
    let index = match index(&archive) {
        Ok(Some(index)) => index,
        Ok(None) => {
            // A real folder named like an archive: on disk, unless the path
            // goes on inside a later archive.
            return None;
        }
        Err(e) => return Some(Err(e)),
    };
    Some(index.folder(&inner).map(|items| {
        items
            .iter()
            .map(|n| Entry {
                name: OsString::from(&n.name),
                is_dir: n.is_dir(),
                size: n.size,
                modified: n.modified,
                hidden: false,
                link: matches!(n.what, What::Link | What::OtherLink),
                cloud: false,
                shown: None,
            })
            .collect()
    }))
}

/// A lister that also lists archives as folders.
pub struct WithArchives(pub Box<dyn Lister>);

impl Lister for WithArchives {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn list(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
        list_or(dir, sink, |sink| self.0.list(dir, sink))
    }

    fn list_in_walk(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
        list_or(dir, sink, |sink| self.0.list_in_walk(dir, sink))
    }
}

/// Lists `dir` if it is in an archive; anything else is for `outside`.
fn list_or(
    dir: &Path,
    sink: &mut Sink<'_>,
    outside: impl FnOnce(&mut Sink<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let Some(entries) = list(dir) else {
        return outside(sink);
    };
    let mut batcher = Batcher::new(sink);
    for entry in entries? {
        if batcher.push(entry).is_break() {
            return Ok(());
        }
    }
    batcher.finish();
    Ok(())
}

/// `items` (paths inside `archive`, files or folders) unpacked into
/// `dest`, each under its own name (" (2)" when taken). `progress` hears
/// bytes done of the total; `Break` stops (`Interrupted`). Returns the
/// paths made for `items`, in order, and what was left out.
pub fn extract(
    archive: &Path,
    items: &[PathBuf],
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> io::Result<Extracted> {
    let index = index(archive)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not an archive"))?;
    // What to write: each file's number and where it goes.
    let mut jobs: Vec<Job> = Vec::new();
    let mut bare: Vec<PathBuf> = Vec::new();
    let mut folders = Folders {
        dest,
        modes: HashMap::new(),
    };
    let mut left_out = Vec::new();
    let mut made = Vec::new();
    let mut total = 0u64;
    let mut taken: HashSet<PathBuf> = HashSet::new();
    for item in items {
        let under = index.everything_under(item)?;
        let top = under
            .first()
            .and_then(|u| u.parts.first())
            .cloned()
            .unwrap_or_default();
        let top = free_name(dest, &safe_name(&top), &taken);
        taken.insert(top.clone());
        made.push(top.clone());
        for Under {
            node,
            parts,
            bare: is_bare,
        } in under
        {
            let mut path = top.clone();
            for part in parts.iter().skip(1) {
                path.push(safe_name(part));
            }
            if let Some(why) = node.what.left_out() {
                left_out.push(LeftOut {
                    path: in_dest(&path, dest),
                    why: why.to_owned(),
                });
            } else if node.is_dir() {
                if let Some(mode) = node.mode {
                    folders.modes.insert(path.clone(), mode);
                }
                if is_bare {
                    bare.push(path);
                }
            } else {
                total = total.saturating_add(node.size);
                jobs.push(Job {
                    number: node.number,
                    path,
                    modified: node.modified,
                    size: node.size,
                    mode: node.mode,
                    link: node.what == What::Link,
                });
            }
        }
    }
    for dir in &bare {
        folders.make(dir)?;
    }
    for dir in folders_first(&jobs, dest) {
        folders.make(dir)?;
    }
    let mut done = 0u64;
    let mut tick = |n: u64| {
        done += n;
        progress(done, total)
    };
    if tick(0).is_break() {
        return Err(stopped());
    }
    let mut out = Out {
        tick: &mut tick,
        folders,
        renamed: HashMap::new(),
        links: Vec::new(),
        left_out,
    };
    match index.kind {
        Some(Kind::Zip) => {
            let mut zip = zip::ZipArchive::new(open(archive)?).map_err(zip_error)?;
            for job in &jobs {
                let mut file = zip.by_index(job.number).map_err(zip_error)?;
                if file.encrypted() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "the archive is protected by a password",
                    ));
                }
                out.write_each(&mut file, &[job])?;
            }
        }
        Some(Kind::Tar | Kind::TarGz) => {
            let mut wanted = by_number(&jobs);
            let mut tar = tar_reader(archive, index.kind.unwrap_or(Kind::Tar))?;
            for (i, entry) in tar.entries().map_err(bad)?.enumerate() {
                if wanted.is_empty() {
                    break;
                }
                let mut entry = entry.map_err(bad)?;
                if let Some(jobs) = wanted.remove(&i) {
                    if entry.header().entry_type().is_symlink() {
                        let target = entry.link_name_bytes().unwrap_or_default();
                        out.write_each(&mut target.as_ref(), &jobs)?;
                    } else {
                        out.write_each(&mut entry, &jobs)?;
                    }
                }
            }
        }
        Some(Kind::SevenZ) => extract_7z(archive, &jobs, &mut out)?,
        #[cfg(any(windows, target_os = "linux"))]
        Some(Kind::Rar) => extract_rar(archive, &jobs, &mut out)?,
        #[cfg(not(any(windows, target_os = "linux")))]
        Some(Kind::Rar) => return Err(no_rar()),
        None => {}
    }
    out.make_links()?;
    for path in &mut made {
        if let Some(other) = out.renamed.remove(path) {
            *path = other;
        }
    }
    let left_out = out.left_out;
    if !left_out.is_empty() {
        made.retain(|path| is_there(path));
    }
    Ok(Extracted { made, left_out })
}

/// `path` as seen from `dest`.
fn in_dest(path: &Path, dest: &Path) -> PathBuf {
    path.strip_prefix(dest).unwrap_or(path).to_path_buf()
}

#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn is_there(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// The folders extracted into.
struct Folders<'a> {
    /// The folder all is extracted to: the user's own, or a new one.
    dest: &'a Path,
    /// The permissions of folders in it, where the archive has them.
    modes: HashMap<PathBuf, u16>,
}

impl Folders<'_> {
    /// Makes sure the folder `dir` is there, and those it is in. A link in
    /// place of one, below `dest`, is an error: it is never followed.
    #[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
    fn make(&self, dir: &Path) -> io::Result<()> {
        if !dir.starts_with(self.dest) || dir == self.dest {
            return create_dirs(dir);
        }
        match self.make_one(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = dir.parent() {
                    self.make(parent)?;
                }
                self.make_one(dir)
            }
            Err(_) if std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) => Ok(()),
            result => result,
        }
    }

    #[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
    fn make_one(&self, dir: &Path) -> io::Result<()> {
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        if let Some(&mode) = self.modes.get(dir) {
            use std::os::unix::fs::DirBuilderExt;
            // Its owner can always use it: the files go in, and it can be
            // deleted again. The system takes the umask off.
            builder.mode(u32::from(mode) | 0o700);
        }
        builder.create(dir)
    }
}

/// Where a link of an archive leads, as it is made: `target` with names as
/// they are extracted ([`safe_name`]). `link` is its path in the folder
/// extracted to. An error (why) for one that leads out of that folder, or
/// may: only "../" at its start can be told for sure, as a name after that
/// may be another link.
fn link_target(link: &Path, target: &[u8]) -> Result<PathBuf, &'static str> {
    const OUT: &str = "it is a link that leads out of the folder";
    if target.is_empty() || target.contains(&0) {
        return Err("it is a link to nowhere");
    }
    if target[0] == b'/' {
        return Err(OUT);
    }
    // How many folders the link is in.
    let mut up = link.components().count().saturating_sub(1);
    let mut made = PathBuf::new();
    let mut named = false;
    for part in text(target).split('/') {
        match part {
            "" | "." => {}
            ".." if named || up == 0 => return Err(OUT),
            ".." => {
                up -= 1;
                made.push("..");
            }
            name => {
                named = true;
                made.push(safe_name(name));
            }
        }
    }
    if made.as_os_str().is_empty() {
        made.push(".");
    }
    Ok(made)
}

/// The jobs for each file of the archive: more than one when it was asked
/// for twice (by itself and with its folder), or is stored once for several
/// names.
fn by_number(jobs: &[Job]) -> HashMap<usize, Vec<&Job>> {
    let mut wanted: HashMap<usize, Vec<&Job>> = HashMap::new();
    for job in jobs {
        wanted.entry(job.number).or_default().push(job);
    }
    wanted
}

/// The folders to make before any file: those a file's name differs from
/// only by case. Where case does not count, the file then finds its name
/// taken and gets " (2)"; made first, it would be in the folder's way.
fn folders_first<'a>(jobs: &'a [Job], dest: &Path) -> Vec<&'a Path> {
    let mut folders: HashSet<&Path> = HashSet::new();
    for Job { path, .. } in jobs {
        for folder in path.ancestors().skip(1) {
            if folder == dest || !folders.insert(folder) {
                break;
            }
        }
    }
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    let by_name: HashMap<String, &Path> = folders.iter().map(|f| (lower(f), *f)).collect();
    jobs.iter()
        .filter_map(|job| by_name.get(&lower(&job.path)).copied())
        .collect()
}

/// Where extracted files are written, and what they ended up as.
struct Out<'a> {
    tick: &'a mut dyn FnMut(u64) -> ControlFlow<()>,
    folders: Folders<'a>,
    /// Files whose name was taken after all (another one that differs only
    /// by case, where that does not count): the name they got.
    renamed: HashMap<PathBuf, PathBuf>,
    /// Links to make at the end, and where they lead.
    links: Vec<(PathBuf, Vec<u8>)>,
    left_out: Vec<LeftOut>,
}

impl Out<'_> {
    /// `from` for every one of `jobs`: written once, then copied.
    fn write_each(&mut self, from: &mut dyn Read, jobs: &[&Job]) -> io::Result<()> {
        let Some((first, more)) = jobs.split_first() else {
            return Ok(());
        };
        if first.link {
            // No path is longer; a target cut there leads nowhere.
            const LONGEST: u64 = 4096;
            let mut target = Vec::new();
            from.take(LONGEST).read_to_end(&mut target)?;
            for job in jobs {
                self.links.push((job.path.clone(), target.clone()));
                if (self.tick)(job.size).is_break() {
                    return Err(stopped());
                }
            }
            return Ok(());
        }
        let at = write_file(from, first, &self.folders, self.tick)?;
        self.note(&first.path, &at);
        self.copy_to(&at, more)
    }

    /// The file `first`, copied for each of `jobs`.
    fn copy_to(&mut self, first: &Path, jobs: &[&Job]) -> io::Result<()> {
        for job in jobs {
            let at = copy_new(first, job, &self.folders)?;
            self.note(&job.path, &at);
            if (self.tick)(job.size).is_break() {
                return Err(stopped());
            }
        }
        Ok(())
    }

    /// Makes the links, after all else: no file is written through one.
    fn make_links(&mut self) -> io::Result<()> {
        for (path, target) in std::mem::take(&mut self.links) {
            let shown = in_dest(&path, self.folders.dest);
            let made = match link_target(&shown, &target) {
                Ok(target) => {
                    self.folders.make(folder_and_name(&path)?.0)?;
                    // Some disks have no links: the rest is extracted.
                    make_link(&target, &path).map_err(|e| format!("it is a link: {e}"))
                }
                Err(why) => Err(why.to_owned()),
            };
            match made {
                Ok(at) => self.note(&path, &at),
                Err(why) => self.left_out.push(LeftOut { path: shown, why }),
            }
        }
        Ok(())
    }

    fn note(&mut self, path: &Path, at: &Path) {
        if path != at {
            self.renamed.insert(path.to_path_buf(), at.to_path_buf());
        }
    }
}

/// The new link `path` to `target`, and where it is: with " (2)" when the
/// name is taken.
#[cfg(unix)]
fn make_link(target: &Path, path: &Path) -> io::Result<PathBuf> {
    let (dest, name) = folder_and_name(path)?;
    let mut at = path.to_path_buf();
    loop {
        match std::os::unix::fs::symlink(target, &at) {
            Ok(()) => return Ok(at),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                at = free_name(dest, name, &HashSet::new());
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(not(unix))]
fn make_link(_: &Path, _: &Path) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

/// A file (or link) to write.
struct Job {
    /// Its number in the archive.
    number: usize,
    /// Where it goes.
    path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    #[cfg_attr(not(unix), allow(dead_code))]
    mode: Option<u16>,
    link: bool,
}

/// 7z: the archive is read through in order (a solid block can only be
/// unpacked from its start), writing the files wanted and stopping once all
/// are written. A file with no data (empty) is not streamed: it is made.
fn extract_7z(archive: &Path, jobs: &[Job], out: &mut Out<'_>) -> io::Result<()> {
    use sevenz_rust2::{ArchiveReader, EntryDecision};
    /// The entries of one name: how many went by, and the jobs for the ones
    /// wanted, by which of them it is.
    #[derive(Default)]
    struct Named<'a> {
        passed: usize,
        jobs: HashMap<usize, Vec<&'a Job>>,
    }
    let mut reader = ArchiveReader::new(open(archive)?, Password::empty()).map_err(seven_error)?;
    // Matched by name: the reader hands entries, not their numbers. A name
    // can be there twice, so they are counted.
    let mut by_number = by_number(jobs);
    let mut wanted: HashMap<String, Named<'_>> = HashMap::new();
    let mut empty = Vec::new();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (number, entry) in reader.archive().files.iter().enumerate() {
        let jobs = by_number.remove(&number);
        if !entry.has_stream() {
            empty.extend(jobs.into_iter().flatten());
            continue;
        }
        let nth = seen.entry(entry.name()).or_default();
        if let Some(jobs) = jobs {
            wanted
                .entry(entry.name().to_owned())
                .or_default()
                .jobs
                .insert(*nth, jobs);
        }
        *nth += 1;
    }
    drop(seen);
    let mut failed: Option<io::Error> = None;
    if !wanted.is_empty() {
        reader
            .for_each_entries_with_decision(|entry, data| {
                if !entry.has_stream() {
                    return Ok(EntryDecision::Continue);
                }
                let Some(named) = wanted.get_mut(entry.name()) else {
                    return Ok(EntryDecision::Continue);
                };
                let jobs = named.jobs.remove(&named.passed);
                named.passed += 1;
                if named.jobs.is_empty() {
                    wanted.remove(entry.name());
                }
                if let Some(jobs) = jobs {
                    if let Err(e) = out.write_each(data, &jobs) {
                        failed = Some(e);
                        return Ok(EntryDecision::Stop);
                    }
                }
                Ok(if wanted.is_empty() {
                    EntryDecision::Stop
                } else {
                    EntryDecision::Continue
                })
            })
            .map_err(seven_error)?;
    }
    if let Some(e) = failed {
        return Err(e);
    }
    for job in empty {
        out.write_each(&mut io::empty(), &[job])?;
    }
    Ok(())
}

#[cfg(windows)]
/// RAR: UnRAR goes through the headers in order, writing a wanted file
/// itself (to a path that is checked to be free first) and skipping the
/// rest; it stops once all are written. Progress is told per file.
fn extract_rar(archive: &Path, jobs: &[Job], out: &mut Out<'_>) -> io::Result<()> {
    let mut wanted = by_number(jobs);
    let mut open = unrar_ng::Archive::new(archive)
        .open_for_processing()
        .map_err(rar_error)?;
    let mut number = 0;
    while !wanted.is_empty() {
        let Some(header) = open.read_header().map_err(rar_error)? else {
            break;
        };
        let jobs = wanted.remove(&number).unwrap_or_default();
        open = match jobs.split_first() {
            Some((Job { path, size, .. }, more)) => {
                let (dest, name) = folder_and_name(path)?;
                out.folders.make(dest)?;
                let at = free_name(dest, name, &HashSet::new());
                let next = match header.extract_to(&at) {
                    Ok(next) => next,
                    Err(e) => {
                        remove_file(&at);
                        return Err(rar_error(e));
                    }
                };
                out.note(path, &at);
                if (out.tick)(*size).is_break() {
                    return Err(stopped());
                }
                out.copy_to(&at, more)?;
                next
            }
            None => header.skip().map_err(rar_error)?,
        };
        number += 1;
    }
    Ok(())
}

#[cfg(windows)]
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn remove_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// RAR: read through in order, as a solid one has to be, until every file
/// wanted is written. The files are made here, not by UnRAR (see
/// [`unrar`]).
#[cfg(target_os = "linux")]
fn extract_rar(archive: &Path, jobs: &[Job], out: &mut Out<'_>) -> io::Result<()> {
    use unrar::{Mode, Rar};
    let mut wanted = by_number(jobs);
    let mut rar = Rar::open(archive, Mode::Unpack)?;
    let mut number = 0;
    while !wanted.is_empty() {
        let Some(header) = rar.next()? else {
            return Err(bad("some of its files could not be found"));
        };
        // Counted as the listing does, which leaves these out.
        if header.continued {
            rar.skip()?;
            continue;
        }
        let jobs = wanted.remove(&number).unwrap_or_default();
        match jobs.split_first() {
            Some((first, more)) => {
                let at = write_rar_file(&mut rar, first, &out.folders, out.tick)?;
                out.note(&first.path, &at);
                // The same data under other names.
                out.copy_to(&at, more)?;
            }
            None => rar.skip()?,
        }
        number += 1;
    }
    Ok(())
}

/// The entry `rar` is at, as the new file of `job`; removed again if it
/// cannot be finished. Returns where it is.
#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn write_rar_file(
    rar: &mut unrar::Rar,
    job: &Job,
    folders: &Folders<'_>,
    tick: &mut dyn FnMut(u64) -> ControlFlow<()>,
) -> io::Result<PathBuf> {
    let (mut out, path) = create_free(job, folders)?;
    let mut failed = None;
    let unpacked = rar.unpack(&mut |data| {
        if let Err(e) = out.write_all(data) {
            failed = Some(e);
        } else if tick(data.len() as u64).is_break() {
            failed = Some(stopped());
        }
        if failed.is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    // What stopped it says more than UnRAR's "stopped".
    let result = failed.map_or(unpacked, Err);
    if result.is_err() {
        drop(out);
        let _ = std::fs::remove_file(&path);
    } else if let Some(t) = job.modified {
        let _ = out.set_modified(t);
    }
    result.map(|()| path)
}

/// Copies `from` to the new file of `job`; returns where it is.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn copy_new(from: &Path, job: &Job, folders: &Folders<'_>) -> io::Result<PathBuf> {
    let mut source = crate::open_regular(from)?;
    write_file(
        &mut source,
        job,
        folders,
        &mut |_| ControlFlow::Continue(()),
    )
}

/// Everything in `archive`, unpacked into a new folder in `dest_parent`
/// named after it ("photos.zip" -> "photos", or "photos (2)" when taken).
/// Returns the new folder, as the one thing made.
pub fn extract_all(
    archive: &Path,
    dest_parent: &Path,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> io::Result<Extracted> {
    let index = index(archive)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not an archive"))?;
    let name = archive
        .file_name()
        .and_then(OsStr::to_str)
        .map(stem)
        .unwrap_or("archive");
    let folder = free_name(dest_parent, &safe_name(name), &HashSet::new());
    create_dirs(&folder)?;
    let top: Vec<PathBuf> = index
        .folders
        .get("")
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|n| PathBuf::from(&n.name))
        .collect();
    match extract(archive, &top, &folder, progress) {
        Ok(extracted) => Ok(Extracted {
            made: vec![folder],
            ..extracted
        }),
        Err(e) => {
            // Nothing written (a password, say): the new folder goes too.
            // What was written stays, as Explorer leaves it.
            remove_empty_dir(&folder);
            Err(e)
        }
    }
}

#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn remove_empty_dir(path: &Path) {
    let _ = std::fs::remove_dir(path);
}

/// A name without its archive extension, and without the ".part1" of a
/// RAR split into parts.
fn stem(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for ext in [".tar.gz", ".tgz", ".tar", ".zip", ".7z", ".rar"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            let rest = &name[..name.len() - ext.len()];
            if ext == ".rar" {
                if let Some(i) = rest.to_ascii_lowercase().rfind(".part") {
                    let number = &rest[i + 5..];
                    if i > 0 && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) {
                        return &rest[..i];
                    }
                }
            }
            return rest;
        }
    }
    name
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "stopped")
}

/// `dest\name`, or `dest\name (2)`, ... : the first that is neither on the
/// disk nor in `taken`.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn free_name(dest: &Path, name: &str, taken: &HashSet<PathBuf>) -> PathBuf {
    let first = dest.join(name);
    if !taken.contains(&first) && std::fs::symlink_metadata(&first).is_err() {
        return first;
    }
    for n in 2.. {
        let candidate = dest.join(numbered(name, n));
        if !taken.contains(&candidate) && std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    first
}

#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn create_dirs(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// `path`'s folder and name.
fn folder_and_name(path: &Path) -> io::Result<(&Path, &str)> {
    path.parent()
        .zip(path.file_name().and_then(OsStr::to_str))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file name"))
}

/// The new file of `job`, with its folders, and where it is: with " (2)"
/// when the name is taken.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn create_free(job: &Job, folders: &Folders<'_>) -> io::Result<(File, PathBuf)> {
    let (dest, name) = folder_and_name(&job.path)?;
    folders.make(dest)?;
    let mut at = job.path.clone();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = job.mode {
        use std::os::unix::fs::OpenOptionsExt;
        // Its owner can always read it. The system takes the umask off.
        options.mode(u32::from(mode) | 0o400);
    }
    loop {
        match options.open(&at) {
            Ok(file) => return Ok((file, at)),
            // Windows says "access is denied" where a folder has the name.
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    || (e.kind() == io::ErrorKind::PermissionDenied && is_there(&at)) =>
            {
                at = free_name(dest, name, &HashSet::new());
            }
            Err(e) => return Err(e),
        }
    }
}

/// Writes `from` to the new file of `job`, and returns where it is (see
/// [`create_free`]); a file left half written (stopped, or a damaged
/// archive) is removed.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn write_file(
    from: &mut dyn Read,
    job: &Job,
    folders: &Folders<'_>,
    tick: &mut dyn FnMut(u64) -> ControlFlow<()>,
) -> io::Result<PathBuf> {
    let (mut out, path) = create_free(job, folders)?;
    let result = (|| {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = from.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            if tick(n as u64).is_break() {
                return Err(stopped());
            }
        }
        if let Some(t) = job.modified {
            let _ = out.set_modified(t);
        }
        Ok(())
    })();
    if result.is_err() {
        drop(out);
        let _ = std::fs::remove_file(&path);
    }
    result.map(|()| path)
}

/// A new, empty folder for extracted items, for opening and copying them;
/// folders over a day old are cleared away first. In the temporary folder on
/// Windows, where each user has one. On Linux all users share that, so it is
/// in the user's cache folder (`~/.cache/crowbar-explorer/archives`): not in
/// `$XDG_RUNTIME_DIR`, which is in memory and small.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
pub fn temp_folder() -> io::Result<PathBuf> {
    #[cfg(not(target_os = "linux"))]
    let root = {
        let root = std::env::temp_dir()
            .join("Crowbar Explorer")
            .join("archives");
        std::fs::create_dir_all(&root)?;
        root
    };
    #[cfg(target_os = "linux")]
    let root = {
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
        private_root(cache.as_deref(), &std::env::temp_dir())?
    };
    new_folder_in(&root)
}

/// The folder for [`temp_folder`]s: in `cache`, or where that is not the
/// user's own (a root window has the user's), in `temp` under a name with the
/// user's number.
#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn private_root(cache: Option<&Path>, temp: &Path) -> io::Result<PathBuf> {
    use std::fs::DirBuilder;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: no arguments, and it cannot fail.
    let me = unsafe { libc::geteuid() };
    if let Some(cache) = cache {
        let _ = DirBuilder::new().mode(0o700).create(cache);
        // It may be a link of the user's, to another disk.
        let own = std::fs::metadata(cache).is_ok_and(|m| m.is_dir() && m.uid() == me);
        let ours = cache.join("crowbar-explorer");
        let root = ours.join("archives");
        if own
            && private_folder(&ours, me, false).is_ok()
            && private_folder(&root, me, true).is_ok()
        {
            return Ok(root);
        }
    }
    let root = temp.join(format!("crowbar-explorer-{me}"));
    private_folder(&root, me, true)?;
    Ok(root)
}

/// Makes sure `dir` is a folder of the user `me`, not a link to one; made for
/// this user only. With `closed`, one that was there is closed to others.
#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn private_folder(dir: &Path, me: u32, closed: bool) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a folder of this user", dir.display()),
        ));
    }
    if closed && meta.mode() & 0o777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// A new folder in `root`, after clearing away those over a day old.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn new_folder_in(root: &Path) -> io::Result<PathBuf> {
    if let Ok(old) = std::fs::read_dir(root) {
        let day = Duration::from_secs(86_400);
        for entry in old.filter_map(Result::ok) {
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > day);
            if stale {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = root.join(format!("{}-{nanos}", std::process::id()));
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

/// Everything in `archive` unpacked straight into `dest` ("Extract here"),
/// each top-level item under its own name (" (2)" when taken).
pub fn extract_here(
    archive: &Path,
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> io::Result<Extracted> {
    let index = index(archive)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not an archive"))?;
    let top: Vec<PathBuf> = index
        .folders
        .get("")
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|n| PathBuf::from(&n.name))
        .collect();
    extract(archive, &top, dest, progress)
}

/// The name for a new ZIP of `sources` in `dest`: "name.zip" for one item,
/// "Archive.zip" for more, " (2)" when taken.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
pub fn zip_name(sources: &[PathBuf], dest: &Path) -> PathBuf {
    // The item's own name, whatever its bytes.
    let stem: OsString = match sources {
        [one] => one
            .file_name()
            .map_or_else(|| "Archive".into(), OsStr::to_os_string),
        _ => "Archive".into(),
    };
    for n in 1.. {
        let mut name = stem.clone();
        if n > 1 {
            name.push(format!(" ({n})"));
        }
        name.push(".zip");
        let candidate = dest.join(name);
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    unreachable!("some name is free")
}

/// `sources` (files and folders, with everything in them) packed into a new
/// ZIP file `zip`, deflated. Links are stored as links, not followed.
/// `progress` hears bytes read of the total; `Break` stops (`Interrupted`)
/// and, like any failure, removes the unfinished file.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
pub fn compress_zip(
    sources: &[PathBuf],
    zip: &Path,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> io::Result<()> {
    let mut items = Vec::new();
    let mut top = HashSet::new();
    for source in sources {
        let name = source
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
        let name = entry_name(name, &mut top);
        gather(source, &name, &mut items, zip)?;
    }
    let total: u64 = items.iter().map(|i| i.size).sum();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(zip)?;
    let result = write_zip(file, &items, total, progress);
    if result.is_err() {
        let _ = std::fs::remove_file(zip);
    }
    result
}

/// One item to put in a ZIP.
struct ZipItem {
    path: PathBuf,
    /// Its name in the ZIP, `/`-separated.
    name: String,
    kind: ZipKind,
    size: u64,
    modified: Option<SystemTime>,
    mode: Option<u32>,
}

enum ZipKind {
    File,
    Dir,
    Link(String),
}

/// A name for a ZIP entry, which is text: a name that is not UTF-8 is
/// shown with replacement characters, and " (2)" is added when that makes
/// it the same as another name in the folder (`taken`).
fn entry_name(name: &OsStr, taken: &mut HashSet<String>) -> String {
    let text = name.to_string_lossy();
    if taken.insert(text.to_string()) {
        return text.into_owned();
    }
    (2..)
        .map(|n| format!("{text} ({n})"))
        .find(|candidate| taken.insert(candidate.clone()))
        .unwrap_or_default()
}

/// `path` and everything under it, as `name`. The ZIP being written
/// (`skip`) is left out, in case it is inside a folder being packed, and so
/// are named pipes, sockets and devices: opening a pipe would wait for a
/// writer forever.
#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn gather(path: &Path, name: &str, out: &mut Vec<ZipItem>, skip: &Path) -> io::Result<()> {
    if path == skip {
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let mode = None;
    let modified = meta.modified().ok();
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path)?;
        out.push(ZipItem {
            path: path.to_path_buf(),
            name: name.to_owned(),
            kind: ZipKind::Link(target.to_string_lossy().into_owned()),
            size: 0,
            modified,
            mode,
        });
    } else if meta.is_dir() {
        out.push(ZipItem {
            path: path.to_path_buf(),
            name: format!("{name}/"),
            kind: ZipKind::Dir,
            size: 0,
            modified,
            mode,
        });
        let mut children: Vec<_> = std::fs::read_dir(path)?.filter_map(Result::ok).collect();
        children.sort_by_key(|e| e.file_name());
        let mut taken = HashSet::new();
        for child in children {
            let child_name = format!("{name}/{}", entry_name(&child.file_name(), &mut taken));
            gather(&child.path(), &child_name, out, skip)?;
        }
    } else if meta.is_file() {
        out.push(ZipItem {
            path: path.to_path_buf(),
            name: name.to_owned(),
            kind: ZipKind::File,
            size: meta.len(),
            modified,
            mode,
        });
    }
    // Anything else (a pipe, a socket, a device) is left out.
    Ok(())
}

#[allow(clippy::disallowed_methods)] // Off the UI thread (module doc).
fn write_zip(
    file: File,
    items: &[ZipItem],
    total: u64,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> io::Result<()> {
    use zip::write::SimpleFileOptions;
    let to_io = |e: zip::result::ZipError| io::Error::other(e.to_string());
    let mut writer = zip::ZipWriter::new(std::io::BufWriter::new(file));
    let mut done = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    if progress(0, total).is_break() {
        return Err(stopped());
    }
    for item in items {
        let mut options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(item.size >= 0xFFFF_FFFF);
        if let Some(time) = item.modified.and_then(zip_time) {
            options = options.last_modified_time(time);
        }
        if let Some(mode) = item.mode {
            options = options.unix_permissions(mode);
        }
        match &item.kind {
            ZipKind::Dir => writer.add_directory(&item.name, options).map_err(to_io)?,
            ZipKind::Link(target) => writer
                .add_symlink(&item.name, target, options)
                .map_err(to_io)?,
            ZipKind::File => {
                writer.start_file(&item.name, options).map_err(to_io)?;
                let mut source = crate::open_regular(&item.path)?;
                loop {
                    let n = source.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    writer.write_all(&buf[..n])?;
                    done += n as u64;
                    if progress(done, total).is_break() {
                        return Err(stopped());
                    }
                }
            }
        }
    }
    writer.finish().map_err(to_io)?.flush()?;
    Ok(())
}

/// A time as a ZIP stores it: local time, to two seconds; None before 1980.
fn zip_time(time: SystemTime) -> Option<zip::DateTime> {
    let secs = i64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
    let (y, mo, d, h, mi, s) = local_parts(secs)?;
    zip::DateTime::from_date_and_time(y, mo, d, h, mi, s).ok()
}

/// Year, month, day, hour, minute, second in the local time zone.
#[cfg(target_os = "linux")]
fn local_parts(secs: i64) -> Option<(u16, u8, u8, u8, u8, u8)> {
    // time_t is 32 bits on some targets.
    #[allow(clippy::useless_conversion)]
    let t: libc::time_t = secs.try_into().ok()?;
    // SAFETY: `tm` is plain data that localtime_r fills; both pointers are
    // valid for the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let filled = unsafe { libc::localtime_r(&t, &mut tm) };
    if filled.is_null() {
        return None;
    }
    Some((
        u16::try_from(tm.tm_year + 1900).ok()?,
        u8::try_from(tm.tm_mon + 1).ok()?,
        u8::try_from(tm.tm_mday).ok()?,
        u8::try_from(tm.tm_hour).ok()?,
        u8::try_from(tm.tm_min).ok()?,
        u8::try_from(tm.tm_sec.min(59)).ok()?,
    ))
}

/// Elsewhere: UTC.
#[cfg(not(target_os = "linux"))]
fn local_parts(secs: i64) -> Option<(u16, u8, u8, u8, u8, u8)> {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    Some((
        u16::try_from(y).ok()?,
        u8::try_from(m).ok()?,
        u8::try_from(d).ok()?,
        u8::try_from(rem / 3600).ok()?,
        u8::try_from(rem % 3600 / 60).ok()?,
        u8::try_from(rem % 60).ok()?,
    ))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Test setup and checks.
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crowbar-archive-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A ZIP with nested folders (one only implied by a file's name), an
    /// empty folder, a name that tries to escape, and a refused character.
    fn make_zip(path: &Path) {
        use zip::write::SimpleFileOptions;
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        let opts = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(
                zip::DateTime::from_date_and_time(2024, 5, 17, 13, 45, 10).unwrap(),
            );
        zip.add_directory("photos/", opts).unwrap();
        zip.start_file("photos/beach.jpg", opts).unwrap();
        zip.write_all(&[7u8; 5000]).unwrap();
        zip.start_file("docs/2024/report.txt", opts).unwrap();
        zip.write_all(b"hello").unwrap();
        zip.add_directory("empty/", opts).unwrap();
        zip.start_file("../evil.txt", opts).unwrap();
        zip.write_all(b"x").unwrap();
        zip.start_file("a:b.txt", opts).unwrap();
        zip.write_all(b"y").unwrap();
        zip.finish().unwrap();
    }

    fn names(entries: &[Entry]) -> Vec<(String, bool)> {
        let mut v: Vec<_> = entries
            .iter()
            .map(|e| (e.name.to_string_lossy().into_owned(), e.is_dir))
            .collect();
        v.sort();
        v
    }

    #[cfg(unix)]
    #[test]
    fn names_that_are_not_utf8_get_zips_and_entries_of_their_own() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("crowbar-zipnames-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        // Two names that read the same once made text.
        for bytes in [&b"caf\xe9"[..], &b"caf\xe8"[..]] {
            fs::write(src.join(OsStr::from_bytes(bytes)), b"x").unwrap();
        }
        let odd = src.join(OsStr::from_bytes(b"caf\xe9"));
        let zip = zip_name(std::slice::from_ref(&odd), &dir);
        assert_eq!(zip.file_name().unwrap().as_bytes(), b"caf\xe9.zip");
        let all = dir.join("all.zip");
        compress_zip(std::slice::from_ref(&src), &all, &mut |_, _| {
            ControlFlow::Continue(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folders_compress_to_a_zip_that_lists_and_extracts_back() {
        let dir = std::env::temp_dir().join(format!("crowbar-zip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("photos");
        fs::create_dir_all(src.join("2024")).unwrap();
        fs::write(src.join("2024").join("beach.txt"), b"sand and sea").unwrap();
        fs::write(src.join("notes.txt"), b"x".repeat(100_000)).unwrap();
        let zip = zip_name(std::slice::from_ref(&src), &dir);
        assert_eq!(zip, dir.join("photos.zip"));
        let mut last = (0, 0);
        compress_zip(std::slice::from_ref(&src), &zip, &mut |d, t| {
            last = (d, t);
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(last, (100_012, 100_012));
        assert_eq!(
            zip_name(std::slice::from_ref(&src), &dir),
            dir.join("photos (2).zip")
        );
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        let made = extract_here(&zip, &out, &mut |_, _| ControlFlow::Continue(()))
            .unwrap()
            .made;
        assert_eq!(made, [out.join("photos")]);
        assert_eq!(
            fs::read(out.join("photos").join("2024").join("beach.txt")).unwrap(),
            b"sand and sea"
        );
        // A named pipe in the folder is left out, not waited on.
        #[cfg(unix)]
        {
            let fifo = src.join("pipe");
            let status = std::process::Command::new("mkfifo").arg(&fifo).status();
            if status.is_ok_and(|s| s.success()) {
                let with_pipe = dir.join("with pipe.zip");
                compress_zip(std::slice::from_ref(&src), &with_pipe, &mut |_, _| {
                    ControlFlow::Continue(())
                })
                .unwrap();
                fs::remove_file(&fifo).unwrap();
            }
        }
        // Stopped: no half-written ZIP is left.
        let stopped_zip = dir.join("stopped.zip");
        let r = compress_zip(&[src], &stopped_zip, &mut |_, _| ControlFlow::Break(()));
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(!stopped_zip.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(windows)] // Windows paths.
    fn paths_split_at_the_archive() {
        let (a, inner) = split(Path::new(r"C:\x\Photos.ZIP\2024\beach.jpg")).unwrap();
        assert_eq!(a, Path::new(r"C:\x\Photos.ZIP"));
        assert_eq!(inner, Path::new(r"2024\beach.jpg"));
        let (a, inner) = split(Path::new(r"C:\x\code.tar.gz")).unwrap();
        assert_eq!(
            (a.as_path(), inner.as_os_str().is_empty()),
            (Path::new(r"C:\x\code.tar.gz"), true)
        );
        assert!(split(Path::new(r"C:\x\notes.txt")).is_none());
        assert_eq!(kind_of(OsStr::new("a.TGZ")), Some(Kind::TarGz));
        assert_eq!(kind_of(OsStr::new("a.tar")), Some(Kind::Tar));
        assert_eq!(kind_of(OsStr::new("zip")), None);
        assert_eq!(kind_of(OsStr::new("a.7Z")), Some(Kind::SevenZ));
        assert_eq!(stem("box.7z"), "box");
        assert_eq!(stem("Film.part01.rar"), "Film");
        assert_eq!(stem("my.partners.rar"), "my.partners");
        assert_eq!(stem(".rar"), ".rar");
        assert_eq!(kind_of(OsStr::new("a.part1.rar")), Some(Kind::Rar));
    }

    #[test]
    fn zips_list_as_folders() {
        let dir = scratch("list");
        let zip = dir.join("test.zip");
        make_zip(&zip);
        let top = list(&zip).unwrap().unwrap();
        assert_eq!(
            names(&top),
            [
                ("a_b.txt".into(), false),
                ("docs".into(), true),
                ("empty".into(), true),
                ("evil.txt".into(), false),
                ("photos".into(), true),
            ]
        );
        let photos = list(&zip.join("photos")).unwrap().unwrap();
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].size, 5000);
        // The ZIP's time is local wall-clock time.
        let local = photos[0].modified.unwrap();
        let utc_guess = UNIX_EPOCH + Duration::from_secs(1_715_953_510);
        let off = local
            .duration_since(utc_guess)
            .or_else(|e| Ok::<_, ()>(e.duration()))
            .unwrap();
        assert!(off <= Duration::from_secs(14 * 3600), "{off:?}");
        // Folders only implied by names, any case.
        assert_eq!(
            names(&list(&zip.join("DOCS")).unwrap().unwrap()),
            [("2024".into(), true)]
        );
        assert!(list(&zip.join("empty")).unwrap().unwrap().is_empty());
        assert_eq!(
            list(&zip.join("nope")).unwrap().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        // Not an archive path, or a real folder named like one: the disk's.
        assert!(list(&dir).is_none());
        fs::create_dir(dir.join("folder.zip")).unwrap();
        assert!(list(&dir.join("folder.zip")).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(windows)] // Windows paths.
    fn extracting_never_overwrites_or_escapes() {
        let dir = scratch("extract");
        let zip = dir.join("test.zip");
        make_zip(&zip);
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("photos"), "in the way").unwrap();
        let mut seen = (0, 0);
        let made = extract(
            &zip,
            &[
                PathBuf::from("photos"),
                PathBuf::from(r"docs\2024\report.txt"),
                PathBuf::from("empty"),
                PathBuf::from("evil.txt"),
                // Listed as a name Windows takes.
                PathBuf::from("a_b.txt"),
            ],
            &out,
            &mut |done, total| {
                seen = (done, total);
                ControlFlow::Continue(())
            },
        )
        .unwrap()
        .made;
        assert_eq!(
            made,
            [
                out.join("photos (2)"),
                out.join("report.txt"),
                out.join("empty"),
                out.join("evil.txt"),
                out.join("a_b.txt"),
            ]
        );
        assert_eq!(
            fs::read(out.join("photos (2)").join("beach.jpg"))
                .unwrap()
                .len(),
            5000
        );
        assert_eq!(fs::read_to_string(out.join("report.txt")).unwrap(), "hello");
        assert!(out.join("empty").is_dir());
        assert_eq!(
            fs::read_to_string(out.join("photos")).unwrap(),
            "in the way"
        );
        assert!(!dir.join("evil.txt").exists());
        assert_eq!(seen, (5007, 5007));
        // A stop leaves no half-written file.
        let stop = dir.join("stop");
        fs::create_dir(&stop).unwrap();
        let e = extract(&zip, &[PathBuf::from("photos")], &stop, &mut |done, _| {
            if done > 0 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(!stop.join("photos").join("beach.jpg").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_all_makes_a_folder_named_after_the_archive() {
        let dir = scratch("all");
        let zip = dir.join("Holiday.zip");
        make_zip(&zip);
        fs::create_dir(dir.join("Holiday")).unwrap();
        let folder = all_of(&zip, &dir, &mut |_, _| ControlFlow::Continue(()));
        assert_eq!(folder, dir.join("Holiday (2)"));
        assert!(folder
            .join("docs")
            .join("2024")
            .join("report.txt")
            .is_file());
        assert!(folder.join("empty").is_dir());
        assert_eq!(stem("a.TAR.GZ"), "a");
        assert_eq!(stem(".zip"), ".zip");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tars_and_gzipped_tars_list_and_extract() {
        let dir = scratch("tar");
        for (name, gz) in [("t.tar", false), ("t.tar.gz", true)] {
            let path = dir.join(name);
            let file = File::create(&path).unwrap();
            let write: Box<dyn Write> = if gz {
                Box::new(flate2::write::GzEncoder::new(
                    file,
                    flate2::Compression::fast(),
                ))
            } else {
                Box::new(file)
            };
            let mut tar = tar::Builder::new(write);
            for (n, body) in [("src/main.rs", "fn main() {}"), ("README", "read me")] {
                let mut h = tar::Header::new_gnu();
                h.set_size(body.len() as u64);
                h.set_mtime(1_700_000_000);
                h.set_mode(0o644);
                h.set_cksum();
                tar.append_data(&mut h, n, body.as_bytes()).unwrap();
            }
            tar.into_inner().unwrap().flush().unwrap();
            let top = list(&path).unwrap().unwrap();
            assert_eq!(
                names(&top),
                [("README".into(), false), ("src".into(), true)]
            );
            let src = list(&path.join("src")).unwrap().unwrap();
            assert_eq!(
                src[0].modified,
                Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            );
            let out = dir.join(format!("out-{name}"));
            fs::create_dir(&out).unwrap();
            extract(&path, &[PathBuf::from("src")], &out, &mut |_, _| {
                ControlFlow::Continue(())
            })
            .unwrap();
            assert_eq!(
                fs::read_to_string(out.join("src").join("main.rs")).unwrap(),
                "fn main() {}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The new folder with everything in `archive`.
    fn all_of(
        archive: &Path,
        dir: &Path,
        progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> PathBuf {
        let all = extract_all(archive, dir, progress).unwrap();
        assert_eq!((all.made.len(), all.left_out.len()), (1, 0));
        all.made[0].clone()
    }

    /// A TAR with every kind of entry: name, type, mode, and content or
    /// where it leads to.
    #[cfg(unix)]
    fn tar_with(path: &Path, entries: &[(&str, tar::EntryType, u32, &str)]) {
        let mut tar = tar::Builder::new(File::create(path).unwrap());
        for (name, kind, mode, text) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(*kind);
            h.set_mode(*mode);
            h.set_mtime(1_700_000_000);
            h.set_size(0);
            // Set as they are: the crate itself refuses "..".
            h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            let mut data = "";
            if matches!(kind, tar::EntryType::Symlink | tar::EntryType::Link) {
                h.as_old_mut().linkname[..text.len()].copy_from_slice(text.as_bytes());
            } else {
                h.set_size(text.len() as u64);
                data = text;
            }
            h.set_cksum();
            tar.append(&h, data.as_bytes()).unwrap();
        }
        tar.finish().unwrap();
    }

    #[cfg(unix)]
    fn go_on(_: u64, _: u64) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// What a new file or folder gets that asks for `mode`: the umask is off.
    #[cfg(unix)]
    fn allowed(dir: &Path, asked: u32) -> u32 {
        use std::os::unix::fs::OpenOptionsExt;
        let probe = dir.join("probe");
        let mut new = fs::OpenOptions::new();
        new.write(true).create_new(true).mode(asked);
        drop(new.open(&probe).unwrap());
        let got = mode(&probe);
        fs::remove_file(&probe).unwrap();
        got
    }

    #[test]
    #[cfg(unix)]
    fn permissions_are_kept_but_not_setuid() {
        use tar::EntryType::{Directory, Regular};
        let dir = scratch("modes");
        let tar = dir.join("t.tar");
        tar_with(
            &tar,
            &[
                ("private/", Directory, 0o700, ""),
                ("private/run.sh", Regular, 0o755, "#!/bin/sh"),
                ("private/notes", Regular, 0o600, "n"),
                ("private/su", Regular, 0o4755, "s"),
                // Nothing is written to it, which would end its setuid too.
                ("private/su0", Regular, 0o6755, ""),
                ("private/all/", Directory, 0o1777, ""),
                ("private/closed/", Directory, 0o555, ""),
                ("private/closed/a", Regular, 0o444, "a"),
            ],
        );
        let all = extract_all(&tar, &dir, &mut go_on).unwrap();
        assert!(all.left_out.is_empty());
        let top = all.made[0].join("private");
        assert_eq!(mode(&top), 0o700);
        assert_eq!(mode(&top.join("run.sh")), allowed(&dir, 0o755));
        assert_eq!(mode(&top.join("notes")), 0o600);
        assert_eq!(mode(&top.join("su")), allowed(&dir, 0o755));
        assert_eq!(mode(&top.join("su0")), allowed(&dir, 0o755));
        assert_eq!(mode(&top.join("all")), allowed(&dir, 0o777));
        // Its owner can still delete it.
        assert_eq!(mode(&top.join("closed")), allowed(&dir, 0o755));
        assert_eq!(mode(&top.join("closed/a")), allowed(&dir, 0o444));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn a_zip_keeps_the_execute_bit_and_links_there_and_back() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = scratch("zipmodes");
        let src = dir.join("app");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("bin/run"), "x").unwrap();
        fs::write(src.join("plain"), "y").unwrap();
        for (name, mode) in [("bin/run", 0o755), ("plain", 0o640)] {
            fs::set_permissions(src.join(name), fs::Permissions::from_mode(mode)).unwrap();
        }
        symlink("bin/run", src.join("start")).unwrap();
        symlink("../plain", src.join("bin/up")).unwrap();
        let zip = dir.join("app.zip");
        compress_zip(&[src], &zip, &mut go_on).unwrap();
        let listed = list(&zip.join("app")).unwrap().unwrap();
        assert!(listed.iter().any(|e| e.name == "start" && e.link));
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        let done = extract_here(&zip, &out, &mut go_on).unwrap();
        assert_eq!(done.left_out, []);
        let top = out.join("app");
        assert_eq!(mode(&top.join("bin/run")), allowed(&dir, 0o755));
        assert_eq!(mode(&top.join("plain")), allowed(&dir, 0o640));
        assert_eq!(
            fs::read_link(top.join("start")).unwrap(),
            Path::new("bin/run")
        );
        assert_eq!(fs::read_to_string(top.join("bin/up")).unwrap(), "y");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn links_never_lead_out_of_the_folder() {
        use tar::EntryType::{Directory, Fifo, Link, Regular, Symlink};
        let dir = scratch("links");
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret"), "s").unwrap();
        let tar = dir.join("t.tar");
        let absolute = outside.to_str().unwrap();
        let entries = [
            // Fine: they stay inside.
            ("a/", Directory, 0o755, ""),
            ("a/file", Regular, 0o644, "data"),
            ("a/near", Symlink, 0o777, "file"),
            ("a/up", Symlink, 0o777, "../b/other"),
            ("b/other", Regular, 0o644, "other"),
            ("b/twin", Link, 0o644, "a/file"),
            // A folder's name that is a link first: what goes below it must
            // not go where the link leads.
            ("x", Symlink, 0o777, "../outside"),
            ("x/evil", Regular, 0o644, "evil"),
            ("y", Symlink, 0o777, absolute),
            ("y/evil", Regular, 0o644, "evil"),
            // The same with the link after, and a file through a good link.
            ("z/evil", Regular, 0o644, "evil"),
            ("z", Symlink, 0o777, absolute),
            ("good", Symlink, 0o777, "a"),
            ("good/file", Regular, 0o644, "through"),
            // Out of it only with the help of another link.
            ("a/deep/top", Symlink, 0o777, "../.."),
            ("a/deep/out", Symlink, 0o777, "top/../outside"),
            // Files that are not in the archive.
            ("grab", Link, 0o644, "../outside/secret"),
            ("grab2", Link, 0o644, "/etc/passwd"),
            ("pipe", Fifo, 0o644, ""),
        ];
        tar_with(&tar, &entries);
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        let done = extract_here(&tar, &out, &mut go_on).unwrap();

        let read = |name: &str| fs::read_to_string(out.join(name)).unwrap();
        let leads = |name: &str| fs::read_link(out.join(name)).unwrap();
        assert_eq!(
            (read("a/near"), read("a/up")),
            ("data".into(), "other".into())
        );
        assert_eq!(leads("a/up"), Path::new("../b/other"));
        assert_eq!(leads("a/deep/top"), Path::new("../.."));
        // A file of its own, with the other's data.
        assert_eq!(read("b/twin"), "data");
        assert!(fs::symlink_metadata(out.join("b/twin")).unwrap().is_file());
        // Real folders, and the good link beside its namesake.
        for name in ["x", "y", "z", "good"] {
            assert!(fs::symlink_metadata(out.join(name)).unwrap().is_dir());
        }
        assert_eq!(read("a/file"), "data");
        assert_eq!(leads("good (2)"), Path::new("a"));

        let mut left: Vec<_> = done
            .left_out
            .iter()
            .map(|l| l.path.to_str().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "a/deep/out",
                "grab",
                "grab2",
                "pipe",
                "x (2)",
                "y (2)",
                "z (2)"
            ]
        );
        assert!(done.made.iter().all(|p| is_there(p)));
        // Nothing came to be outside.
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        let mut around: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        around.sort();
        assert_eq!(around, ["out", "outside", "t.tar"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn where_links_may_lead() {
        let to = |link: &str, target: &str| {
            link_target(Path::new(link), target.as_bytes())
                .ok()
                .map(|t| t.to_str().unwrap().replace('\\', "/"))
        };
        assert_eq!(to("a/l", "b/./c/"), Some("b/c".into()));
        assert_eq!(to("a/l", "../b"), Some("../b".into()));
        assert_eq!(to("a/l", ".."), Some("..".into()));
        assert_eq!(to("l", "."), Some(".".into()));
        // Named as the file is when it is extracted.
        assert_eq!(to("l", "a:b"), Some("a_b".into()));
        for (link, target) in [
            ("l", "/etc"),
            ("l", ".."),
            ("a/l", "../../b"),
            ("a/l", "b/../c"),
            ("l", ""),
            ("l", "a\0b"),
        ] {
            assert_eq!(to(link, target), None, "{link} -> {target}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn names_in_a_tar_that_are_not_utf8_are_extracted_too() {
        let dir = scratch("tarbytes");
        let tar = dir.join("t.tar");
        let mut out = tar::Builder::new(File::create(&tar).unwrap());
        for name in [&b"caf\xe9"[..], &b"caf\xe8"[..]] {
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_mode(0o644);
            h.as_old_mut().name[..name.len()].copy_from_slice(name);
            h.set_cksum();
            out.append(&h, &name[3..]).unwrap();
        }
        out.finish().unwrap();
        drop(out);
        assert_eq!(
            names(&list(&tar).unwrap().unwrap()),
            [("caf%E8".into(), false), ("caf%E9".into(), false)]
        );
        let all = extract_all(&tar, &dir, &mut go_on).unwrap();
        assert_eq!(fs::read(all.made[0].join("caf%E9")).unwrap(), b"\xe9");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_folder_for_opened_items_is_the_users_own() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let dir = scratch("private");
        let (cache, temp) = (dir.join("cache"), dir.join("tmp"));
        fs::create_dir(&temp).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let root = private_root(Some(&cache), &temp).unwrap();
        assert_eq!(root, cache.join("crowbar-explorer/archives"));
        assert_eq!(mode(&root), 0o700);
        // Closed again if it was opened to others.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(private_root(Some(&cache), &temp).unwrap(), root);
        assert_eq!(mode(&root), 0o700);

        // No cache folder: in the one all share, but not through a link that
        // somebody put there, nor in a file's place.
        let me = fs::metadata(&dir).unwrap().uid();
        let shared = temp.join(format!("crowbar-explorer-{me}"));
        symlink(&cache, &shared).unwrap();
        assert!(private_root(None, &temp).is_err());
        fs::remove_file(&shared).unwrap();
        assert_eq!(private_root(None, &temp).unwrap(), shared);
        assert_eq!(mode(&shared), 0o700);
        // Another user's folder is not taken.
        assert!(private_folder(&shared, me + 1, true).is_err());

        // What is over a day old goes, what is newer stays.
        let (old, new) = (root.join("old"), root.join("new"));
        fs::create_dir_all(old.join("sub")).unwrap();
        fs::create_dir(&new).unwrap();
        let then = SystemTime::now() - Duration::from_secs(90_000);
        File::open(&old).unwrap().set_modified(then).unwrap();
        let made = new_folder_in(&root).unwrap();
        assert!(made.is_dir() && new.is_dir() && !old.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The app lists through [`WithArchives`]: its walks (folder sizes,
    /// searches) leave links unresolved too, and hear what was not read.
    #[test]
    #[cfg(unix)]
    fn a_walk_through_archives_too_leaves_links_alone() {
        let dir = scratch("walk");
        fs::create_dir(dir.join("real")).unwrap();
        std::os::unix::fs::symlink("real", dir.join("link")).unwrap();
        let lister = WithArchives(crate::default_lister());
        let is_dir = |entries: Vec<Entry>| {
            let link = entries.into_iter().find(|e| e.name == "link").unwrap();
            assert!(link.link);
            link.is_dir
        };
        assert!(is_dir(lister.list_all(&dir).unwrap()));
        let mut walked = Vec::new();
        let result = lister.list_in_walk(&dir, &mut |batch| {
            walked.extend(batch);
            ControlFlow::Continue(())
        });
        result.unwrap();
        assert!(!is_dir(walked));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A TAR's bytes: files, and folders where there is no content.
    fn tar_of(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (i, (name, body)) in entries.iter().enumerate() {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.map_or(0, |b| b.len() as u64));
            h.set_mtime(1_700_000_000 + i as u64);
            h.set_mode(0o755);
            if body.is_none() {
                h.set_entry_type(tar::EntryType::Directory);
            }
            tar.append_data(&mut h, name, body.unwrap_or("").as_bytes())
                .unwrap();
        }
        tar.into_inner().unwrap()
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(data).unwrap();
        gz.finish().unwrap()
    }

    /// Every file under `dir`: its path (with '/') and content.
    fn contents(dir: &Path) -> Vec<(String, String)> {
        fn walk(dir: &Path, below: &str, out: &mut Vec<(String, String)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = format!("{below}{}", entry.file_name().to_str().unwrap());
                if entry.path().is_dir() {
                    walk(&entry.path(), &format!("{name}/"), out);
                } else {
                    out.push((name, fs::read_to_string(entry.path()).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, "", &mut out);
        out.sort();
        out
    }

    fn go(_: u64, _: u64) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
        files
            .iter()
            .map(|(n, b)| (n.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn a_tar_gz_of_several_gzip_streams_is_read_whole() {
        let dir = scratch("streams");
        let tar = tar_of(&[("one.txt", Some("1")), ("two.txt", Some("2"))]);
        // The first stream ends with the first file (its header and data).
        let (a, b) = tar.split_at(1024);
        let all = owned(&[("one.txt", "1"), ("two.txt", "2")]);
        let cases: [(&str, Vec<u8>); 5] = [
            ("two", [gzip(a), gzip(b)].concat()),
            (
                "empty-between",
                [gzip(a), gzip(b""), vec![0; 700], gzip(b)].concat(),
            ),
            // What follows the last stream is not the archive's.
            ("zeros", [gzip(&tar), vec![0; 5000]].concat()),
            (
                "garbage",
                [gzip(&tar), b"not gzip at all".to_vec()].concat(),
            ),
            // The same with no end mark in the TAR: it is read to the end.
            (
                "no-end-mark",
                [gzip(&tar[..2048]), b"\x1f\x8bgarbage".to_vec()].concat(),
            ),
        ];
        for (name, bytes) in cases {
            let path = dir.join(format!("{name}.tar.gz"));
            fs::write(&path, bytes).unwrap();
            assert_eq!(list(&path).unwrap().unwrap().len(), 2, "{name}");
            let out = all_of(&path, &dir, &mut go);
            assert_eq!(contents(&out), all, "{name}");
        }
        // A stream cut short is still damage.
        let cut = dir.join("cut.tar.gz");
        let second = gzip(b);
        fs::write(
            &cut,
            [gzip(a), second[..second.len() / 2].to_vec()].concat(),
        )
        .unwrap();
        assert!(list(&cut).unwrap().is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_packed_twice_is_its_last_version() {
        let dir = scratch("twice");
        let tar = tar_of(&[
            ("a.txt", Some("old")),
            ("sub/b.txt", Some("older one")),
            ("sub/c.txt", Some("c")),
            ("a.txt", Some("newer")),
            ("sub/b.txt", Some("new")),
            ("last.txt", Some("l")),
        ]);
        let path = dir.join("t.tar");
        fs::write(&path, tar).unwrap();
        let top = list(&path).unwrap().unwrap();
        assert_eq!(top.len(), 3);
        let a = top.iter().find(|e| e.name == "a.txt").unwrap();
        assert_eq!(a.size, 5);
        assert_eq!(
            a.modified,
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_003))
        );
        assert_eq!(list(&path.join("sub")).unwrap().unwrap().len(), 2);
        assert_eq!(index(&path).unwrap().unwrap().totals(), (4, 10));
        let out = all_of(&path, &dir, &mut go);
        assert_eq!(
            contents(&out),
            owned(&[
                ("a.txt", "newer"),
                ("last.txt", "l"),
                ("sub/b.txt", "new"),
                ("sub/c.txt", "c"),
            ])
        );
        // One file, as Open and Ctrl+C take it; and one asked for twice, by
        // itself and with its folder.
        let one = dir.join("one");
        let made = extract(&path, &[PathBuf::from("a.txt")], &one, &mut go)
            .unwrap()
            .made;
        assert_eq!(made, [one.join("a.txt")]);
        assert_eq!(contents(&one), owned(&[("a.txt", "newer")]));
        let both = dir.join("both");
        let items = [PathBuf::from("sub"), Path::new("sub").join("b.txt")];
        extract(&path, &items, &both, &mut go).unwrap();
        assert_eq!(
            contents(&both),
            owned(&[("b.txt", "new"), ("sub/b.txt", "new"), ("sub/c.txt", "c")])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn different_paths_of_one_name_are_all_kept() {
        let dir = scratch("clash");
        let path = dir.join("t.tar");
        let tar = tar_of(&[
            ("d/a:b.txt", Some("colon")),
            ("d/a_b.txt", Some("line")),
            ("d/a?b.txt", Some("what")),
            // Still the same file, under the name it got.
            ("d/a_b.txt", Some("line, newer")),
            // A file, then a folder of its name, and the other way round.
            ("x", Some("a file")),
            ("x/in.txt", Some("in x")),
            ("x", Some("a newer file")),
            ("y/in.txt", Some("in y")),
            ("y", Some("also a file")),
            ("last.txt", Some("l")),
        ]);
        fs::write(&path, tar).unwrap();
        assert_eq!(
            names(&list(&path).unwrap().unwrap()),
            [
                ("d".into(), true),
                ("last.txt".into(), false),
                ("x".into(), true),
                ("x (2)".into(), false),
                ("y".into(), true),
                ("y (2)".into(), false),
            ]
        );
        let out = all_of(&path, &dir, &mut go);
        assert_eq!(
            contents(&out),
            owned(&[
                ("d/a_b (2).txt", "line, newer"),
                ("d/a_b (3).txt", "what"),
                ("d/a_b.txt", "colon"),
                ("last.txt", "l"),
                ("x (2)", "a newer file"),
                ("x/in.txt", "in x"),
                ("y (2)", "also a file"),
                ("y/in.txt", "in y"),
            ])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_that_differ_by_case_extract_wherever_they_go() {
        let dir = scratch("case");
        let path = dir.join("t.tar");
        let tar = tar_of(&[
            ("Read.txt", Some("big")),
            ("read.txt", Some("small")),
            ("Build", Some("a file")),
            ("build/x", Some("x")),
        ]);
        fs::write(&path, tar).unwrap();
        let out = dir.join("out");
        let made = extract_here(&path, &out, &mut go).unwrap().made;
        // Told where each really is.
        for (path, body) in made.iter().zip(["big", "small", "a file"]) {
            assert_eq!(fs::read_to_string(path).unwrap(), body);
        }
        let expected = if cfg!(windows) {
            ["Build (2)", "Read.txt", "build/x", "read (2).txt"]
        } else {
            ["Build", "Read.txt", "build/x", "read.txt"]
        };
        let found = contents(&out);
        assert_eq!(found.iter().map(|(n, _)| n).collect::<Vec<_>>(), expected);
        let _ = fs::remove_dir_all(&dir);
    }

    /// What a disk where case does not count does, tried where it does.
    #[test]
    fn a_name_found_taken_while_extracting_gets_a_number() {
        let dir = scratch("taken");
        fs::write(dir.join("a.txt"), "there").unwrap();
        let mut tick = |_: u64| ControlFlow::Continue(());
        let mut out = Out {
            tick: &mut tick,
            folders: Folders {
                dest: &dir,
                modes: HashMap::new(),
            },
            renamed: HashMap::new(),
            links: Vec::new(),
            left_out: Vec::new(),
        };
        let job = |path: PathBuf| Job {
            number: 0,
            path,
            modified: None,
            size: 0,
            mode: None,
            link: false,
        };
        let path = dir.join("a.txt");
        out.write_each(&mut &b"new"[..], &[&job(path.clone())])
            .unwrap();
        let at = dir.join("a (2).txt");
        assert_eq!(out.renamed.get(&path), Some(&at));
        assert_eq!(fs::read_to_string(&path).unwrap(), "there");
        assert_eq!(fs::read_to_string(&at).unwrap(), "new");
        let jobs = [
            job(dir.join("Build")),
            job(dir.join("build").join("sub").join("x")),
            job(dir.join("other").join("y")),
        ];
        assert_eq!(folders_first(&jobs, &dir), [dir.join("build")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_seven_zip_with_a_name_twice_gives_the_last() {
        use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
        let dir = scratch("7z-twice");
        let path = dir.join("t.7z");
        let mut writer = ArchiveWriter::create(&path).unwrap();
        for (name, body) in [("a.txt", "old"), ("b.txt", "b"), ("a.txt", "newer")] {
            writer
                .push_archive_entry(ArchiveEntry::new_file(name), Some(body.as_bytes()))
                .unwrap();
        }
        writer.finish().unwrap();
        let out = all_of(&path, &dir, &mut go);
        assert_eq!(contents(&out), owned(&[("a.txt", "newer"), ("b.txt", "b")]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn seven_zips_list_and_extract() {
        let dir = scratch("7z");
        let src = dir.join("src");
        fs::create_dir_all(src.join("music").join("live")).unwrap();
        fs::write(src.join("music").join("live").join("song.txt"), "la la la").unwrap();
        fs::write(src.join("notes.txt"), "remember").unwrap();
        fs::write(src.join("empty.txt"), "").unwrap();
        let path = dir.join("box.7z");
        sevenz_rust2::compress_to_path(&src, &path).unwrap();
        let top = list(&path).unwrap().unwrap();
        assert_eq!(
            names(&top),
            [
                ("empty.txt".into(), false),
                ("music".into(), true),
                ("notes.txt".into(), false)
            ]
        );
        let notes = top.iter().find(|e| e.name == "notes.txt").unwrap();
        assert_eq!(notes.size, 8);
        assert!(notes.modified.is_some());
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        let made = extract(
            &path,
            &[PathBuf::from("music"), PathBuf::from("empty.txt")],
            &out,
            &mut |_, _| ControlFlow::Continue(()),
        )
        .unwrap()
        .made;
        assert_eq!(made, [out.join("music"), out.join("empty.txt")]);
        let song = out.join("music").join("live").join("song.txt");
        assert_eq!(fs::read_to_string(song).unwrap(), "la la la");
        assert_eq!(fs::read(out.join("empty.txt")).unwrap().len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A RAR5 archive put together by hand (files stored, not packed), from
    /// RARLAB's published format: no RAR writer is free to use.
    #[cfg(any(windows, target_os = "linux"))]
    fn make_rar(path: &Path, entries: &[(&str, Option<&[u8]>)]) {
        let entries: Vec<_> = entries.iter().map(|&(n, d)| (n, d, None)).collect();
        make_rar_with_links(path, &entries);
    }

    /// [`make_rar`], where an entry can be a link: its kind (1 a symlink, 4
    /// a hard link, 5 a copy) and what it names.
    #[cfg(any(windows, target_os = "linux"))]
    #[allow(clippy::type_complexity)]
    fn make_rar_with_links(path: &Path, entries: &[(&str, Option<&[u8]>, Option<(u8, &str)>)]) {
        fn vint(mut n: u64, out: &mut Vec<u8>) {
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn block(body: &[u8], out: &mut Vec<u8>) {
            let mut sized = Vec::new();
            vint(body.len() as u64, &mut sized);
            sized.extend_from_slice(body);
            out.extend_from_slice(&crc32fast::hash(&sized).to_le_bytes());
            out.extend_from_slice(&sized);
        }
        let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
        // Main header: type 1, no flags, no archive flags.
        block(&[1, 0, 0], &mut out);
        for (name, data, link) in entries {
            // A record of type 5 in the extra area.
            let mut extra = Vec::new();
            if let Some((kind, to)) = link {
                let mut record = vec![5, *kind, 0];
                vint(to.len() as u64, &mut record);
                record.extend_from_slice(to.as_bytes());
                vint(record.len() as u64, &mut extra);
                extra.extend_from_slice(&record);
            }
            let mut h = Vec::new();
            vint(2, &mut h); // file header
            let bytes = data.unwrap_or_default();
            let flags = if data.is_some() { 0x02 } else { 0 }; // data area
            vint(flags | u64::from(link.is_some()), &mut h);
            if link.is_some() {
                vint(extra.len() as u64, &mut h);
            }
            if data.is_some() {
                vint(bytes.len() as u64, &mut h);
            }
            // Directory 0x01; Unix time 0x02; CRC 0x04.
            let dir = data.is_none();
            vint(if dir { 0x01 | 0x02 } else { 0x02 | 0x04 }, &mut h);
            vint(bytes.len() as u64, &mut h); // unpacked size
            vint(if dir { 0x10 } else { 0x20 }, &mut h); // attributes
            h.extend_from_slice(&1_700_000_000u32.to_le_bytes());
            if !dir {
                h.extend_from_slice(&crc32fast::hash(bytes).to_le_bytes());
            }
            vint(0, &mut h); // compression: version 0, stored
            vint(0, &mut h); // host: Windows
            vint(name.len() as u64, &mut h);
            h.extend_from_slice(name.as_bytes());
            h.extend_from_slice(&extra);
            block(&h, &mut out);
            out.extend_from_slice(bytes);
        }
        // End of archive: type 5, no flags.
        block(&[5, 0, 0], &mut out);
        fs::write(path, out).unwrap();
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn rars_list_and_extract() {
        let dir = scratch("rar");
        let path = dir.join("pack.rar");
        make_rar(
            &path,
            &[
                ("docs", None),
                ("docs/plan.txt", Some(b"step one")),
                ("art/logo.svg", Some(b"<svg/>")),
                ("readme.md", Some(b"# hi")),
            ],
        );
        let top = list(&path).unwrap().unwrap();
        assert_eq!(
            names(&top),
            [
                ("art".into(), true),
                ("docs".into(), true),
                ("readme.md".into(), false)
            ]
        );
        let readme = top.iter().find(|e| e.name == "readme.md").unwrap();
        assert_eq!(readme.size, 4);
        let docs = list(&path.join("docs")).unwrap().unwrap();
        assert_eq!(names(&docs), [("plan.txt".into(), false)]);
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("readme.md"), "mine").unwrap();
        let made = extract(
            &path,
            &[PathBuf::from("docs"), PathBuf::from("readme.md")],
            &out,
            &mut |_, _| ControlFlow::Continue(()),
        )
        .unwrap()
        .made;
        assert_eq!(made, [out.join("docs"), out.join("readme (2).md")]);
        assert_eq!(
            fs::read_to_string(out.join("docs").join("plan.txt")).unwrap(),
            "step one"
        );
        assert_eq!(
            fs::read_to_string(out.join("readme (2).md")).unwrap(),
            "# hi"
        );
        assert_eq!(fs::read_to_string(out.join("readme.md")).unwrap(), "mine");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Names that try to escape, a link to follow out of the folder, a
    /// program: only plain files, all inside.
    #[cfg(target_os = "linux")]
    #[test]
    fn rars_cannot_write_outside_or_make_links() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("rar-evil");
        let path = dir.join("evil.rar");
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        let to = outside.to_str().unwrap();
        make_rar_with_links(
            &path,
            &[
                ("../up.txt", Some(b"up"), None),
                ("/abs.txt", Some(b"abs"), None),
                (r"..\..\back.txt", Some(b"back"), None),
                ("door", Some(b""), Some((1, to))),
                ("door/in.txt", Some(b"in"), None),
                ("win", Some(b""), Some((2, to))),
                ("hard", Some(b""), Some((4, "/etc/passwd"))),
                ("copy", Some(b""), Some((5, "../../../etc/passwd"))),
            ],
        );
        let all = extract_all(&path, &dir, &mut go_on).unwrap();
        let mut left: Vec<_> = all.left_out.iter().map(|l| l.path.as_path()).collect();
        left.sort();
        assert_eq!(left, ["copy", "door (2)", "hard", "win"].map(Path::new));
        let out = all.made[0].clone();
        assert_eq!(out, dir.join("evil"));
        let mut got: Vec<_> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        got.sort();
        assert_eq!(got, [".._.._back.txt", "abs.txt", "door", "up.txt"]);
        assert!(fs::symlink_metadata(out.join("door")).unwrap().is_dir());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        let mode = fs::metadata(out.join("up.txt")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o111, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rars_with_shared_data_and_odd_names_extract() {
        let dir = scratch("rar-same");
        // The archive's own path is not UTF-8.
        let odd = dir.join(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(
            b"b\xff",
        ));
        fs::create_dir(&odd).unwrap();
        let path = odd.join("pack.rar");
        make_rar_with_links(
            &path,
            &[
                ("a/\u{17e}ivot \u{1F600}.txt", Some(b"life"), None),
                (
                    "a/copy.txt",
                    Some(b""),
                    Some((5, "a/\u{17e}ivot \u{1F600}.txt")),
                ),
                ("hard.txt", Some(b""), Some((4, "a/copy.txt"))),
            ],
        );
        let top = list(&path).unwrap().unwrap();
        assert_eq!(top.iter().find(|e| e.name == "hard.txt").unwrap().size, 4);
        let when = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(top[1].modified.or(top[0].modified), Some(when));
        let mut last = (0, 0);
        let out = all_of(&path, &dir, &mut |done, total| {
            last = (done, total);
            ControlFlow::Continue(())
        });
        assert_eq!(last, (12, 12));
        for name in ["a/\u{17e}ivot \u{1F600}.txt", "a/copy.txt", "hard.txt"] {
            assert_eq!(fs::read(out.join(name)).unwrap(), b"life", "{name}");
            let made = fs::metadata(out.join(name)).unwrap();
            assert_eq!(made.modified().unwrap(), when, "{name}");
        }
        // Only the copy: its data comes from the entry it names.
        let one = dir.join("one");
        fs::create_dir(&one).unwrap();
        let items = [PathBuf::from("hard.txt")];
        extract(&path, &items, &one, &mut |_, _| ControlFlow::Continue(())).unwrap();
        assert_eq!(fs::read(one.join("hard.txt")).unwrap(), b"life");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_rar_stopped_or_damaged_leaves_no_file() {
        let dir = scratch("rar-stop");
        let path = dir.join("pack.rar");
        let big = vec![b'x'; 10_000_000];
        make_rar(&path, &[("big.bin", Some(&big))]);
        let items = [PathBuf::from("big.bin")];
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        // Stopped inside the file, not only after it.
        let mut heard = 0;
        let stopped = extract(&path, &items, &out, &mut |done, total| {
            heard = done;
            assert_eq!(total, 10_000_000);
            if done > 0 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(heard > 0 && heard < 10_000_000, "{heard}");
        assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
        // One byte of the data changed: the checksum tells.
        let mut bytes = fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        let bad = dir.join("bad.rar");
        fs::write(&bad, &bytes).unwrap();
        let damaged = extract(&bad, &items, &out, &mut |_, _| ControlFlow::Continue(()));
        assert_eq!(damaged.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
        // Cut short anywhere: an answer or an error, never a crash.
        make_rar(&path, &[("docs", None), ("docs/a.txt", Some(b"abc"))]);
        let whole = fs::read(&path).unwrap();
        for len in 0..whole.len() {
            let cut = dir.join(format!("cut{len}.rar"));
            fs::write(&cut, &whole[..len]).unwrap();
            if list(&cut).unwrap().is_ok() {
                let _ = extract_all(&cut, &out, &mut |_, _| ControlFlow::Continue(()));
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_archives_are_errors_not_panics() {
        let dir = scratch("bad");
        let zip = dir.join("bad.zip");
        fs::write(&zip, b"PK\x03\x04 not really a zip").unwrap();
        assert!(list(&zip).unwrap().is_err());
        let tgz = dir.join("bad.tgz");
        fs::write(&tgz, b"not gzip").unwrap();
        assert!(list(&tgz).unwrap().is_err());
        for name in ["bad.7z", "bad.rar"] {
            let p = dir.join(name);
            fs::write(&p, b"Rar!\x1a\x07\x01\x00 nothing after").unwrap();
            let got = list(&p).unwrap();
            assert!(got.is_err(), "{name}: {got:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Summer and winter: a time put in a ZIP comes back the same.
    #[cfg(target_os = "linux")]
    #[test]
    fn zip_times_are_local_both_ways() {
        for secs in [1_705_320_000, 1_721_044_800] {
            let (y, mo, d, h, mi, s) = local_parts(secs).unwrap();
            let back = local_time(y, mo, d, h, mi, s);
            let want = UNIX_EPOCH + Duration::from_secs(secs as u64);
            assert_eq!(back, Some(want));
        }
        assert_eq!(local_time(2024, 0, 1, 0, 0, 0), None);
    }

    #[test]
    fn names_are_made_safe() {
        assert_eq!(clean_parts(r"../a\.\b//c"), ["a", "b", "c"]);
        assert_eq!(clean_parts("C:/x"), ["x"]);
        assert_eq!(clean_parts("a/b:c?"), ["a", "b_c_"]);
        assert_eq!(safe_name("a:b?"), "a_b_");
        assert_eq!(safe_name("con.txt"), "_con.txt");
        assert_eq!(safe_name("dots..."), "dots");
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2024, 2, 29), 19_782);
    }
}
