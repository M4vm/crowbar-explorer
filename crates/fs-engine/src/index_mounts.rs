//! Which mounted filesystems an index of file names reads (Linux): the disks
//! built into this computer, each once. Not read: network shares and FUSE
//! mounts, memory (`tmpfs`), `/proc` and the like, discs, disks on USB or
//! that can be taken out, and the second place a filesystem shows up at
//! (bind mounts, the top of a btrfs disk whose subvolumes are mounted).

use crate::mounts::{is_removable, unescape};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// Filesystems on a disk that are read.
const READ: &[&[u8]] = &[
    b"ext2",
    b"ext3",
    b"ext4",
    b"btrfs",
    b"xfs",
    b"f2fs",
    b"bcachefs",
    b"zfs",
    b"jfs",
    b"reiserfs",
    b"nilfs2",
    b"vfat",
    b"msdos",
    b"exfat",
    b"ntfs",
    b"ntfs3",
    b"hfs",
    b"hfsplus",
];
/// Of those, the ones whose folders' times do not tell of every change (the
/// other system that wrote to them did not keep the times).
const UNTIMED: &[&[u8]] = &[b"vfat", b"msdos", b"exfat", b"hfs", b"hfsplus"];
/// Never read, whatever is mounted there. `/sysroot` is the same disk again
/// on image-based systems.
const NEVER: &[&str] = &["/proc", "/sys", "/dev", "/sysroot"];
/// Folders full of old copies of the rest of the disk, wherever they are.
const SNAPSHOTS: &[&str] = &[".snapshots", "timeshift-btrfs", ".zfs"];
/// The same, but a common enough name: only at the top of a disk.
const TOP_SNAPSHOTS: &str = "timeshift";

/// The mounts to read, and those to leave alone.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IndexMounts {
    read: Vec<PathBuf>,
    skip: HashSet<PathBuf>,
    untimed: Vec<PathBuf>,
}

/// One line of `/proc/self/mountinfo`.
pub(crate) struct Line {
    /// The filesystem, the same wherever it is mounted.
    pub device: Vec<u8>,
    /// The folder of the filesystem that is mounted.
    pub root: PathBuf,
    pub at: PathBuf,
    pub kind: Vec<u8>,
    pub source: PathBuf,
}

/// The mounts in `text`, those that hold others of the same disk first.
pub(crate) fn parse_lines(text: &[u8]) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    for line in text.split(|&b| b == b'\n').filter_map(parse_line) {
        // A later mount hides an earlier one at the same place.
        lines.retain(|l| l.at != line.at);
        lines.push(line);
    }
    // The whole of a filesystem before its parts; but a btrfs disk's
    // subvolumes (`/@`, `/@home`) before its top, which holds them all
    // with every snapshot. `/` before anything.
    lines.sort_by_key(|l| {
        let top_last = l.kind == b"btrfs" && l.root == Path::new("/");
        (
            l.at != Path::new("/"),
            top_last,
            l.root.components().count(),
            l.at.components().count(),
        )
    });
    lines
}

impl IndexMounts {
    /// Reads `/proc/self/mountinfo` and `/sys`; asks no filesystem anything.
    pub fn read_now() -> IndexMounts {
        let text = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        IndexMounts::parse(&text, &|source| {
            std::fs::canonicalize(source)
                .ok()
                .and_then(|device| Some(is_removable(device.file_name()?, 0)))
                .unwrap_or(false)
        })
    }

    fn parse(text: &[u8], removable: &dyn Fn(&Path) -> bool) -> IndexMounts {
        let mut out = IndexMounts::default();
        let mut taken: Vec<(Vec<u8>, PathBuf)> = Vec::new();
        for l in parse_lines(text) {
            let main = l.at == Path::new("/");
            let twice = taken.iter().any(|(device, root)| {
                *device == l.device && (l.root.starts_with(root) || root.starts_with(&l.root))
            });
            // `/` is read whatever it is: an overlay in a container.
            let wanted = main
                || (READ.contains(&l.kind.as_slice())
                    && !NEVER.iter().any(|n| l.at.starts_with(n))
                    && !twice
                    && !removable(&l.source));
            if !wanted {
                out.skip.insert(l.at);
                continue;
            }
            if UNTIMED.contains(&l.kind.as_slice()) {
                out.untimed.push(l.at.clone());
            }
            taken.push((l.device, l.root));
            out.read.push(l.at);
        }
        out
    }

    /// Whether the folder `path` is left alone. Decided by its path alone, so
    /// a network share that hangs is never touched.
    pub fn skips(&self, path: &Path) -> bool {
        self.skip.contains(path)
            || path.file_name().is_some_and(|n| {
                SNAPSHOTS.iter().any(|s| n == OsStr::new(s))
                    || (n == OsStr::new(TOP_SNAPSHOTS)
                        && path
                            .parent()
                            .is_some_and(|top| self.read.iter().any(|at| at == top)))
            })
    }

