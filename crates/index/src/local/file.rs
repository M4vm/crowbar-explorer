//! The saved index: a header with a checksum, then an rkyv archive of
//! [`SavedTree`]. Only the user can read it: it holds the names of all their
//! files. A damaged file is an error, and the disks are read again.

use super::tree::{SavedTree, Tree};
use crate::persist::corrupt;
use rkyv::rancor;
use rkyv::util::AlignedVec;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const MAGIC: [u8; 8] = *b"CRWBLNX\0";
/// Bump when [`SavedTree`] or what it holds changes.
/// 2: when each file was last changed.
const VERSION: u32 = 2;
/// Magic, version, the archive's CRC-32. Keeps the archive aligned to 16.
const HEADER: usize = 16;
/// Written this much at a time, looking whether to stop between.
const STEP: usize = 1 << 20;

/// Writes `saved` over `path`, through a temporary file and a rename.
/// `Interrupted` when `stop` was set meanwhile (the old file stays).
pub(crate) fn write(saved: &SavedTree, path: &Path, stop: &AtomicBool) -> io::Result<u64> {
    let bytes = rkyv::to_bytes::<rancor::Error>(saved).map_err(io::Error::other)?;
    let temp = temp_of(path, std::process::id());
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let mut header = [0u8; HEADER];
        header[..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        header[12..].copy_from_slice(&crc32fast::hash(&bytes).to_le_bytes());
        file.write_all(&header)?;
        for part in bytes.chunks(STEP) {
            if stop.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            file.write_all(part)?;
        }
        file.sync_all()?;
        // Turned off meanwhile: it must not come back.
        if stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        std::fs::rename(&temp, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    Ok((HEADER + bytes.len()) as u64)
}

pub fn read(path: &Path) -> io::Result<Tree> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    // SAFETY: no arguments, and it cannot fail.
    let me = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != me {
        return Err(corrupt("not this user's".into()));
    }
    let mut header = [0u8; HEADER];
    file.read_exact(&mut header)
        .map_err(|_| corrupt("cut off".into()))?;
    let field = |at: usize| {
        u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    if header[..8] != MAGIC {
        return Err(corrupt("not a Crowbar index file".into()));
    }
    if field(8) != VERSION {
        return Err(corrupt(format!("format {}", field(8))));
    }
    let len = usize::try_from(meta.len()).unwrap_or(0);
    let mut bytes = AlignedVec::<16>::with_capacity(len.min(1 << 34));
    bytes.extend_from_reader(&mut file)?;
    if crc32fast::hash(&bytes) != field(12) {
        return Err(corrupt("the checksum does not match".into()));
    }
    let saved =
        rkyv::from_bytes::<SavedTree, rancor::Error>(&bytes).map_err(|e| corrupt(e.to_string()))?;
    drop(bytes);
    Tree::from_saved(saved)
}

fn temp_of(path: &Path, process: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{process}.tmp"));
    name.into()
}

/// Removes temporary files left by a Crowbar that was killed while saving.
pub fn clean_up(path: &Path) {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let left = entry.file_name();
        if let Some(process) = temp_process(&left, name) {
            // One that still runs may be writing it.
            if !Path::new("/proc").join(process.to_string()).exists() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn temp_process(name: &OsStr, of: &OsStr) -> Option<u32> {
    let rest = name.to_str()?.strip_prefix(of.to_str()?)?;
    rest.strip_prefix('.')?.strip_suffix(".tmp")?.parse().ok()
}

/// Removes the saved index: the user turned the index off.
pub fn remove(path: &Path) -> io::Result<()> {
    clean_up(path);
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
