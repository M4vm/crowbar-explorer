//! What the Properties window reads and changes, for Linux: owners and
//! permissions, checksums, and the notes (tags, rating, comment) that KDE's
//! programs keep in a file's extended attributes.
//!
//! Everything here touches the disk: call it from a background thread.
#![allow(clippy::disallowed_methods)] // Off the UI thread (module doc).

use rustix::fs::{AtFlags, Mode, OFlags, XattrFlags, CWD};
use rustix::io::Errno;
use rustix::process::{Gid, Uid};
use std::fs::{File, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A user or a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: u32,
    pub name: String,
}

/// The name of user `id`; its number when `/etc/passwd` has none (accounts
/// from a directory service).
pub fn user_name(id: u32) -> String {
    name_in("/etc/passwd", id)
}

pub fn group_name(id: u32) -> String {
    name_in("/etc/group", id)
}

fn name_in(file: &str, id: u32) -> String {
    accounts(&std::fs::read_to_string(file).unwrap_or_default())
        .find(|a| a.id == id)
        .map_or_else(|| id.to_string(), |a| a.name)
}

/// The lines of `/etc/passwd` or `/etc/group` (`name:x:id:...`).
fn accounts(text: &str) -> impl Iterator<Item = Account> + '_ {
    text.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?.to_owned();
        let id = fields.nth(1)?.parse().ok()?;
        Some(Account { id, name })
    })
}

/// What this user may do to an item's owner and permissions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rights {
    /// Its permissions: its owner and root may change them.
    pub mode: bool,
    /// The groups it can be given to; empty when it cannot.
    pub groups: Vec<Account>,
    /// The users it can be given to: root only.
    pub users: Vec<Account>,
}

/// The rights over items owned by all of `owners`.
pub fn rights(owners: &[u32]) -> Rights {
    let me = rustix::process::geteuid().as_raw();
    let root = me == 0;
    if !root && owners.iter().any(|&o| o != me) {
        return Rights::default();
    }
    let all = |file: &str| -> Vec<Account> {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        let mut all: Vec<Account> = accounts(&text).collect();
        all.sort_by_key(|a| a.name.to_lowercase());
        all
    };
    if root {
        return Rights {
            mode: true,
            groups: all("/etc/group"),
            users: all("/etc/passwd"),
        };
    }
    let mut ids: Vec<u32> = rustix::process::getgroups()
        .unwrap_or_default()
        .into_iter()
        .chain([rustix::process::getegid()])
        .map(|g| g.as_raw())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let mut groups: Vec<Account> = ids
        .into_iter()
        .map(|id| Account {
            id,
            name: group_name(id),
        })
        .collect();
    groups.sort_by_key(|a| a.name.to_lowercase());
    Rights {
        mode: true,
        groups,
        users: Vec::new(),
    }
}

/// Whether `path` has access rules for more users or groups than its three
/// (an ACL): its group bits are then the most those may do.
pub fn has_acl(path: &Path) -> bool {
    let mut none: [u8; 0] = [];
    rustix::fs::lgetxattr(path, "system.posix_acl_access", &mut none).is_ok()
}

/// Read and write for everyone: what a folder's change does to the files in
/// it; what they may be run by stays as it is.
const READ_WRITE: u32 = 0o666;

/// A change of owner and permissions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessChange {
    /// The permission bits to change...
    pub touch: u32,
    /// ...and what they become.
    pub bits: u32,
    /// Folders can be opened by those who may read them: for files and
    /// folders changed together by "can view" alone.
    pub open_folders: bool,
    pub user: Option<u32>,
    pub group: Option<u32>,
    /// Everything in the folders too.
    pub inside: bool,
}

impl AccessChange {
    pub fn is_empty(&self) -> bool {
        self.touch == 0 && self.user.is_none() && self.group.is_none()
    }

