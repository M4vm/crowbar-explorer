//! Which mounted filesystems are disks of this computer (Linux): folder
//! sizes stay on those. Network shares and FUSE mounts can hang or be slow,
//! automount points would be mounted by looking, and `/proc` and the like
//! hold no real files. Also which paths are on a network share
//! ([`network_share`]), and which mounts are drives to show a user
//! ([`disks`]).

use crate::index_mounts::{parse_lines, Line};
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard};

/// Filesystems whose files are on a local disk (or in memory).
const LOCAL: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "bcachefs", "zfs", "jfs", "reiserfs", "nilfs2",
    "vfat", "msdos", "exfat", "ntfs", "ntfs3", "fuseblk", "hfs", "hfsplus", "udf", "iso9660",
    "tmpfs", "ramfs",
];

/// Network filesystems whose mounts are listed as network folders.
const SHARES: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "fuse.sshfs",
    "fuse.rclone",
    "fuse.davfs",
    "davfs",
    "9p",
    "ceph",
];

/// More whose files are on another computer. What an `autofs` place holds
/// is mounted when somebody looks: a share, more often than not.
const REMOTE: &[&str] = &[
    "smbfs",
    "ncpfs",
    "afs",
    "coda",
    "glusterfs",
    "lustre",
    "beegfs",
    "gpfs",
    "orangefs",
    "autofs",
];

/// FUSE programs that show files of this computer in another way. Any other
/// may ask a server, or a phone, that does not answer.
const LOCAL_FUSE: &[&str] = &[
    "fuse.apfs",
    "fuse.archivemount",
    "fuse.bindfs",
    "fuse.cryfs",
    "fuse.dislocker",
    "fuse.encfs",
    "fuse.exfat",
    "fuse.fuse-overlayfs",
    "fuse.gocryptfs",
    "fuse.mergerfs",
    "fuse.ntfs",
    "fuse.ntfs-3g",
    "fuse.snapfuse",
    "fuse.squashfuse",
    "fuse.squashfuse_ll",
    "fuse.unionfs",
];

/// Filesystems the kernel makes up: they hold no files that take up space
/// (`/proc/kcore` says it is 128 TB).
const SYSTEM: &[&str] = &[
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nfsd",
    "nsfs",
    "proc",
    "pstore",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "sysfs",
    "tracefs",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// [`LOCAL`].
    Disk,
    /// On another computer, or a program that may ask one.
    Share,
    /// [`SYSTEM`].
    System,
    /// Files of this computer shown another way (overlays, disc images).
    Other,
}

impl Kind {
    fn of(name: &[u8]) -> Kind {
        let is = |names: &[&str]| names.iter().any(|n| n.as_bytes() == name);
        let fuse = name == b"fuse" || name.starts_with(b"fuse.");
        if is(LOCAL) {
            Kind::Disk
        } else if is(SHARES) || is(REMOTE) || (fuse && !is(LOCAL_FUSE)) {
            Kind::Share
        } else if is(SYSTEM) {
            Kind::System
        } else {
            Kind::Other
        }
    }
}

/// The mounted filesystems.
pub struct Mounts(Vec<(PathBuf, Kind)>);

impl Mounts {
    /// Reads `/proc/self/mounts`. It asks no filesystem anything.
    pub fn read() -> Mounts {
        Mounts::parse(&std::fs::read("/proc/self/mounts").unwrap_or_default())
    }

