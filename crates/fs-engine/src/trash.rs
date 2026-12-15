//! The Linux trash, as the freedesktop.org Trash specification has it, so
//! the desktop's own Trash (GNOME Files, Dolphin, ...) lists, restores and
//! empties what Crowbar put there.
//!
//! An item moves into `files/` of a trash on its own filesystem (a rename,
//! never a copy): the home trash (`$XDG_DATA_HOME/Trash`, else
//! `~/.local/share/Trash`) for the home filesystem, `<mount>/.Trash-<uid>`
//! for others. `info/<name>.trashinfo` says where it came from and when.

use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

/// Moves `item` to the trash; returns where it is there (in `files/`).
pub fn trash(item: &Path) -> io::Result<PathBuf> {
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
        // SAFETY: getuid cannot fail and touches no memory.
        let uid = unsafe { libc::getuid() };
        mount.join(format!(".Trash-{uid}"))
    };
    trash_in(item, &root)
}

/// Puts a trashed item (`bin`, in a trash's `files/`) back at `to`, and
/// removes its `.trashinfo`. Refuses if `to` is taken.
pub fn restore(bin: &Path, to: &Path) -> io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is taken", to.display()),
        ));
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(bin, to)?;
    if let (Some(name), Some(root)) = (bin.file_name(), bin.parent().and_then(Path::parent)) {
        let mut info = name.to_owned();
        info.push(".trashinfo");
        let _ = fs::remove_file(root.join("info").join(info));
    }
    Ok(())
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

/// Moves `item` into the trash at `root` (made if missing, owner only).
pub(crate) fn trash_in(item: &Path, root: &Path) -> io::Result<PathBuf> {
    let files = root.join("files");
    let info = root.join("info");
    for dir in [root, &files, &info] {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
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
            .and_then(|()| fs::rename(&absolute, &target));
        if let Err(e) = moved {
            let _ = fs::remove_file(&info_path);
            return Err(e);
        }
        return Ok(target);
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

/// The original path a `.trashinfo` names (for tests and listing).
#[cfg(test)]
fn decode(text: &str) -> PathBuf {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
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
