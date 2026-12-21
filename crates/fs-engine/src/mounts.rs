//! Which mounted filesystems are disks of this computer (Linux): folder
//! sizes stay on those. Network shares and FUSE mounts can hang or be slow,
//! automount points would be mounted by looking, and `/proc` and the like
//! hold no real files. Also which of them are drives to show a user
//! ([`disks`]).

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
        for (_, at, kind) in lines(text) {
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
            .filter(|(_, local)| *local)
            .map(|(at, _)| at.as_path())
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
    const NETWORK: &[&[u8]] = &[
        b"nfs",
        b"nfs4",
        b"cifs",
        b"smb3",
        b"fuse.sshfs",
        b"fuse.rclone",
        b"fuse.davfs",
        b"davfs",
        b"9p",
        b"ceph",
    ];
    lines(text)
        .filter(|(_, at, kind)| NETWORK.contains(kind) && !is_system(at))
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
        let point = |p: &str| m.point_of(Path::new(p)).map(Path::to_path_buf);
        assert_eq!(point("/home/me/a"), Some(PathBuf::from("/home")));
        assert_eq!(point("/homes/a"), Some(PathBuf::from("/")));
    }
}