    /// `device mountpoint type options 0 0` a line.
    pub(crate) fn parse(text: &[u8]) -> Mounts {
        let mut all: Vec<(PathBuf, Kind)> = Vec::new();
        for (_, at, kind) in lines(text) {
            // A later mount hides an earlier one at the same place.
            all.retain(|(p, _)| *p != at);
            all.push((at, Kind::of(kind)));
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
            .is_none_or(|&(_, kind)| kind == Kind::Disk)
    }

    /// Whether something that is not a local filesystem is mounted at `path`.
    pub fn is_foreign_mount(&self, path: &Path) -> bool {
        self.0
            .iter()
            .any(|(at, kind)| *kind != Kind::Disk && at == path)
    }

    /// The mount point of the network share `path` is on, by its name alone.
    /// None when all of this computer is on one (`/` is a share): then there
    /// is nothing to tell apart.
    pub fn share_of(&self, path: &Path) -> Option<&Path> {
        // Looked for first: most computers have none, or one or two.
        let on_share = |(at, kind): &(PathBuf, Kind)| *kind == Kind::Share && path.starts_with(at);
        self.0.iter().find(|m| on_share(m))?;
        // The innermost mount counts: a disk may be mounted in a share.
        let inner = self.point_of(path)?;
        let share = self.0.iter().any(|m| m.0 == inner && on_share(m));
        (share && inner != Path::new("/")).then_some(inner)
    }

    /// The names in `dir` that network shares are mounted at.
    fn shares_in(&self, dir: &Path) -> Vec<OsString> {
        self.0
            .iter()
            .filter(|(at, kind)| *kind == Kind::Share && at.parent() == Some(dir))
            .filter_map(|(at, _)| Some(at.file_name()?.to_owned()))
            .collect()
    }

    /// The mount points below `root` that a walk of it does not enter:
    /// `/proc` and the like, and network shares unless `root` is on one.
    pub fn outside(&self, root: &Path) -> Vec<&Path> {
        let on_share = self.share_of(root).is_some();
        self.0
            .iter()
            .filter(|(at, kind)| match kind {
                Kind::System => at.starts_with(root) && at != root,
                Kind::Share => !on_share && at.starts_with(root) && at != root,
                Kind::Disk | Kind::Other => false,
            })
            .map(|(at, _)| at.as_path())
            .collect()
    }

    /// The mount point `path` is under, by its name alone.
    pub fn point_of(&self, path: &Path) -> Option<&Path> {
        self.0
            .iter()
            .map(|(at, _)| at.as_path())
            .filter(|at| path.starts_with(at))
            .max_by_key(|at| at.components().count())
    }

    /// Where the local filesystems are mounted.
    pub fn local(&self) -> impl Iterator<Item = &Path> {
        self.0
            .iter()
            .filter(|(_, kind)| *kind == Kind::Disk)
            .map(|(at, _)| at.as_path())
    }
}

/// The mount point of the network share `path` is on, if it is on one. By
/// the path's name alone: a share that hangs is never asked, and a link
/// that leads to one is not known for it.
///
/// For the UI thread, and as often as wanted (see [`now`]).
pub fn network_share(path: &Path) -> Option<PathBuf> {
    now().share_of(path).map(Path::to_path_buf)
}

/// The places below `root` (its links resolved) where something else than the
/// disk `root` is on is mounted, or a part of that disk that is there
/// already: for what takes room on that disk. Its btrfs subvolumes and ZFS
/// datasets belong to it. Reads `/proc`, and asks no filesystem anything.
pub fn other_disks(root: &Path) -> HashSet<PathBuf> {
    let text = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    other_disks_in(&text, root)
}

fn other_disks_in(text: &[u8], root: &Path) -> HashSet<PathBuf> {
    let lines = parse_lines(text);
    let own = lines.iter().filter(|l| root.starts_with(&l.at));
    let Some(own) = own.max_by_key(|l| l.at.components().count()) else {
        return HashSet::new();
    };
    // ZFS has no filesystem for all of a disk, only a pool ("tank/home").
    let pool = |l: &Line| {
        let source = l.source.components().next();
        (l.kind == b"zfs").then(|| source.map(|c| c.as_os_str().to_owned()))
    };
    let same = |l: &Line| l.device == own.device || (pool(l).is_some() && pool(l) == pool(own));
    // The system of an image-based one shows files that are kept elsewhere:
    // there is no one disk to stay on, and every local one counts.
    let no_disk = Kind::of(&own.kind) == Kind::Other;
    // The folders of the disk that are in the walk, each by its filesystem.
    let below = root.strip_prefix(&own.at).unwrap_or(Path::new(""));
    let mut taken = vec![(&own.device, own.root.join(below))];
    let mut out = HashSet::new();
    for l in &lines {
        if l.at == root || !l.at.starts_with(root) {
            continue;
        }
        let twice = taken
            .iter()
            .any(|(d, r)| **d == l.device && (l.root.starts_with(r) || r.starts_with(&l.root)));
        let counts = if no_disk {
            Kind::of(&l.kind) == Kind::Disk
        } else {
            same(l) && !twice
        };
        if counts {
            taken.push((&l.device, l.root.clone()));
        } else {
            out.insert(l.at.clone());
        }
    }
    out
}

/// Where network shares are mounted (not `/`, as for [`Mounts::share_of`]).
pub(crate) fn share_points() -> Vec<PathBuf> {
    let now = now();
    let shares = now.0.iter().filter(|(_, kind)| *kind == Kind::Share);
    shares
        .map(|(at, _)| at.clone())
        .filter(|at| at != Path::new("/"))
        .collect()
}

/// The names in the folder `dir` that network shares are mounted at.
/// Looking at one asks its server, which may not answer.
pub(crate) fn shares_in(dir: &Path) -> Vec<OsString> {
    now().shares_in(dir)
}

/// [`Mounts::is_local`], of the mounts now.
pub(crate) fn is_local(path: &Path) -> bool {
    now().is_local(path)
}

/// The mounts now: read once, and again by a thread of its own whenever
/// they change.
fn now() -> RwLockReadGuard<'static, Mounts> {
    static MOUNTED: OnceLock<Arc<RwLock<Mounts>>> = OnceLock::new();
    let mounted = MOUNTED.get_or_init(|| {
        // Opened before the first read: it tells of every change from here on.
        let table = std::fs::File::open("/proc/self/mounts");
        let mounted = Arc::new(RwLock::new(Mounts::read()));
        if let Ok(table) = table {
            let kept = Arc::clone(&mounted);
            // Without the thread, later mounts count as local disks.
            let _ = std::thread::Builder::new()
                .name("crowbar-mounts".into())
                .spawn(move || follow(&table, &kept));
        }
        mounted
    });
    mounted.read().unwrap_or_else(PoisonError::into_inner)
}