    /// The permissions of an item that has `old` now. `below`: it is inside
    /// a folder that was changed.
    fn mode(&self, old: u32, is_dir: bool, below: bool) -> u32 {
        let (mut touch, mut bits) = (self.touch, self.bits & self.touch);
        if is_dir && self.open_folders {
            touch |= (touch & 0o444) >> 2;
            bits |= (bits & 0o444) >> 2;
        }
        if below && !is_dir {
            touch &= READ_WRITE;
            bits &= READ_WRITE;
        }
        (old & !touch) | bits
    }
}

/// Makes `change` to `items`. Links are left alone, also inside folders.
/// Goes on after an item that cannot be changed; the failures come back.
pub fn change_access(
    items: &[PathBuf],
    change: &AccessChange,
    stop: &AtomicBool,
) -> Vec<(PathBuf, io::Error)> {
    let mut failed = Vec::new();
    for item in items {
        change_one(item, item, change, false, stop, &mut failed);
    }
    failed
}

/// `at` opens the item, `shown` is its path to name it by.
fn change_one(
    at: &Path,
    shown: &Path,
    change: &AccessChange,
    below: bool,
    stop: &AtomicBool,
    failed: &mut Vec<(PathBuf, io::Error)>,
) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let mut run = || -> io::Result<()> {
        // Held by a descriptor and never by name again: an item swapped for
        // a link meanwhile cannot lead the change elsewhere (it may be root
        // changing a folder others write to).
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd: OwnedFd = rustix::fs::openat(CWD, at, flags, Mode::empty())?;
        let stat = rustix::fs::fstat(&fd)?;
        let kind = stat.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            return Ok(());
        }
        let is_dir = kind == libc::S_IFDIR;
        let held = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
        let user = change.user.filter(|&id| id != stat.st_uid);
        let group = change.group.filter(|&id| id != stat.st_gid);
        let given = user.is_some() || group.is_some();
        if given {
            rustix::fs::chownat(
                &fd,
                "",
                user.map(Uid::from_raw),
                group.map(Gid::from_raw),
                AtFlags::EMPTY_PATH,
            )?;
        }
        let old = stat.st_mode & 0o7777;
        let new = change.mode(old, is_dir, below);
        // Giving a file away clears its set-ID bits: set again.
        let set = || -> io::Result<()> {
            if new != old || (given && new & 0o6000 != 0) {
                std::fs::set_permissions(&held, Permissions::from_mode(new))?;
            }
            Ok(())
        };
        if !(is_dir && change.inside) {
            return set();
        }
        // A folder its owner can no longer open: what is in it goes first.
        let closes = new & 0o500 != 0o500 && old & 0o500 == 0o500;
        if !closes {
            set()?;
        }
        let names: Vec<_> = std::fs::read_dir(&held)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        for name in names {
            let (at, shown) = (held.join(&name), shown.join(&name));
            change_one(&at, &shown, change, true, stop, failed);
        }
        if closes && !stop.load(Ordering::Relaxed) {
            set()?;
        }
        Ok(())
    };
    let result = run();
    if let Err(e) = result {
        failed.push((shown.to_path_buf(), e));
    }
}

/// A checksum's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sum {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl Sum {
    pub const ALL: [Sum; 4] = [Sum::Md5, Sum::Sha1, Sum::Sha256, Sum::Sha512];

    pub fn name(self) -> &'static str {
        match self {
            Sum::Md5 => "MD5",
            Sum::Sha1 => "SHA1",
            Sum::Sha256 => "SHA256",
            Sum::Sha512 => "SHA512",
        }
    }

    /// The kind `text` is: hexadecimal of one of the four lengths.
    pub fn of(text: &str) -> Option<Sum> {
        if !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        match text.len() {
            32 => Some(Sum::Md5),
            40 => Some(Sum::Sha1),
            64 => Some(Sum::Sha256),
            128 => Some(Sum::Sha512),
            _ => None,
        }
    }
}

