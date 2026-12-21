//! Reading folders on a few threads that stay out of the way: the lowest CPU
//! and disk priority.

use super::tree::{Found, Listing, DIRECTORY, HIDDEN, LINK};
use crate::store::Slot;
use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::IndexMounts;
use std::fs::{DirEntry, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

/// 100 ns units from 1601 to 1970.
const FILETIME_UNIX: i64 = 116_444_736_000_000_000;
/// A folder that changed this lately (ns) can change again within the same
/// tick of the file system's clock, unseen: it is read again next time.
const FRESH: i64 = 2_000_000_000;

/// A folder to look at.
pub struct Job {
    pub slot: Slot,
    pub path: PathBuf,
    /// When it last changed as far as known: it is not read again if it
    /// still says so. 0: read it whatever it says.
    pub stamp: i64,
}

pub enum Read {
    /// As it was.
    Same,
    Listed {
        stamp: i64,
        listing: Listing,
    },
    /// Not allowed, or not to be read; the listing holds what leads to a disk
    /// that is.
    Unread {
        stamp: i64,
        listing: Listing,
    },
    /// Not there (any more).
    Gone,
    /// Something else went wrong: what is known about it stays.
    Failed,
}

/// Jobs go in, answers come out. Dropping it ends the threads.
pub struct Pool {
    pub jobs: Sender<(Arc<IndexMounts>, Vec<Job>)>,
    pub answers: Receiver<Vec<(Slot, Read)>>,
}

impl Pool {
    pub fn start(threads: usize, stop: &Arc<AtomicBool>) -> io::Result<Pool> {
        let (jobs, work) = crossbeam_channel::unbounded::<(Arc<IndexMounts>, Vec<Job>)>();
        let (send, answers) = crossbeam_channel::unbounded();
        for i in 0..threads {
            let (work, send, stop) = (work.clone(), send.clone(), Arc::clone(stop));
            std::thread::Builder::new()
                .name(format!("crowbar-index-{i}"))
                .spawn(move || {
                    step_back(19, true);
                    for (mounts, jobs) in work {
                        let answer: Vec<_> = jobs
                            .into_iter()
                            .map_while(|job| {
                                let go_on = !stop.load(Ordering::Relaxed);
                                go_on.then(|| (job.slot, look(&job, &mounts, &stop)))
                            })
                            .collect();
                        if stop.load(Ordering::Relaxed) || send.send(answer).is_err() {
                            return;
                        }
                    }
                })?;
        }
        Ok(Pool { jobs, answers })
    }
}

/// Lowers this thread's CPU priority to `nice`, and its disk priority: with
/// `idle`, it reads only when no one else does (where the disk's scheduler
/// looks at that).
pub fn step_back(nice: i32, idle: bool) {
    const WHO_PROCESS: libc::c_int = 1;
    const CLASS_SHIFT: libc::c_int = 13;
    const BEST_EFFORT_LOWEST: libc::c_int = 2 << CLASS_SHIFT | 7;
    const IDLE: libc::c_int = 3 << CLASS_SHIFT;
    let class = if idle { IDLE } else { BEST_EFFORT_LOWEST };
    // SAFETY: plain numbers; 0 means the calling thread for both (Linux
    // keeps both priorities per thread). A failure leaves them as they were.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, nice);
        libc::syscall(libc::SYS_ioprio_set, WHO_PROCESS, 0, class);
    }
}

pub fn stamp_of(meta: &Metadata) -> i64 {
    // The ctime: unlike the mtime, no program can set it back.
    meta.ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.ctime_nsec())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// Now, in 100 ns units since 1601.
pub fn file_time_now() -> i64 {
    now() / 100 + FILETIME_UNIX
}

fn look(job: &Job, mounts: &IndexMounts, stop: &AtomicBool) -> Read {
    let path = &job.path;
    if mounts.skips(path) {
        let mut listing = Listing::default();
        for name in mounts.on_the_way(path) {
            listing.push(folder(name.as_bytes()));
        }
        return Read::Unread { stamp: 0, listing };
    }
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => m,
        Ok(_) => return Read::Gone,
        Err(e) => return failed(&e, 0),
    };
    let mut stamp = stamp_of(&meta);
    let timed = mounts.is_timed(path);
    if timed && job.stamp != 0 && stamp == job.stamp {
        return Read::Same;
    }
    if !timed || stamp > now() - FRESH {
        stamp = 0;
    }
    let mut listing = Listing::default();
    let entries = match std::fs::read_dir(path) {
        Ok(e) => e,
        Err(e) => return failed(&e, stamp),
    };
    for entry in entries {
        if listing.len() % 1024 == 1023 && stop.load(Ordering::Relaxed) {
            return Read::Failed;
        }
        let Ok(entry) = entry else {
            return Read::Failed;
        };
        push(&mut listing, &entry);
    }
    Read::Listed { stamp, listing }
}

fn failed(e: &io::Error, stamp: i64) -> Read {
    match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Read::Gone,
        io::ErrorKind::PermissionDenied => Read::Unread {
            stamp,
            listing: Listing::default(),
        },
        _ => Read::Failed,
    }
}

fn push(listing: &mut Listing, entry: &DirEntry) {
    let name = entry.file_name();
    // A folder is not asked for more: it can be a network share that hangs.
    if entry.file_type().is_ok_and(|t| t.is_dir()) {
        listing.push(folder(name.as_bytes()));
    } else if let Ok(meta) = entry.metadata() {
        let (attributes, size, modified) = facts(name.as_bytes(), &meta);
        listing.push(Found {
            name: name.as_bytes(),
            attributes,
            size,
            modified,
        });
    }
}

pub fn folder(name: &[u8]) -> Found<'_> {
    Found {
        name,
        attributes: DIRECTORY | hidden(name),
        size: 0,
        modified: 0,
    }
}

fn hidden(name: &[u8]) -> u32 {
    if name.starts_with(b".") {
        HIDDEN
    } else {
        0
    }
}

/// Attributes, size and time of change.
fn facts(name: &[u8], meta: &Metadata) -> (u32, u64, i64) {
    if meta.is_dir() {
        return (DIRECTORY | hidden(name), 0, 0);
    }
    let link = if meta.is_symlink() { LINK } else { 0 };
    let modified = meta
        .mtime()
        .saturating_mul(10_000_000)
        .saturating_add(meta.mtime_nsec() / 100)
        .saturating_add(FILETIME_UNIX);
    // A file from the future is not news for ever.
    let modified = modified.min(file_time_now());
    (hidden(name) | link, meta.len(), modified)
}

/// What is at `path` now. None: nothing.
pub fn look_at(path: &Path, name: &[u8], mounts: &IndexMounts) -> Option<(u32, u64, i64)> {
    if mounts.skips(path) {
        return Some((DIRECTORY | hidden(name), 0, 0));
    }
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(facts(name, &meta))
}