/// Reads the mounts again each time `table` says that they changed.
fn follow(table: &std::fs::File, mounted: &RwLock<Mounts>) {
    use rustix::event::{poll, PollFd, PollFlags};
    loop {
        match poll(&mut [PollFd::new(table, PollFlags::PRI)], None) {
            Ok(_) => {
                let now = Mounts::read();
                *mounted.write().unwrap_or_else(PoisonError::into_inner) = now;
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(_) => return,
        }
    }
}

/// Each line's device, mount point and filesystem.
fn lines(text: &[u8]) -> impl Iterator<Item = (PathBuf, PathBuf, &[u8])> {
    let path = |field: &[u8]| PathBuf::from(OsString::from_vec(unescape(field)));
    text.split(|&b| b == b'\n').filter_map(move |line| {
        let mut fields = line.split(|&b| b == b' ');
        let (source, at, kind) = (fields.next()?, fields.next()?, fields.next()?);
        Some((path(source), path(at), kind))
    })
}

/// A mounted drive, for a list of drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    /// Where it is mounted.
    pub mount: PathBuf,
    /// The filesystem's label, or empty.
    pub label: String,
    /// On USB, or a medium that can be taken out.
    pub removable: bool,
    /// A CD, DVD or disc image.
    pub optical: bool,
}

/// The mounted drives a user knows of: `/` first, then the others by mount
/// point. Asks no filesystem anything; reads `/proc`, `/sys` and `/dev`.
pub fn disks() -> Vec<Disk> {
    let text = std::fs::read("/proc/self/mounts").unwrap_or_default();
    let labels = labels();
    shown(&text)
        .into_iter()
        .map(|(source, mount, optical)| {
            // `/dev/mapper/name` is a link to `/dev/dm-0`.
            let device = std::fs::canonicalize(&source).unwrap_or(source);
            let label = labels.iter().find(|(d, _)| *d == device);
            Disk {
                mount,
                label: label.map(|(_, l)| l.clone()).unwrap_or_default(),
                removable: device.file_name().is_some_and(|n| is_removable(n, 0)),
                optical,
            }
        })
        .collect()
}

