//! inotify watches on many folders, and waiting for them, for a mount
//! change or for a wake-up at once.

use crate::store::Slot;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

/// What the index wants to know: names that come and go, and files closed
/// after writing (not every write: a download would wake us all the time).
const MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    // Dates set afterwards, as some programs do when they copy. (Only the
    // modified one, as `touch -m` does, is IN_MODIFY: one event a write.)
    | libc::IN_ATTRIB
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW
    | libc::IN_EXCL_UNLINK;
/// The most watches used, whatever the system allows: each keeps about 1 KB
/// of the kernel's memory.
const MOST: usize = 32 * 1024;

/// How many watches to use: a quarter of what the user's programs may have
/// together, at most [`MOST`].
pub fn budget() -> usize {
    std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()
        .and_then(|t| t.trim().parse::<usize>().ok())
        .map_or(2048, |max| (max / 4).min(MOST))
}

/// A wake-up from another thread.
pub struct Wake(OwnedFd);

impl Wake {
    pub fn new() -> io::Result<Self> {
        // SAFETY: no pointers; a new descriptor or -1.
        owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) }).map(Self)
    }

    pub fn wake(&self) {
        let one = 1u64.to_ne_bytes();
        // SAFETY: the descriptor is live; writes 8 bytes from a local buffer.
        let _ = unsafe { libc::write(self.0.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    }

    fn clear(&self) {
        let mut count = [0u8; 8];
        // SAFETY: the descriptor is live and does not block; reads at most 8
        // bytes into a local buffer.
        let _ = unsafe { libc::read(self.0.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
    }
}

fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor this code owns from now on.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What happened in the watched folders.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// `name` in the folder changed; `arrived`: it was made or moved there.
    Name {
        folder: Slot,
        name: Vec<u8>,
        arrived: bool,
    },
    /// Events were lost: anything can have changed.
    Lost,
}

pub enum Added {
    Yes,
    /// The folder is gone or not ours to watch.
    No,
    /// The user's programs have no watches left.
    Full,
}

/// The watched folders. Off (every call does nothing) where inotify is not
/// to be had.
pub struct Watches {
    inotify: Option<OwnedFd>,
    folders: HashMap<i32, Slot>,
    ids: HashMap<Slot, i32>,
    mounts: Option<File>,
    pub budget: usize,
}

impl Watches {
    pub fn new(budget: usize) -> Self {
        let inotify = if budget == 0 {
            None
        } else {
            // SAFETY: no pointers; a new descriptor or -1.
            owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) }).ok()
        };
        Self {
            inotify,
            folders: HashMap::new(),
            ids: HashMap::new(),
            mounts: File::open("/proc/self/mountinfo").ok(),
            budget,
        }
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn has(&self, slot: Slot) -> bool {
        self.ids.contains_key(&slot)
    }

    pub fn has_room(&self) -> bool {
        self.inotify.is_some() && self.ids.len() < self.budget
    }

    pub fn add(&mut self, slot: Slot, path: &Path) -> Added {
        let Some(inotify) = self
            .inotify
            .as_ref()
            .filter(|_| self.ids.len() < self.budget)
        else {
            return Added::Full;
        };
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return Added::No;
        };
        // SAFETY: the descriptor is live and the path NUL-terminated.
        let id = unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), path.as_ptr(), MASK) };
        if id < 0 {
            let full = io::Error::last_os_error().raw_os_error() == Some(libc::ENOSPC);
            return if full { Added::Full } else { Added::No };
        }
        // The same folder under its new name keeps its watch's number.
        if let Some(old) = self.folders.insert(id, slot) {
            if old != slot {
                self.ids.remove(&old);
            }
        }
        self.ids.insert(slot, id);
        Added::Yes
    }

    pub fn remove(&mut self, slot: Slot) {
        let Some(id) = self.ids.remove(&slot) else {
            return;
        };
        self.folders.remove(&id);
        if let Some(inotify) = &self.inotify {
            // SAFETY: the descriptor is live; a number that is not a watch
            // any more is only an error.
            unsafe { libc::inotify_rm_watch(inotify.as_raw_fd(), id) };
        }
    }

    /// Another program needs watches: gives back all but `keep` of ours,
    /// and takes no more than that from now on.
    pub fn give_back(&mut self, keep: usize) {
        self.budget = keep;
        // The last ones added matter least.
        let mut slots: Vec<(i32, Slot)> = self.ids.iter().map(|(&s, &id)| (id, s)).collect();
        slots.sort_unstable();
        for (_, slot) in slots.into_iter().skip(keep) {
            self.remove(slot);
        }
    }

    /// The slots changed: `moved` gives each old one's new one.
    pub fn renumber(&mut self, moved: &[Slot]) {
        let to = |s: Slot| moved.get(s as usize).copied().unwrap_or(Slot::MAX);
        for slot in self.folders.values_mut() {
            *slot = to(*slot);
        }
        self.folders.retain(|_, slot| *slot != Slot::MAX);
        self.ids = self.folders.iter().map(|(&id, &s)| (s, id)).collect();
    }

    /// Waits until `wake` is woken, a mount changes (then true), `wait` is
    /// over, or, with `events`, something happens in a watched folder.
    pub fn wait(&self, wake: &Wake, wait: Duration, events: bool) -> bool {
        // Negative descriptors are left out by the kernel.
        let fd = |file: Option<i32>| file.unwrap_or(-1);
        let mut fds = [
            libc::pollfd {
                fd: wake.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: fd(self
                    .inotify
                    .as_ref()
                    .filter(|_| events)
                    .map(|f| f.as_raw_fd())),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: fd(self.mounts.as_ref().map(|f| f.as_raw_fd())),
                events: libc::POLLPRI,
                revents: 0,
            },
        ];
        let millis = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: live (or negative) descriptors in a local array of the
        // given length.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
        if ready <= 0 {
            return false;
        }
        if fds[0].revents != 0 {
            wake.clear();
        }
        fds[2].revents != 0
    }

    /// Everything that happened since the last call; never waits.
    pub fn events(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        let Some(inotify) = self.inotify.as_ref().map(|f| f.as_raw_fd()) else {
            return events;
        };
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            // SAFETY: the descriptor is live and does not block; reads at
            // most the buffer's length into it.
            let read = unsafe { libc::read(inotify, buffer.as_mut_ptr().cast(), buffer.len()) };
            if read < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let Some(records) = usize::try_from(read).ok().filter(|&n| n > 0) else {
                return events;
            };
            self.parse(&buffer[..records], &mut events);
        }
    }

    fn parse(&mut self, mut records: &[u8], events: &mut Vec<Event>) {
        const HEAD: usize = size_of::<libc::inotify_event>();
        while records.len() >= HEAD {
            // wd, mask, cookie and the name's length, 4 bytes each.
            let field = |at: usize| {
                u32::from_ne_bytes([
                    records[at],
                    records[at + 1],
                    records[at + 2],
                    records[at + 3],
                ])
            };
            let (id, mask, len) = (field(0) as i32, field(4), field(12) as usize);
            let name = records.get(HEAD..HEAD + len).unwrap_or_default();
            // Padded with NULs.
            let name = name.split(|&b| b == 0).next().unwrap_or_default();
            if mask & libc::IN_Q_OVERFLOW != 0 {
                events.push(Event::Lost);
            } else if mask & libc::IN_IGNORED != 0 {
                // The folder is gone, and its watch with it.
                if let Some(slot) = self.folders.remove(&id) {
                    self.ids.remove(&slot);
                }
            } else if let (Some(&folder), false) = (self.folders.get(&id), name.is_empty()) {
                events.push(Event::Name {
                    folder,
                    name: name.to_vec(),
                    arrived: mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0,
                });
            }
            records = records.get(HEAD + len..).unwrap_or(&[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: i32, mask: u32, name: &[u8]) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&id.to_ne_bytes());
        r.extend_from_slice(&mask.to_ne_bytes());
        r.extend_from_slice(&0u32.to_ne_bytes());
        let len = if name.is_empty() {
            0
        } else {
            (name.len() / 16 + 1) * 16
        };
        r.extend_from_slice(&(len as u32).to_ne_bytes());
        r.extend_from_slice(name);
        r.resize(16 + len, 0);
        r
    }

    #[test]
    fn records_name_what_changed_and_say_when_some_were_lost() {
        let mut w = Watches::new(0);
        w.folders.insert(7, 70);
        w.ids.insert(70, 7);
        let mut bytes = record(7, libc::IN_MOVED_TO, b"caf\xe9");
        bytes.extend(record(8, libc::IN_CREATE, b"not ours"));
        bytes.extend(record(-1, libc::IN_Q_OVERFLOW, b""));
        bytes.extend(record(7, libc::IN_CLOSE_WRITE, b"b"));
        bytes.extend(record(7, libc::IN_IGNORED, b""));
        let mut events = Vec::new();
        w.parse(&bytes, &mut events);
        let name = |name: &[u8], arrived| Event::Name {
            folder: 70,
            name: name.to_vec(),
            arrived,
        };
        assert_eq!(
            events,
            [name(b"caf\xe9", true), Event::Lost, name(b"b", false)]
        );
        assert_eq!(w.len(), 0, "its folder is gone");
        // Cut off in the middle: no panic.
        w.parse(&bytes[..20], &mut events);
    }

    #[test]
    fn a_share_of_the_watches_is_given_back() {
        let dir = std::env::temp_dir().join(format!("crowbar-give-back-{}", std::process::id()));
        let mut w = Watches::new(4);
        for i in 0..5 {
            let sub = dir.join(i.to_string());
            std::fs::create_dir_all(&sub).unwrap();
            let added = w.add(i, &sub);
            assert!(matches!(
                (i < 4, added),
                (true, Added::Yes) | (false, Added::Full)
            ));
        }
        w.give_back(2);
        assert!(w.has(0) && w.has(1) && !w.has(2) && !w.has(3));
        assert!(!w.has_room());
        // Slot 0 went, 1 became 0.
        w.renumber(&[Slot::MAX, 0]);
        assert!(w.has(0) && !w.has(1));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