    /// The folders right inside `path` (a folder that is skipped) that lead
    /// to a disk that is read: `media` in `/run`, for `/run/media/me/Disk`.
    pub fn on_the_way(&self, path: &Path) -> Vec<OsString> {
        let mut names: Vec<OsString> = self
            .read
            .iter()
            .filter_map(|at| at.strip_prefix(path).ok()?.components().next())
            .map(|c| c.as_os_str().to_owned())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Whether a folder's own times tell when something in it changed.
    pub fn is_timed(&self, path: &Path) -> bool {
        !self.untimed.iter().any(|at| path.starts_with(at))
    }

    /// The places where `self` and `other` do not agree: something was
    /// mounted or unmounted there.
    pub fn changed_from(&self, other: &IndexMounts) -> Vec<PathBuf> {
        let of = |m: &IndexMounts| -> HashSet<(PathBuf, bool)> {
            let read = m.read.iter().map(|p| (p.clone(), true));
            read.chain(m.skip.iter().map(|p| (p.clone(), false)))
                .collect()
        };
        let mut places: Vec<PathBuf> = of(self)
            .symmetric_difference(&of(other))
            .map(|(p, _)| p.clone())
            .collect();
        places.sort();
        places.dedup();
        places
    }

    /// Mounts as a test wants them.
    #[doc(hidden)]
    pub fn for_test(skip: Vec<PathBuf>, read: Vec<PathBuf>) -> IndexMounts {
        IndexMounts {
            read,
            skip: skip.into_iter().collect(),
            untimed: Vec::new(),
        }
    }
}

/// `id parent major:minor root mountpoint options [optional]... - type source ...`
fn parse_line(line: &[u8]) -> Option<Line> {
    let path = |field: &[u8]| PathBuf::from(OsString::from_vec(unescape(field)));
    let mut fields = line.split(|&b| b == b' ');
    let device = fields.nth(2)?.to_vec();
    let (root, at) = (path(fields.next()?), path(fields.next()?));
    let mut rest = fields.skip_while(|f| *f != b"-").skip(1);
    Some(Line {
        device,
        root,
        at,
        kind: rest.next()?.to_vec(),
        source: path(rest.next()?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<String> {
        let removable = |source: &Path| source == Path::new("/dev/sdb1");
        let mounts = IndexMounts::parse(text.as_bytes(), &removable);
        let mut at: Vec<_> = mounts
            .read
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        at.sort();
        at
    }

    #[test]
    fn built_in_disks_are_read_once_and_nothing_else() {
        let got = read(
            "46 1 259:3 / / rw shared:1 - ext4 /dev/nvme0n1p3 rw\n\
             47 46 0:30 / /tmp rw - tmpfs tmpfs rw\n\
             48 46 259:2 / /boot rw shared:3 - ext4 /dev/nvme0n1p2 rw\n\
             49 46 259:3 /home/me/www /srv/www rw - ext4 /dev/nvme0n1p3 rw\n\
             50 46 8:1 / /mnt/big\\040disk rw - xfs /dev/sda1 rw\n\
             51 46 8:17 / /run/media/me/stick rw - vfat /dev/sdb1 rw\n\
             52 46 0:50 / /home/me/nas rw - nfs4 nas:/x rw\n\
             53 46 0:51 / /home/me/cloud rw - fuse.rclone r rw\n\
             54 46 0:27 / /proc rw - proc proc rw\n\
             55 46 0:27 / /sysroot/x rw - ext4 /dev/nvme0n1p9 rw\n",
        );
        assert_eq!(got, ["/", "/boot", "/mnt/big disk"]);
    }

    #[test]
    fn btrfs_subvolumes_are_read_and_the_top_that_holds_them_is_not() {
        let got = read(
            "1 0 0:35 /root / rw - btrfs /dev/sda3 rw,subvol=/root\n\
             2 1 0:35 / /top rw - btrfs /dev/sda3 rw,subvol=/\n\
             3 1 0:35 /home /home rw - btrfs /dev/sda3 rw,subvol=/home\n\
             4 1 0:35 /home/me/x /srv/x rw - btrfs /dev/sda3 rw,subvol=/home\n",
        );
        assert_eq!(got, ["/", "/home"]);
    }

    #[test]
    fn a_second_disk_is_read_whole_and_its_bind_mount_not_again() {
        let got = read(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
             2 1 8:2 /www /srv/www rw - ext4 /dev/sda2 rw\n\
             3 1 8:2 / /data rw - ext4 /dev/sda2 rw\n",
        );
        assert_eq!(got, ["/", "/data"]);
    }

    #[test]
    fn skipped_folders_still_lead_to_disks_below_them() {
        let mounts = IndexMounts::parse(
            b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
              2 1 0:9 / /run rw - tmpfs tmpfs rw\n\
              3 2 8:2 / /run/media/me/Data rw - exfat /dev/sda2 rw\n",
            &|_| false,
        );
        assert!(mounts.skips(Path::new("/run")));
        assert!(!mounts.skips(Path::new("/run/media/me/Data")));
        assert!(mounts.skips(Path::new("/home/.snapshots")));
        assert!(mounts.skips(Path::new("/timeshift")));
        assert!(!mounts.skips(Path::new("/home/me/src/timeshift")));
        assert_eq!(mounts.on_the_way(Path::new("/run")), ["media"]);
        assert_eq!(mounts.on_the_way(Path::new("/tmp")), [""; 0]);
        assert!(!mounts.is_timed(Path::new("/run/media/me/Data/x")));
        assert!(mounts.is_timed(Path::new("/home")));
        let without = IndexMounts::parse(b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n", &|_| false);
        assert_eq!(
            without.changed_from(&mounts),
            [Path::new("/run"), Path::new("/run/media/me/Data")]
        );
    }

    #[test]
    fn this_computers_mounts_are_read() {
        let mounts = IndexMounts::read_now();
        assert!(!mounts.skips(Path::new("/")));
        assert!(mounts.skips(Path::new("/proc")));
    }
}