/// A network folder mounted here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    pub mount: PathBuf,
    /// "media on nas".
    pub name: String,
}

/// The mounted network folders: those in the mount table, then the ones
/// GNOME's programs opened. Reading the second kind asks a FUSE filesystem,
/// which can hang: call it where that does no harm.
pub fn shares() -> Vec<Share> {
    let text = std::fs::read("/proc/self/mounts").unwrap_or_default();
    let mut out = mounted_shares(&text);
    let gvfs = lines(&text).find(|(_, _, kind)| *kind == b"fuse.gvfsd-fuse");
    if let Some((_, at, _)) = gvfs {
        let found = std::fs::read_dir(at).into_iter().flatten().flatten();
        out.extend(found.map(|entry| Share {
            name: gvfs_name(&entry.file_name().to_string_lossy()),
            mount: entry.path(),
        }));
    }
    out
}

fn mounted_shares(text: &[u8]) -> Vec<Share> {
    let is_share = |kind: &[u8]| SHARES.iter().any(|s| s.as_bytes() == kind);
    lines(text)
        .filter(|(_, at, kind)| is_share(kind) && !is_system(at))
        .map(|(source, mount, _)| Share {
            name: share_name(&source.to_string_lossy(), &mount),
            mount,
        })
        .collect()
}

/// `//nas/media` and `me@nas:/srv/media` as "media on nas"; else the
/// folder's name.
fn share_name(source: &str, mount: &Path) -> String {
    let (host, path) = match source.strip_prefix("//") {
        Some(rest) => rest.split_once('/').unwrap_or((rest, "")),
        None => source.split_once(':').unwrap_or(("", "")),
    };
    let host = host.rsplit('@').next().unwrap_or(host);
    let folder = path.trim_end_matches('/').rsplit('/').next();
    match folder.filter(|f| !f.is_empty()) {
        Some(folder) if !host.is_empty() => format!("{folder} on {host}"),
        _ if !host.is_empty() => host.to_owned(),
        _ => mount
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| source.to_owned()),
    }
}

/// `smb-share:server=nas,share=media` as "media on nas".
fn gvfs_name(name: &str) -> String {
    let value = |key: &str| {
        let list = name.split_once(':').map_or("", |(_, list)| list);
        list.split(',')
            .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
    };
    match (value("server").or_else(|| value("host")), value("share")) {
        (Some(host), Some(share)) => format!("{share} on {host}"),
        (Some(host), None) => host.to_owned(),
        _ => name.to_owned(),
    }
}

/// A disk that is there but not mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unmounted {
    pub device: PathBuf,
    /// The filesystem's label, or empty.
    pub label: String,
    pub size: u64,
    pub removable: bool,
}

