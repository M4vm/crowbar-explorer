//! The Linux trash, as the freedesktop.org Trash specification has it, so
//! the desktop's own Trash (GNOME Files, Dolphin, ...) lists, restores and
//! empties what Crowbar put there.
//!
//! An item moves into `files/` of a trash on its own filesystem (a rename,
//! never a copy): the home trash (`$XDG_DATA_HOME/Trash`, else
//! `~/.local/share/Trash`) for the home filesystem, `<mount>/.Trash-<uid>`
//! for others. `info/<name>.trashinfo` says where it came from and when.
//!
//! A trash is shown as its `files/` folder: what [`bin_of`] finds in a path.

use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

/// Moves `item` to the trash; returns where it is there (in `files/`).
pub fn trash(item: &Path) -> io::Result<PathBuf> {
    if bin_of(&std::path::absolute(item)?).is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is in the trash already",
        ));
    }
    let home = home_trash()?;
    let device = fs::symlink_metadata(item)?.dev();
    // The home trash's filesystem: its folder, or the nearest one that exists.
    let home_device = home
        .ancestors()
        .find_map(|p| fs::metadata(p).ok())
        .map(|m| m.dev());
    let root = if home_device == Some(device) {
        home
    } else {
        let mount = mount_point(item, device)?;
        mount.join(format!(".Trash-{}", uid()))
    };
    trash_in(item, &root)
}

/// Puts a trashed item (`bin`, in a trash's `files/`) back at `to`, and
/// removes its `.trashinfo`. Refuses if `to` is taken.
pub fn restore(bin: &Path, to: &Path) -> io::Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::queue::rename_no_replace(bin, to).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => {
            io::Error::new(e.kind(), format!("{} is taken", to.display()))
        }
        _ => e,
    })?;
    forget(bin);
    Ok(())
}

/// The `files/` folder of the trash that `path` is in, or is. From the path
/// alone: nothing is read, so the UI may ask.
pub fn bin_of(path: &Path) -> Option<&Path> {
    let home = home_trash().ok();
    path.ancestors().find(|dir| {
        let Some(root) = dir.parent().filter(|_| dir.ends_with("files")) else {
            return false;
        };
        home.as_deref() == Some(root) || mount_of(root).is_some()
    })
}

/// The mount a trash at `root` is for: `<mount>/.Trash-<uid>`, or
/// `<mount>/.Trash/<uid>` (made by an administrator for everyone).
fn mount_of(root: &Path) -> Option<&Path> {
    let (parent, uid) = (root.parent()?, uid().to_string());
    if root.file_name()? == format!(".Trash-{uid}").as_str() {
        Some(parent)
    } else if root.ends_with(Path::new(".Trash").join(uid)) {
        parent.parent()
    } else {
        None
    }
}

/// The home trash's `files/`, made if missing.
pub fn home_bin() -> io::Result<PathBuf> {
    let root = home_trash()?;
    if let Some(data) = root.parent() {
        fs::create_dir_all(data)?;
    }
    make(&root)?;
    Ok(root.join("files"))
}

/// The `files/` of this user's trashes on other local disks, those with
/// something in them, each with the disk's mount point.
pub fn other_bins() -> Vec<(PathBuf, PathBuf)> {
    let mounts = crate::mounts::Mounts::read();
    let mut out = Vec::new();
    for mount in mounts.local() {
        for root in [
            mount.join(format!(".Trash-{}", uid())),
            mount.join(".Trash").join(uid().to_string()),
        ] {
            let files = root.join("files");
            let filled = is_own(&files)
                && fs::read_dir(&files).is_ok_and(|mut items| items.next().is_some());
            if filled {
                out.push((mount.to_path_buf(), files));
            }
        }
    }
    out
}

/// Puts `bin`, an item in a trash's `files/`, back where its `.trashinfo`
/// says it was; returns that path.
pub fn put_back(bin: &Path) -> io::Result<PathBuf> {
    let to = origin(bin)?;
    restore(bin, &to)?;
    Ok(to)
}

/// Where `bin` was before it was trashed.
fn origin(bin: &Path) -> io::Result<PathBuf> {
    let unknown = |why: &str| {
        let name = bin.file_name().unwrap_or_default().display();
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("the trash does not say where {name} was ({why})"),
        )
    };
    let info = info_of(bin).ok_or_else(|| unknown("not in a trash"))?;
    let text = fs::read_to_string(info).map_err(|e| unknown(&e.to_string()))?;
    let path = text
        .lines()
        .find_map(|line| line.strip_prefix("Path="))
        .map(decode)
        .ok_or_else(|| unknown("no path in its record"))?;
    if path.is_absolute() {
        return Ok(path);
    }
    // Relative to the mount, for a trash that is not the home one.
    let mount = bin.parent().and_then(Path::parent).and_then(mount_of);
    let inside = path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    match mount {
        Some(mount) if inside => Ok(mount.join(path)),
        _ => Err(unknown("its record is not valid")),
    }
}

