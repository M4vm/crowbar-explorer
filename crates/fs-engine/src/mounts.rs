//! Which mounted filesystems are disks of this computer (Linux): folder
//! sizes stay on those. Network shares and FUSE mounts can hang or be slow,
//! automount points would be mounted by looking, and `/proc` and the like
//! hold no real files.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// Filesystems whose files are on a local disk (or in memory).
const LOCAL: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "bcachefs", "zfs", "jfs", "reiserfs", "nilfs2",
    "vfat", "msdos", "exfat", "ntfs", "ntfs3", "fuseblk", "hfs", "hfsplus", "udf", "iso9660",
    "tmpfs", "ramfs",
];

/// The mounted filesystems.
pub struct Mounts(Vec<(PathBuf, bool)>);

impl Mounts {
    /// Reads `/proc/self/mounts`. It asks no filesystem anything.
    pub fn read() -> Mounts {
        Mounts::parse(&std::fs::read("/proc/self/mounts").unwrap_or_default())
    }

    /// `device mountpoint type options 0 0` a line.
    fn parse(text: &[u8]) -> Mounts {
        let mut all: Vec<(PathBuf, bool)> = Vec::new();
        for line in text.split(|&b| b == b'\n') {
            let mut fields = line.split(|&b| b == b' ');
            let (Some(_), Some(at), Some(kind)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let at = PathBuf::from(OsString::from_vec(unescape(at)));
            let local = LOCAL.iter().any(|l| l.as_bytes() == kind);
            // A later mount hides an earlier one at the same place.
            all.retain(|(p, _)| *p != at);
            all.push((at, local));
        }
        Mounts(all)
    }

    /// Whether `path` (absolute, links resolved) is on a local filesystem.
    /// True when the mounts could not be read.
    pub fn is_local(&self, path: &Path) -> bool {
        self.0
            .iter()
            .filter(|(at, _)| path.starts_with(at))
            .max_by_key(|(at, _)| at.components().count())
            .is_none_or(|&(_, local)| local)
    }

    /// Whether something that is not a local filesystem is mounted at `path`.
    pub fn is_foreign_mount(&self, path: &Path) -> bool {
        self.0.iter().any(|(at, local)| !local && at == path)
    }

    /// Where the local filesystems are mounted.
    pub fn local(&self) -> impl Iterator<Item = &Path> {
        self.0
            .iter()
            .filter(|(_, local)| *local)
            .map(|(at, _)| at.as_path())
    }
}

/// Undoes the `\040` escapes (space, tab, newline, backslash).
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&b, tail)) = rest.split_first() {
        let code = tail
            .get(..3)
            .filter(|d| b == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)))
            .map(|d| d.iter().fold(0u32, |n, c| n * 8 + u32::from(c - b'0')));
        match code.and_then(|c| u8::try_from(c).ok()) {
            Some(c) => {
                out.push(c);
                rest = &tail[3..];
            }
            None => {
                out.push(b);
                rest = tail;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disks_are_local_and_shares_are_not() {
        let m = Mounts::parse(
            b"/dev/sda1 / ext4 rw 0 0\n\
              proc /proc proc rw 0 0\n\
              /dev/sda2 /home btrfs rw 0 0\n\
              nas:/x /home/me/My\\040NAS nfs4 rw 0 0\n\
              gvfsd-fuse /run/user/1000/gvfs fuse.gvfsd-fuse rw 0 0\n\
              systemd-1 /boot/efi autofs rw 0 0\n\
              /dev/sda3 /boot/efi vfat rw 0 0\n",
        );
        for local in [
            "/",
            "/etc",
            "/home/me",
            "/home/me/My NAS 2",
            "/boot/efi/EFI",
        ] {
            assert!(m.is_local(Path::new(local)), "{local}");
        }
        for not in [
            "/proc/1",
            "/home/me/My NAS",
            "/home/me/My NAS/a",
            "/run/user/1000/gvfs",
        ] {
            assert!(!m.is_local(Path::new(not)), "{not}");
        }
        assert!(m.is_foreign_mount(Path::new("/home/me/My NAS")));
        assert!(!m.is_foreign_mount(Path::new("/home/me/My NAS/a")));
        assert!(!m.is_foreign_mount(Path::new("/home")));
        assert_eq!(m.local().count(), 3);
    }
}