/// The disks that could be mounted, as `lsblk` lists them. Starts a
/// program: call it from a background thread, and not as root.
pub fn unmounted() -> Vec<Unmounted> {
    use std::process::{Command, Stdio};
    let out = Command::new("lsblk")
        .args([
            "-Pbno",
            "PATH,FSTYPE,LABEL,SIZE,HOTPLUG,MOUNTPOINTS,PARTTYPENAME",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let text = out.map(|o| o.stdout).unwrap_or_default();
    mountable(&String::from_utf8_lossy(&text))
}

/// The lines (`PATH="/dev/sda1" FSTYPE="exfat" ...`) of disks with files of
/// the user's: not swap, encrypted or RAID parts, nor boot partitions.
fn mountable(text: &str) -> Vec<Unmounted> {
    let of = |line: &str| {
        let fields: Vec<(&str, String)> = line
            .split_inclusive("\" ")
            .filter_map(|f| f.trim_end().split_once('='))
            .map(|(key, value)| {
                let value = value.trim_matches('"').as_bytes().to_vec();
                (key, String::from_utf8_lossy(&unhex(value)).into_owned())
            })
            .collect();
        let get = |key: &str| {
            let found = fields.iter().find(|(k, _)| *k == key);
            found.map(|(_, v)| v.as_str()).unwrap_or_default()
        };
        let part = get("PARTTYPENAME").to_lowercase();
        let system = ["efi", "boot", "recovery", "reserved"]
            .iter()
            .any(|word| part.contains(word));
        let free = get("MOUNTPOINTS").trim().is_empty() && LOCAL.contains(&get("FSTYPE"));
        (free && !system && get("PATH").starts_with("/dev/")).then(|| Unmounted {
            device: PathBuf::from(get("PATH")),
            label: get("LABEL").to_owned(),
            size: get("SIZE").parse().unwrap_or(0),
            removable: get("HOTPLUG") == "1",
        })
    };
    text.lines().filter_map(of).collect()
}

/// Mounts `device` through udisks, as the desktop's file managers do, and
/// says where. The desktop may ask for a password first, so this can take
/// as long as the user does.
pub fn mount(device: &Path) -> std::io::Result<PathBuf> {
    use std::process::{Command, Stdio};
    let out = Command::new("udisksctl")
        .args(["mount", "-b"])
        .arg(device)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                std::io::Error::new(e.kind(), "udisks (udisksctl) is not installed")
            }
            _ => e,
        })?;
    let device = std::fs::canonicalize(device)?;
    let text = std::fs::read("/proc/self/mounts")?;
    // Mounted by someone else meanwhile is as good.
    let found = lines(&text)
        .find(|(source, ..)| std::fs::canonicalize(source).is_ok_and(|s| s == device))
        .map(|(_, at, _)| at);
    found.ok_or_else(|| {
        // "Error mounting /dev/x: GDBus.Error:org...: what went wrong".
        let said = String::from_utf8_lossy(&out.stderr);
        let why = said.trim().rsplit(": ").next().unwrap_or_default();
        std::io::Error::other(
            if why.is_empty() {
                "udisks did not mount it"
            } else {
                why
            }
            .to_owned(),
        )
    })
}

/// A number that changes when something is mounted or unmounted, or a disk
/// is plugged in or taken out.
pub fn mounts_stamp() -> u32 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    for file in ["/proc/self/mounts", "/proc/partitions"] {
        std::fs::read(file).unwrap_or_default().hash(&mut hasher);
    }
    hasher.finish() as u32
}

/// The device, mount point and whether it is a disc, of the drives to show:
/// `/`, then disks mounted outside the system's own folders. A disk mounted
/// twice (btrfs subvolumes, bind mounts) is one drive.
fn shown(text: &[u8]) -> Vec<(PathBuf, PathBuf, bool)> {
    let mut root = (PathBuf::new(), PathBuf::from("/"), false);
    let mut others: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for (source, at, kind) in lines(text) {
        if at == Path::new("/") {
            root.0 = source;
        } else if source.starts_with("/dev") && !is_system(&at) {
            // A later mount hides an earlier one at the same place.
            others.retain(|(_, p, _)| *p != at);
            others.push((source, at, matches!(kind, b"iso9660" | b"udf")));
        }
    }
    others.sort_by(|a, b| a.1.cmp(&b.1));
    let mut out = vec![root];
    for disk in others {
        if !out.iter().any(|(source, ..)| *source == disk.0) {
            out.push(disk);
        }
    }
    out
}

/// Whether what is mounted at `at` is part of the system, not a drive.
fn is_system(at: &Path) -> bool {
    const SYSTEM: &[&str] = &[
        "/boot", "/dev", "/efi", "/etc", "/nix", "/opt", "/ostree", "/proc", "/root", "/run",
        "/snap", "/sys", "/sysroot", "/tmp", "/usr", "/var",
    ];
    !at.starts_with("/run/media") && SYSTEM.iter().any(|dir| at.starts_with(dir))
}