/// The `.trashinfo` of `bin`, an item in a trash's `files/`.
fn info_of(bin: &Path) -> Option<PathBuf> {
    let mut info = bin.file_name()?.to_owned();
    info.push(".trashinfo");
    Some(bin.parent()?.parent()?.join("info").join(info))
}

/// Removes the record of `bin`, which has left the trash. Call it for
/// items directly in a trash's `files/` only.
fn forget(bin: &Path) {
    if let Some(info) = info_of(bin) {
        let _ = fs::remove_file(info);
    }
}

/// Deletes `item` for good, with its record if it was in a trash. A link
/// is deleted, not what it points to; an item already gone is no error.
pub(crate) fn erase(item: &Path) -> io::Result<()> {
    let gone = |r: io::Result<()>| match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    };
    match fs::symlink_metadata(item) {
        Ok(meta) if meta.is_dir() => gone(fs::remove_dir_all(item))?,
        Ok(_) => gone(fs::remove_file(item))?,
        Err(e) => gone(Err(e))?,
    }
    if item.parent().is_some_and(|dir| bin_of(item) == Some(dir)) {
        forget(item);
    }
    Ok(())
}

/// Deletes everything in the trash whose `files/` folder is `files`, for
/// good. Goes on past what it cannot delete, then says how much is left.
pub fn empty(files: &Path) -> io::Result<()> {
    if bin_of(files) != Some(files) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a trash", files.display()),
        ));
    }
    if files.parent().and_then(mount_of).is_some() && !is_own(files) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is a link, or another user's", files.display()),
        ));
    }
    let mut first = None;
    let mut left = 0u64;
    for item in fs::read_dir(files)? {
        let item = item?.path();
        match erase(&item) {
            Ok(()) => {}
            Err(e) => {
                left += 1;
                first.get_or_insert(e);
            }
        }
    }
    if let Some(e) = first {
        let items = if left == 1 { "item" } else { "items" };
        return Err(io::Error::new(
            e.kind(),
            format!("{left} {items} could not be deleted ({e})"),
        ));
    }
    // The other programs' cache of folder sizes: made again when needed.
    if let Some(root) = files.parent() {
        let _ = fs::remove_file(root.join("directorysizes"));
    }
    Ok(())
}

/// Whether a trash on a disk is real folders of this user's: a link there
/// (on a disk from elsewhere) could lead emptying to any other folder.
fn is_own(files: &Path) -> bool {
    files
        .ancestors()
        .take(2)
        .all(|dir| fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir() && meta.uid() == uid()))
}

fn uid() -> u32 {
    // SAFETY: getuid cannot fail and touches no memory.
    unsafe { libc::getuid() }
}

/// `$XDG_DATA_HOME/Trash`, else `~/.local/share/Trash`.
fn home_trash() -> io::Result<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home folder for the trash"))?;
    Ok(data.join("Trash"))
}

/// The top folder of the filesystem `item` (on `device`) lives on.
fn mount_point(item: &Path, device: u64) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(item)?;
    let mut top = absolute.parent().unwrap_or(&absolute).to_path_buf();
    while let Some(parent) = top.parent() {
        match fs::metadata(parent) {
            Ok(m) if m.dev() == device => top = parent.to_path_buf(),
            _ => break,
        }
    }
    Ok(top)
}

