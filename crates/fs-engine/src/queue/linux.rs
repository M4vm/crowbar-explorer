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

use super::{Job, Kind, Meta, CHUNK};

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
pub fn copy_file(from: &Path, to: &Path, buf: &mut Vec<u8>, job: &Job) -> io::Result<()> {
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
    let result = copy_contents(&mut src, &mut dst, meta.len(), buf, job);
    if result.is_ok() {
        keep(&src, &meta, &dst, job.kind);
    } else {
        drop(dst);
        let _ = std::fs::remove_file(to);
    }
    result
}

/// Copies what `src` (which says it has `size` bytes) holds, up to its end:
/// shares the blocks where the file system can (btrfs, XFS), else has the
/// kernel copy them; what neither takes is read into `buf` and written.
fn copy_contents(
    src: &mut File,
    dst: &mut File,
    size: u64,
    buf: &mut Vec<u8>,
    job: &Job,
) -> io::Result<()> {
    let gate = || {
        job.gate()
            .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
    };
    let count = |n: u64| job.bytes_done.fetch_add(n, Ordering::Relaxed);
    // Files that say 0 may hold something all the same (/proc), and only
    // reading them tells: some kernels answer "0 bytes copied".
    if size > 0 {
        gate()?;
        if rustix::fs::ioctl_ficlone(&*dst, &*src).is_ok() {
            // All of it, as it was at one moment.
            count(dst.metadata()?.len());
            return Ok(());
        }
        // The end, or a refusal (another disk, a special file, a full disk),
        // whatever it is: reading and writing goes on from there, and meets
        // the error again if it is a real one.
        while let Ok(n) = rustix::fs::copy_file_range(&*src, None, &*dst, None, CHUNK) {
            count(n as u64);
            if n < CHUNK {
                break;
            }
            gate()?;
        }
    }
    buf.resize(CHUNK, 0);
    loop {
        gate()?;
        let n = match src.read(buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dst.write_all(&buf[..n])?;
        count(n as u64);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that grew or shrank since its size was asked: all it holds now.
    #[test]
    fn files_changing_size_are_copied_to_their_end() {
        let tag = format!("crowbar-queue-grown-{}", std::process::id());
        let (from, to) = (
            std::env::temp_dir().join(format!("{tag}-from")),
            std::env::temp_dir().join(format!("{tag}-to")),
        );
        let job = Job::new(1, Kind::Copy, Vec::new(), PathBuf::new());
        let bytes: Vec<u8> = (0..2 * CHUNK + 7).map(|b| (b * 7 % 251) as u8).collect();
        std::fs::write(&from, &bytes).unwrap();
        let mut buf = Vec::new();
        for said in [0, 1, bytes.len() as u64, 1 << 40] {
            let done = job.bytes_done.swap(0, Ordering::Relaxed);
            assert!(said == 0 || done == bytes.len() as u64);
            let mut src = File::open(&from).unwrap();
            let mut dst = File::create(&to).unwrap();
            copy_contents(&mut src, &mut dst, said, &mut buf, &job).unwrap();
            assert!(std::fs::read(&to).unwrap() == bytes, "said {said}");
        }
        std::fs::remove_file(&from).unwrap();
        std::fs::remove_file(&to).unwrap();
    }
}