/// Every labelled filesystem's device and label.
fn labels() -> Vec<(PathBuf, String)> {
    let Ok(links) = std::fs::read_dir("/dev/disk/by-label") else {
        return Vec::new();
    };
    links
        .flatten()
        .filter_map(|link| {
            let device = std::fs::canonicalize(link.path()).ok()?;
            let label = unhex(link.file_name().into_vec());
            // Display only.
            Some((device, String::from_utf8_lossy(&label).into_owned()))
        })
        .collect()
}

/// Undoes udev's `\x20` escapes.
fn unhex(name: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    let mut rest = name.as_slice();
    while let Some((&b, tail)) = rest.split_first() {
        let code = tail
            .strip_prefix(b"x")
            .filter(|_| b == b'\\')
            .and_then(|t| std::str::from_utf8(t.get(..2)?).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(code.unwrap_or(b));
        rest = if code.is_some() { &tail[3..] } else { tail };
    }
    out
}

/// Whether the block device `name` ("sda1", "dm-0") is on USB or can be
/// taken out. An encrypted one is looked up by the disk under it.
pub(crate) fn is_removable(name: &std::ffi::OsStr, depth: u32) -> bool {
    let Ok(device) = std::fs::canonicalize(Path::new("/sys/class/block").join(name)) else {
        return false;
    };
    let on_usb = device
        .components()
        .any(|c| c.as_os_str().as_encoded_bytes().starts_with(b"usb"));
    // A partition's disk is the folder above it.
    let flagged = [Some(device.as_path()), device.parent()]
        .into_iter()
        .flatten()
        .any(|d| std::fs::read(d.join("removable")).is_ok_and(|t| t.starts_with(b"1")));
    on_usb
        || flagged
        || (depth < 4
            && std::fs::read_dir(device.join("slaves")).is_ok_and(|mut s| {
                s.any(|d| d.is_ok_and(|d| is_removable(&d.file_name(), depth + 1)))
            }))
}

/// Undoes the `\040` escapes (space, tab, newline, backslash).
pub(crate) fn unescape(field: &[u8]) -> Vec<u8> {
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
    fn the_drives_shown_are_the_users() {
        let got = shown(
            b"/dev/sda9 /mnt/old ext4 rw 0 0\n\
              /dev/dm-0 / btrfs rw,subvol=/root 0 0\n\
              /dev/dm-0 /home btrfs rw,subvol=/home 0 0\n\
              tmpfs /tmp tmpfs rw 0 0\n\
              /dev/sda1 /boot/efi vfat rw 0 0\n\
              /dev/loop3 /snap/core/1 squashfs ro 0 0\n\
              /dev/sdb1 /run/media/me/My\\040Stick exfat rw 0 0\n\
              /dev/sr0 /media/disc iso9660 ro 0 0\n\
              nas:/x /mnt/nas nfs4 rw 0 0\n",
        );
        let got: Vec<_> = got
            .iter()
            .map(|(_, at, disc)| (at.to_str().unwrap(), *disc))
            .collect();
        assert_eq!(
            got,
            [
                ("/", false),
                ("/media/disc", true),
                ("/mnt/old", false),
                ("/run/media/me/My Stick", false),
            ]
        );
        // The root is there even when the mounts cannot be read.
        assert_eq!(shown(b"").len(), 1);
    }

    #[test]
    fn shares_are_named_by_folder_and_computer() {
        let got = mounted_shares(
            b"//nas/media /mnt/m cifs rw 0 0\n\
              nas:/ /mnt/n nfs4 rw 0 0\n\
              me@box:/srv/films/ /home/me/f fuse.sshfs rw 0 0\n\
              /dev/sda1 /mnt/d ext4 rw 0 0\n",
        );
        let names: Vec<_> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["media on nas", "nas", "films on box"]);
        assert_eq!(
            gvfs_name("smb-share:server=nas,share=media"),
            "media on nas"
        );
        assert_eq!(gvfs_name("sftp:host=box,user=me"), "box");
        assert_eq!(gvfs_name("odd"), "odd");
    }

    #[test]
    fn only_disks_with_the_users_files_can_be_mounted() {
        let line = |path: &str, kind: &str, label: &str, at: &str, part: &str| {
            format!(
                "PATH=\"{path}\" FSTYPE=\"{kind}\" LABEL=\"{label}\" SIZE=\"1000\" \
                 HOTPLUG=\"1\" MOUNTPOINTS=\"{at}\" PARTTYPENAME=\"{part}\"\n"
            )
        };
        let text = [
            line("/dev/sda1", "exfat", r"My\x20Stick", "", "HPFS/NTFS/exFAT"),
            line("/dev/sda2", "vfat", "VTOYEFI", "", "EFI (FAT-12/16/32)"),
            line("/dev/sdb1", "ext4", "", "/", "Linux filesystem"),
            line("/dev/sdb2", "crypto_LUKS", "", "", "Linux filesystem"),
            line("/dev/sdb3", "ntfs", "", "", "Windows recovery environment"),
            line("/dev/zram0", "swap", "", "[SWAP]", ""),
            line("/dev/sdc", "", "", "", ""),
        ]
        .concat();
        let got = mountable(&text);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].label, "My Stick");
        assert_eq!((got[0].size, got[0].removable), (1000, true));
    }

    fn others(text: &str, root: &str) -> Vec<String> {
        let found = other_disks_in(text.as_bytes(), Path::new(root));
        let mut found: Vec<_> = found.iter().map(|p| p.display().to_string()).collect();
        found.sort();
        found
    }

    #[test]
    fn a_disk_ends_where_another_is_mounted() {
        let text = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
                    2 1 8:2 / /boot rw - ext4 /dev/sda2 rw\n\
                    3 1 8:17 / /data/films rw - xfs /dev/sdb1 rw\n\
                    4 1 0:27 / /proc rw - proc proc rw\n\
                    5 1 0:30 / /tmp rw - tmpfs tmpfs rw\n\
                    6 1 0:52 / /home/me/nas rw - nfs4 nas:/x rw\n\
                    7 1 8:1 /home/me/www /srv/www rw - ext4 /dev/sda1 rw\n";
        let all = [
            "/boot",
            "/data/films",
            "/home/me/nas",
            "/proc",
            "/srv/www",
            "/tmp",
        ];
        assert_eq!(others(text, "/"), all);
        assert_eq!(others(text, "/data"), ["/data/films"]);
        assert_eq!(others(text, "/data/films/old"), [""; 0]);
        // Of the disk, and nowhere else in what is walked.
        assert_eq!(others(text, "/srv"), [""; 0]);
    }

    #[test]
    fn subvolumes_and_datasets_are_of_the_same_disk() {
        let btrfs = "1 0 0:35 /root / rw - btrfs /dev/sda3 rw,subvol=/root\n\
                     2 1 0:35 / /top rw - btrfs /dev/sda3 rw,subvol=/\n\
                     3 1 0:35 /home /home rw - btrfs /dev/sda3 rw,subvol=/home\n\
                     4 1 0:36 /home /old rw - btrfs /dev/sdb1 rw,subvol=/home\n";
        assert_eq!(others(btrfs, "/"), ["/old", "/top"]);
        let zfs = "1 0 0:35 / / rw - zfs rpool/ROOT/ubuntu rw\n\
                   2 1 0:36 / /boot rw - zfs bpool/BOOT/ubuntu rw\n\
                   3 1 0:37 / /home rw - zfs rpool/USERDATA/home rw\n";
        assert_eq!(others(zfs, "/"), ["/boot"]);
    }

    #[test]
    fn an_image_based_system_counts_its_local_disks() {
        let text = "1 0 0:35 / / ro - overlay composefs ro\n\
                    2 1 8:3 /ostree/deploy/x/var /var rw - xfs /dev/sda3 rw\n\
                    3 1 0:27 / /proc rw - proc proc rw\n";
        assert_eq!(others(text, "/"), ["/proc"]);
    }

    #[test]
    fn labels_lose_their_escapes() {
        assert_eq!(unhex(br"My\x20Stick".to_vec()), b"My Stick");
        assert_eq!(unhex(br"a\x2fb\xzz\x2".to_vec()), br"a/b\xzz\x2");
    }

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
        let share = |p: &str| m.share_of(Path::new(p)).map(Path::to_path_buf);
        assert_eq!(share("/home/me/My NAS/a/b"), Some("/home/me/My NAS".into()));
        assert_eq!(
            share("/run/user/1000/gvfs/x"),
            Some("/run/user/1000/gvfs".into())
        );
        for not in ["/", "/home/me", "/home/me/My NAS 2", "/proc/1", "/boot/efi"] {
            assert_eq!(share(not), None, "{not}");
        }
        let point = |p: &str| m.point_of(Path::new(p)).map(Path::to_path_buf);
        assert_eq!(point("/home/me/a"), Some(PathBuf::from("/home")));
        assert_eq!(point("/homes/a"), Some(PathBuf::from("/")));
    }

    #[test]
    fn what_may_hang_is_a_share_and_what_shows_local_files_is_not() {
        for share in [
            "nfs4",
            "cifs",
            "9p",
            "autofs",
            "fuse",
            "fuse.sshfs",
            "fuse.gvfsd-fuse",
            "fuse.s3fs",
        ] {
            assert_eq!(Kind::of(share.as_bytes()), Kind::Share, "{share}");
        }
        for (name, kind) in [
            ("fuseblk", Kind::Disk),
            ("tmpfs", Kind::Disk),
            ("fuse.mergerfs", Kind::Other),
            ("overlay", Kind::Other),
            ("squashfs", Kind::Other),
            ("proc", Kind::System),
        ] {
            assert_eq!(Kind::of(name.as_bytes()), kind, "{name}");
        }
    }

    #[test]
    fn a_disk_in_a_share_is_none_and_nor_is_everything() {
        let m = Mounts::parse(
            b"nas:/root / nfs4 rw 0 0\n\
              nas:/x /mnt/nas nfs4 rw 0 0\n\
              /dev/sdb1 /mnt/nas/stick ext4 rw 0 0\n",
        );
        let share = |p: &str| m.share_of(Path::new(p)).map(Path::to_path_buf);
        assert_eq!(share("/mnt/nas/a"), Some("/mnt/nas".into()));
        assert_eq!(share("/mnt/nas/stick/a"), None);
        assert_eq!(share("/etc"), None);
    }

    #[test]
    fn a_walk_stays_out_of_shares_and_made_up_files() {
        let m = Mounts::parse(
            b"/dev/sda1 / ext4 rw 0 0\n\
              proc /proc proc rw 0 0\n\
              /dev/sda2 /home btrfs rw 0 0\n\
              overlay /home/me/box overlay rw 0 0\n\
              nas:/x /home/me/nas nfs4 rw 0 0\n\
              nas:/x/films /home/me/nas/films nfs4 rw 0 0\n\
              me@box:/ /home/me/box2 fuse.sshfs rw 0 0\n",
        );
        let out = |root: &str| -> Vec<String> {
            let out = m.outside(Path::new(root));
            out.iter().map(|p| p.display().to_string()).collect()
        };
        let shares = ["/home/me/nas", "/home/me/nas/films", "/home/me/box2"];
        assert_eq!(out("/home/me"), shares);
        assert_eq!(out("/")[0], "/proc");
        assert_eq!(out("/")[1..], shares);
        // Asked for by name: all of it, with the server's other disks.
        assert!(out("/home/me/nas").is_empty());
        assert!(out("/proc").is_empty());
        assert_eq!(m.shares_in(Path::new("/home/me")), ["nas", "box2"]);
        assert!(m.shares_in(Path::new("/home")).is_empty());
    }

    /// Nothing here is mounted for it: the paths are only looked up.
    #[test]
    fn this_computers_shares_can_be_asked_for() {
        assert_eq!(network_share(Path::new("/")), None);
        assert_eq!(network_share(Path::new("/proc/self")), None);
        assert_eq!(network_share(Path::new("relative")), None);
    }
}