/// Makes the trash at `root` if it is missing, for its owner only; its
/// `files/` and `info/`.
fn make(root: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let (files, info) = (root.join("files"), root.join("info"));
    for dir in [root, &files, &info] {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok((files, info))
}

/// Moves `item` into the trash at `root` (made if missing, owner only).
pub(crate) fn trash_in(item: &Path, root: &Path) -> io::Result<PathBuf> {
    let (files, info) = make(root)?;
    let absolute = std::path::absolute(item)?;
    let name = absolute
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?
        .to_owned();
    let record = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        encode(absolute.as_os_str().as_bytes()),
        now_local()
    );
    // The .trashinfo is made first, new only: it claims the name.
    for n in 1u32.. {
        let taken = trash_name(&name, n);
        let mut info_name = taken.clone();
        info_name.push(".trashinfo");
        let info_path = info.join(&info_name);
        let target = files.join(&taken);
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let moved = file
            .write_all(record.as_bytes())
            .and_then(|()| crate::queue::rename_no_replace(&absolute, &target));
        let Err(e) = moved else {
            return Ok(target);
        };
        let _ = fs::remove_file(&info_path);
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    Err(io::Error::other("no free name in the trash"))
}

/// The longest name a Linux filesystem takes, in bytes.
const NAME_MAX: usize = 255;

/// The name `name` gets in `files/`: the `n`th try adds ".n". Shortened
/// (the extension kept) so that its `.trashinfo` still fits in `NAME_MAX`;
/// where it came from is in the `.trashinfo`, so nothing is lost.
fn trash_name(name: &std::ffi::OsStr, n: u32) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let room = NAME_MAX - ".trashinfo".len();
    let bytes = name.as_bytes();
    let suffix = if n > 1 {
        format!(".{n}")
    } else {
        String::new()
    };
    let mut out = if bytes.len() + suffix.len() <= room {
        bytes.to_vec()
    } else {
        // A short extension stays ("…report.pdf"); a dot first is a hidden
        // file, not an extension.
        let ext = match bytes.iter().rposition(|&b| b == b'.') {
            Some(dot) if dot > 0 && bytes.len() - dot <= 16 => &bytes[dot..],
            _ => &[][..],
        };
        let stem = &bytes[..bytes.len() - ext.len()];
        let mut keep = room - ext.len() - suffix.len();
        // Cut between characters, not inside one.
        while keep > 0 && keep < stem.len() && stem[keep] & 0xC0 == 0x80 {
            keep -= 1;
        }
        let mut out = stem[..keep.min(stem.len())].to_vec();
        out.extend_from_slice(ext);
        out
    };
    out.extend_from_slice(suffix.as_bytes());
    std::ffi::OsString::from_vec(out)
}

