//! How the copy queue makes files, links and folders on Linux: with what
//! `cp --preserve` and `mv` between disks keep. That is the dates, the
//! permissions, the extended attributes (tags, access lists) and, for a
//! move, the owner; links are made again, never followed.
//!
//! What the destination cannot hold (a FAT stick has no permissions) is left
//! out without a word, as other file managers do: the contents count.

#![allow(clippy::disallowed_methods)] // The copy queue's own thread, never the UI's.

use std::fs::{DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{
    fchown, symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use rustix::fs::{AtFlags, Timespec, Timestamps, XattrFlags, CWD};
use rustix::io::Errno;

use super::{Job, Kind, Meta};

/// The most a list of attribute names, or one value, can take.
const XATTR_MAX: usize = 64 * 1024;

/// A link is only a link here, whatever it points to: it is made again.
pub fn metadata(path: &Path) -> io::Result<Meta> {
    let m = std::fs::symlink_metadata(path)?;
    let link = m.file_type().is_symlink();
    Ok(Meta {
        dir: m.is_dir(),
        link,
        size: if m.is_file() { m.len() } else { 0 },
    })
}

/// Copies one file or link, counting bytes and stopping when paused or
/// cancelled. Nothing stays of a copy that failed.
pub fn copy_file(from: &Path, to: &Path, job: &Job) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        return copy_link(from, to, &meta, job.kind);
    }
    // Opening a pipe would wait for a program to write to it, forever.
    let special = || {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "pipes, sockets and devices are not copied",
        )
    };
    if !meta.is_file() {
        return Err(special());
    }
    let mut src = OpenOptions::new()
        .read(true)
        // In case it was replaced since: not followed, not waited for.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(from)?;
    let meta = src.metadata()?;
    if !meta.is_file() {
        return Err(special());
    }
    let mut dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        // Nobody else's to read until it has the original's permissions.
        .mode(0o600)
        .open(to)?;
    let result = copy_contents(&mut src, &mut dst, job);
    if result.is_ok() {
        keep(&src, &meta, &dst, job.kind);
    } else {
        drop(dst);
        let _ = std::fs::remove_file(to);
    }
    result
}

fn copy_contents(src: &mut File, dst: &mut File, job: &Job) -> io::Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if job.gate().is_err() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = match src.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dst.write_all(&buf[..n])?;
        job.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
    }
}

/// The same link again, pointing to the same (perhaps relative) path.
fn copy_link(from: &Path, to: &Path, meta: &Metadata, kind: Kind) -> io::Result<()> {
    symlink(std::fs::read_link(from)?, to)?;
    if kind == Kind::Move {
        let _ = std::os::unix::fs::lchown(to, Some(meta.uid()), Some(meta.gid()));
    }
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec(),
        },
        last_modification: Timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec(),
        },
    };
    let _ = rustix::fs::utimensat(CWD, to, &times, AtFlags::SYMLINK_NOFOLLOW);
    Ok(())
}

/// Where two links point, to compare them; None when `path` is no link.
pub fn link_target(path: &Path) -> Option<PathBuf> {
    std::fs::read_link(path).ok()
}

/// Makes `to` no more open than `from`; the rest once it is filled
/// ([`finish_dir`]): a read-only folder could not be filled.
pub fn create_dir(from: &Path, to: &Path) -> io::Result<()> {
    let mode = std::fs::symlink_metadata(from).map_or(0o700, |m| m.mode());
    DirBuilder::new().mode(mode & 0o777 | 0o700).create(to)
}

/// Gives a filled folder the dates, permissions and attributes of `from`.
pub fn finish_dir(from: &Path, to: &Path, kind: Kind) {
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(path)
    };
    if let (Ok(src), Ok(dst)) = (open(from), open(to)) {
        if let Ok(meta) = src.metadata() {
            keep(&src, &meta, &dst, kind);
        }
    }
}

/// Copies what is not contents from `src` (`meta`) to `dst`, as far as the
/// destination takes it.
fn keep(src: &File, meta: &Metadata, dst: &File, kind: Kind) {
    // Before the permissions: they may forbid writing.
    let _ = copy_xattrs(src, dst);
    if kind == Kind::Move {
        // Only root may give files away; for others it stays theirs.
        let _ = fchown(dst, Some(meta.uid()), Some(meta.gid()));
    }
    if let Ok(now) = dst.metadata() {
        let mut mode = meta.mode() & 0o7777;
        if (now.uid(), now.gid()) != (meta.uid(), meta.gid()) {
            // Never a program that runs as somebody else than before.
            mode &= 0o1777;
        }
        if meta.is_dir() {
            // Set by a shared folder on what is made in it.
            mode |= now.mode() & 0o2000;
        }
        let _ = dst.set_permissions(Permissions::from_mode(mode));
    }
    let times = std::fs::FileTimes::new();
    let times = match (meta.accessed(), meta.modified()) {
        (Ok(a), Ok(m)) => times.set_accessed(a).set_modified(m),
        _ => return,
    };
    let _ = dst.set_times(times);
}

/// The user's own attributes and the access lists; not the system's (the
/// security labels belong to the place).
fn copy_xattrs(src: &File, dst: &File) -> rustix::io::Result<()> {
    let mut small = [0u8; 512];
    let mut large;
    let names = match rustix::fs::flistxattr(src, &mut small[..]) {
        Ok(n) => &small[..n],
        Err(Errno::RANGE) => {
            large = vec![0u8; XATTR_MAX];
            let n = rustix::fs::flistxattr(src, &mut large[..])?;
            &large[..n]
        }
        Err(e) => return Err(e),
    };
    for name in names.split(|&b| b == 0) {
        let ours = name.starts_with(b"user.") || name.starts_with(b"system.posix_acl_");
        if !ours {
            continue;
        }
        let Ok(size) = rustix::fs::fgetxattr_query(src, name) else {
            continue;
        };
        let mut value = vec![0u8; size];
        if let Ok(n) = rustix::fs::fgetxattr(src, name, &mut value[..]) {
            let _ = rustix::fs::fsetxattr(dst, name, &value[..n], XattrFlags::empty());
        }
    }
    Ok(())
}