/// The checksum of the file at `path`, in lower-case hexadecimal. `read`
/// counts the bytes done. [`io::ErrorKind::Interrupted`] once `stop` is set.
pub fn checksum(path: &Path, sum: Sum, stop: &AtomicBool, read: &AtomicU64) -> io::Result<String> {
    use sha2::Digest;
    // Opening a pipe would wait for a writer.
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut file = File::open(path)?;
    let mut each = |take: &mut dyn FnMut(&[u8])| -> io::Result<()> {
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = match file.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            take(&buffer[..n]);
            read.fetch_add(n as u64, Ordering::Relaxed);
        }
    };
    let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };
    Ok(match sum {
        Sum::Md5 => {
            let mut md5 = md5::Context::new();
            each(&mut |b| md5.consume(b))?;
            hex(&md5.finalize().0)
        }
        Sum::Sha1 => {
            let mut sha = sha1::Sha1::new();
            each(&mut |b| sha.update(b))?;
            hex(&sha.finalize())
        }
        Sum::Sha256 => {
            let mut sha = sha2::Sha256::new();
            each(&mut |b| sha.update(b))?;
            hex(&sha.finalize())
        }
        Sum::Sha512 => {
            let mut sha = sha2::Sha512::new();
            each(&mut |b| sha.update(b))?;
            hex(&sha.finalize())
        }
    })
}

/// What people note about a file: the attributes Dolphin reads and writes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Notes {
    pub tags: Vec<String>,
    /// In half stars, 0 to 10.
    pub rating: u8,
    pub comment: String,
}

const TAGS: &str = "user.xdg.tags";
const RATING: &str = "user.baloo.rating";
const COMMENT: &str = "user.xdg.comment";

/// The notes on `path`. None where there can be none: a filesystem without
/// extended attributes, or something that is no file or folder.
pub fn notes(path: &Path) -> Option<Notes> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() && !meta.is_dir() {
        return None;
    }
    let text = |name: &str| -> Result<String, Errno> {
        let mut value = Vec::with_capacity(rustix::fs::getxattr_query(path, name)?);
        rustix::fs::getxattr(path, name, rustix::buffer::spare_capacity(&mut value))?;
        Ok(String::from_utf8_lossy(&value).into_owned())
    };
    let tags = match text(TAGS) {
        Err(Errno::NOTSUP) => return None,
        tags => split_tags(&tags.unwrap_or_default()),
    };
    Some(Notes {
        tags,
        rating: text(RATING)
            .ok()
            .and_then(|r| r.trim().parse().ok())
            .map_or(0, |r: u8| r.min(10)),
        comment: text(COMMENT).unwrap_or_default(),
    })
}

/// The tags in `text`, separated by commas; each once.
pub fn split_tags(text: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for tag in text.split(',').map(str::trim) {
        if !tag.is_empty() && !tags.iter().any(|t| t == tag) {
            tags.push(tag.to_owned());
        }
    }
    tags
}