/// Percent-encodes a path for `Path=`, keeping `/` and unreserved bytes.
fn encode(path: &[u8]) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `YYYY-MM-DDThh:mm:ss` in local time, as the spec asks.
fn now_local() -> String {
    // SAFETY: time with a null pointer only returns the time.
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    // SAFETY: an all-zero tm is a valid value to be filled in.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals; localtime_r is thread-safe.
    if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
        return String::from("1970-01-01T00:00:00");
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// The path a `.trashinfo` names, its `%XX` escapes undone.
fn decode(text: &str) -> PathBuf {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]);
            if let Some(b) = hex.ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    PathBuf::from(OsString::from_vec(out))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Test setup and checks.
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-trash-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn long_names_are_shortened_to_fit() {
        use std::ffi::OsStr;
        assert_eq!(trash_name(OsStr::new("a.txt"), 1), "a.txt");
        assert_eq!(trash_name(OsStr::new("a.txt"), 2), "a.txt.2");
        let long = format!("{}.pdf", "x".repeat(250));
        let short = trash_name(OsStr::new(&long), 1);
        assert_eq!(short.len(), 245);
        assert!(short.as_bytes().ends_with(b"x.pdf"));
        assert_eq!(trash_name(OsStr::new(&long), 12).len(), 245);
        // Cut between characters: "é" is 2 bytes.
        let accents = "é".repeat(127);
        let cut = trash_name(OsStr::new(&accents), 1);
        assert!(cut.to_str().is_some());
        assert!(cut.len() <= 245);

        // A 250-byte name goes to the trash and comes back.
        let dir = scratch("long");
        let item = dir.join(&long);
        fs::write(&item, "long").unwrap();
        let bin = trash_in(&item, &dir.join("Trash")).unwrap();
        assert!(fs::symlink_metadata(&item).is_err());
        restore(&bin, &item).unwrap();
        assert_eq!(fs::read_to_string(&item).unwrap(), "long");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trashes_records_and_restores() {
        let dir = scratch("round");
        let bin = dir.join("Trash");
        let item = dir.join("a report #1.txt");
        fs::write(&item, "x").unwrap();
        let trashed = trash_in(&item, &bin).unwrap();
        assert!(!item.exists());
        assert_eq!(trashed, bin.join("files/a report #1.txt"));
        let info = fs::read_to_string(bin.join("info/a report #1.txt.trashinfo")).unwrap();
        let path = info.lines().find_map(|l| l.strip_prefix("Path=")).unwrap();
        assert!(path.ends_with("/a%20report%20%231.txt"), "{path}");
        assert_eq!(decode(path), item);
        assert!(info.contains("\nDeletionDate=20"));

        // The same name again gets ".2".
        fs::write(&item, "y").unwrap();
        let second = trash_in(&item, &bin).unwrap();
        assert_eq!(second, bin.join("files/a report #1.txt.2"));

        restore(&trashed, &item).unwrap();
        assert_eq!(fs::read_to_string(&item).unwrap(), "x");
        assert!(!bin.join("info/a report #1.txt.trashinfo").exists());
        // A taken place is refused, and the item stays in the trash.
        assert_eq!(
            restore(&second, &item).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(second.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folders_go_whole() {
        let dir = scratch("folder");
        let bin = dir.join("Trash");
        let folder = dir.join("photos");
        fs::create_dir_all(folder.join("2024")).unwrap();
        fs::write(folder.join("2024/beach.jpg"), "x").unwrap();
        let trashed = trash_in(&folder, &bin).unwrap();
        assert!(trashed.join("2024/beach.jpg").exists());
        restore(&trashed, &folder).unwrap();
        assert!(folder.join("2024/beach.jpg").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A trash as on another disk: `<dir>/.Trash-<uid>`.
    fn disk_trash(dir: &Path) -> PathBuf {
        dir.join(format!(".Trash-{}", uid()))
    }

    #[test]
    fn a_trash_is_known_by_its_path() {
        let home = home_trash().unwrap().join("files");
        assert_eq!(bin_of(&home), Some(home.as_path()));
        assert_eq!(bin_of(&home.join("a/b")), Some(home.as_path()));
        assert_eq!(bin_of(home.parent().unwrap()), None);
        let disk = disk_trash(Path::new("/mnt/usb")).join("files");
        assert_eq!(bin_of(&disk.join("x")), Some(disk.as_path()));
        let shared = PathBuf::from(format!("/mnt/usb/.Trash/{}/files", uid()));
        assert_eq!(bin_of(&shared), Some(shared.as_path()));
        assert_eq!(
            mount_of(shared.parent().unwrap()),
            Some(Path::new("/mnt/usb"))
        );
        for no in ["/home/me/files", "/mnt/usb/.Trash-x/files/a", "/", "files"] {
            assert_eq!(bin_of(Path::new(no)), None, "{no}");
        }
    }

    #[test]
    fn items_go_back_where_their_record_says() {
        let dir = scratch("putback");
        let root = disk_trash(&dir);
        let item = dir.join("é 100%.txt");
        fs::write(&item, b"x").unwrap();
        let bin = trash_in(&item, &root).unwrap();
        // It is in the trash: not trashed again.
        assert!(trash(&bin).is_err());
        assert_eq!(put_back(&bin).unwrap(), item);
        assert!(item.exists());
        assert!(!info_of(&bin).unwrap().exists());
        // Other programs write paths relative to the disk.
        let bin = trash_in(&item, &root).unwrap();
        let info = info_of(&bin).unwrap();
        fs::write(&info, "[Trash Info]\nPath=sub/b.txt\n").unwrap();
        assert_eq!(put_back(&bin).unwrap(), dir.join("sub/b.txt"));
        // Never out of the disk, and not without a record.
        let bin = trash_in(&dir.join("sub/b.txt"), &root).unwrap();
        let info = info_of(&bin).unwrap();
        fs::write(&info, "[Trash Info]\nPath=../b.txt\n").unwrap();
        assert!(put_back(&bin).is_err());
        fs::remove_file(&info).unwrap();
        assert!(put_back(&bin).is_err());
        assert!(bin.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn emptying_takes_everything_but_what_links_point_to() {
        let dir = scratch("empty");
        let root = disk_trash(&dir);
        let kept = dir.join("kept");
        fs::create_dir_all(&kept).unwrap();
        fs::write(kept.join("safe.txt"), b"x").unwrap();
        let folder = dir.join("folder");
        fs::create_dir_all(folder.join("deep")).unwrap();
        std::os::unix::fs::symlink(&kept, folder.join("deep/link")).unwrap();
        let (file, link) = (dir.join("a.txt"), dir.join("link"));
        fs::write(&file, b"x").unwrap();
        std::os::unix::fs::symlink(&kept, &link).unwrap();
        for item in [&folder, &file, &link] {
            trash_in(item, &root).unwrap();
        }
        // One item for good, with its record.
        erase(&root.join("files/a.txt")).unwrap();
        assert!(!root.join("info/a.txt.trashinfo").exists());
        assert!(root.join("info/link.trashinfo").exists());
        empty(&root.join("files")).unwrap();
        for part in ["files", "info"] {
            assert_eq!(fs::read_dir(root.join(part)).unwrap().count(), 0, "{part}");
        }
        assert!(kept.join("safe.txt").exists());
        // A trash that is a link to somewhere else is left alone.
        fs::remove_dir(root.join("files")).unwrap();
        std::os::unix::fs::symlink(&kept, root.join("files")).unwrap();
        assert!(empty(&root.join("files")).is_err());
        // Only a trash can be emptied.
        assert!(empty(&kept).is_err());
        assert!(kept.join("safe.txt").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_trash_folders_are_private() {
        let dir = scratch("mode");
        let bin = dir.join("Trash");
        let item = dir.join("x");
        fs::write(&item, "x").unwrap();
        trash_in(&item, &bin).unwrap();
        for d in [&bin, &bin.join("files"), &bin.join("info")] {
            assert_eq!(fs::metadata(d).unwrap().mode() & 0o777, 0o700);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