/// Writes what differs between `old` and `new` on `path`.
pub fn set_notes(path: &Path, old: &Notes, new: &Notes) -> io::Result<()> {
    let put = |name: &str, value: String| -> io::Result<()> {
        if value.is_empty() {
            return match rustix::fs::removexattr(path, name) {
                Err(Errno::NODATA) => Ok(()),
                done => Ok(done?),
            };
        }
        rustix::fs::setxattr(path, name, value.as_bytes(), XattrFlags::empty())?;
        Ok(())
    };
    if old.tags != new.tags {
        put(TAGS, new.tags.join(","))?;
    }
    if old.rating != new.rating {
        let stars = if new.rating == 0 {
            String::new()
        } else {
            new.rating.to_string()
        };
        put(RATING, stars)?;
    }
    if old.comment != new.comment {
        put(COMMENT, new.comment.clone())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn set(path: &Path, mode: u32) {
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn accounts_are_read_from_their_lines() {
        let text = "root:x:0:0:root:/root:/bin/bash\nbad\nme:x:1000:1000::/home/me:/bin/zsh\n";
        let all: Vec<_> = accounts(text).map(|a| (a.id, a.name)).collect();
        assert_eq!(all, [(0, "root".to_owned()), (1000, "me".to_owned())]);
        assert_eq!(user_name(0), "root");
        assert_eq!(user_name(4_000_000_001), "4000000001");
    }

    #[test]
    fn a_change_reaches_what_it_should() {
        let view = AccessChange {
            touch: 0o777,
            bits: 0o755,
            inside: true,
            ..Default::default()
        };
        assert_eq!(view.mode(0o700, true, false), 0o755);
        // In the folder: scripts stay scripts, texts stay texts.
        assert_eq!(view.mode(0o600, false, true), 0o644);
        assert_eq!(view.mode(0o700, false, true), 0o744);
        assert_eq!(view.mode(0o2700, true, true), 0o2755);
        // Files and folders together: folders open for those who may read.
        let both = AccessChange {
            touch: 0o066,
            bits: 0o040,
            open_folders: true,
            ..Default::default()
        };
        assert_eq!(both.mode(0o777, true, false), 0o750);
        assert_eq!(both.mode(0o666, false, false), 0o640);
    }

    #[test]
    fn a_folder_is_changed_with_what_is_in_it() {
        let dir = folder("access");
        let (sub, file, outside) = (dir.join("top/sub"), dir.join("top/sub/a"), dir.join("out"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(&file, "x").unwrap();
        std::fs::write(&outside, "x").unwrap();
        std::os::unix::fs::symlink(&outside, sub.join("link")).unwrap();
        for (path, m) in [(&sub, 0o755), (&file, 0o644), (&outside, 0o644)] {
            set(path, m);
        }
        let top = dir.join("top");
        set(&top, 0o755);
        let stop = AtomicBool::new(false);
        let private = AccessChange {
            touch: 0o777,
            bits: 0o700,
            inside: true,
            ..Default::default()
        };
        assert!(change_access(std::slice::from_ref(&top), &private, &stop).is_empty());
        assert_eq!((mode(&top), mode(&sub), mode(&file)), (0o700, 0o700, 0o600));
        assert_eq!(mode(&outside), 0o644, "links are not followed");
        // Closing a folder still reaches what is in it.
        let closed = AccessChange {
            bits: 0,
            ..private.clone()
        };
        assert!(change_access(std::slice::from_ref(&top), &closed, &stop).is_empty());
        assert_eq!(mode(&top), 0);
        assert!(change_access(std::slice::from_ref(&top), &private, &stop).is_empty());
        assert_eq!((mode(&sub), mode(&file)), (0o700, 0o600));
        let gone = [dir.join("gone")];
        assert_eq!(change_access(&gone, &private, &stop).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checksums_are_the_known_ones() {
        let dir = folder("sums");
        let file = dir.join("abc");
        std::fs::write(&file, "abc").unwrap();
        let (stop, read) = (AtomicBool::new(false), AtomicU64::new(0));
        for (sum, start) in Sum::ALL.into_iter().zip([
            "900150983cd24fb0d6963f7d28e17f72",
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a",
        ]) {
            let made = checksum(&file, sum, &stop, &read).unwrap();
            assert!(made.starts_with(start), "{sum:?}: {made}");
            assert_eq!(Sum::of(&made), Some(sum));
        }
        assert_eq!(read.load(Ordering::Relaxed), 12);
        assert_eq!(Sum::of("abc"), None);
        assert_eq!(Sum::of(&"g".repeat(32)), None);
        assert!(checksum(&dir, Sum::Md5, &stop, &read).is_err());
        stop.store(true, Ordering::Relaxed);
        let stopped = checksum(&file, Sum::Md5, &stop, &read).unwrap_err();
        assert_eq!(stopped.kind(), io::ErrorKind::Interrupted);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn notes_are_kept_on_the_file() {
        let dir = folder("notes");
        let file = dir.join("a");
        std::fs::write(&file, "x").unwrap();
        // A temporary folder on a filesystem without attributes has none.
        if let Some(none) = notes(&file) {
            assert_eq!(none, Notes::default());
            let new = Notes {
                tags: split_tags("work, holiday,,work"),
                rating: 7,
                comment: "två rader\nhär".into(),
            };
            assert_eq!(new.tags, ["work", "holiday"]);
            set_notes(&file, &none, &new).unwrap();
            assert_eq!(notes(&file), Some(new.clone()));
            set_notes(&file, &new, &none).unwrap();
            assert_eq!(notes(&file), Some(none));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
