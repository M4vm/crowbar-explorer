//! Keeping an index current from the volume's change journal.
//!
//! [`follow`] moves the index behind a lock and starts a thread that waits on
//! `FSCTL_READ_USN_JOURNAL` (overlapped, so dropping the [`Follower`] stops it
//! at once, or after the batch it is at) and applies every batch of records under a short write lock.
//! Searches take the read lock.
//!
//! If the journal no longer reaches back to the index (it wrapped while the
//! index was not followed, or was deleted and recreated), the thread reads the
//! volume again and swaps the new index in; the old one answers until then.

use crate::record::{enum_buffer, Records};
use crate::store::{Change, JournalPos, VolumeIndex};
use crossbeam_channel::{Receiver, Sender};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

/// An index shared between the follower thread and searches.
pub type Shared = Arc<RwLock<VolumeIndex>>;

#[derive(Debug)]
pub enum FollowEvent {
    /// A batch of records changed `changes` files or folders.
    Applied { changes: usize },
    /// Every change made before following started is applied: the index is
    /// up to date. `changes` records changed it on the way, which took `took`.
    /// Sent once per start, and again after a rebuild.
    CaughtUp { changes: usize, took: Duration },
    /// The journal no longer reaches back to the index, for this reason: the
    /// volume is being read again, and the old index answers meanwhile.
    Rebuilding(String),
    /// The new index is in place.
    Rebuilt { took: Duration },
    /// Following ended (the journal was turned off, the volume went away). The
    /// index stays as it was, and can be followed again. Always the last event.
    Stopped(io::Error),
}

pub(crate) type Notify = Arc<dyn Fn() + Send + Sync>;

/// An index kept current. Dropping it stops the thread without waiting.
pub struct Follower {
    index: Shared,
    events: Receiver<FollowEvent>,
    stop: Arc<Stop>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Tells the follower thread to stop.
struct Stop {
    /// Looked at between batches, while catching up or reading a volume again.
    set: AtomicBool,
    /// Ends its wait for changes.
    #[cfg(windows)]
    event: crate::win::Event,
}

impl Stop {
    fn new() -> io::Result<Self> {
        Ok(Self {
            set: AtomicBool::new(false),
            #[cfg(windows)]
            event: crate::win::Event::new()?,
        })
    }

    fn set(&self) {
        self.set.store(true, Ordering::Relaxed);
        #[cfg(windows)]
        self.event.set();
    }

    #[cfg(windows)]
    fn is_set(&self) -> bool {
        self.set.load(Ordering::Relaxed)
    }
}

impl Follower {
    pub fn index(&self) -> &Shared {
        &self.index
    }

    /// Reads the index (a short read lock; the follower waits meanwhile).
    pub fn read(&self) -> RwLockReadGuard<'_, VolumeIndex> {
        read(&self.index)
    }

    /// Saves the index (see [`crate::save`]). The read lock is held only while
    /// the compacted copy is made, not while it is written.
    pub fn save(&self, path: &std::path::Path) -> io::Result<u64> {
        let saved = self.read().to_saved()?;
        crate::persist::write_saved(&saved, path)
    }

    /// Stops the thread and waits for it: from then on it writes no more to the
    /// index. It ends at once, or after the batch it is at.
    pub(crate) fn end(mut self) {
        self.stop.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// The events, read with `try_recv`/`recv_timeout` after `notify` ran.
    pub fn events(&self) -> &Receiver<FollowEvent> {
        &self.events
    }
}

#[cfg(test)]
impl Follower {
    /// A follower whose events a test sends.
    pub(crate) fn fake(index: Shared, events: Receiver<FollowEvent>) -> Self {
        let stop = Arc::new(Stop::new().unwrap());
        Self {
            index,
            events,
            stop,
            thread: None,
        }
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        self.stop.set();
    }
}

/// Starts following the journal from where `index` was read or last saved.
/// `notify` runs after each event is sent. Errors only if the thread or its
/// stop event cannot be created; everything else arrives as
/// [`FollowEvent::Stopped`].
pub fn follow(
    index: VolumeIndex,
    notify: impl Fn() + Send + Sync + 'static,
) -> io::Result<Follower> {
    follow_shared(Arc::new(RwLock::new(index)), Arc::new(notify))
}

/// [`follow`] for an index that is searched already. No other follower may
/// still be running on it.
pub(crate) fn follow_shared(index: Shared, notify: Notify) -> io::Result<Follower> {
    let (tx, rx) = crossbeam_channel::unbounded();
    let stop = Arc::new(Stop::new()?);
    #[cfg(windows)]
    {
        let (thread_stop, thread_index) = (Arc::clone(&stop), Arc::clone(&index));
        let thread = std::thread::Builder::new()
            .name("crowbar-journal".into())
            .spawn(move || {
                let send = |event| send(&tx, &notify, event);
                if let Err(e) = imp::run(&thread_index, &thread_stop, &send) {
                    send(FollowEvent::Stopped(e));
                }
            })?;
        Ok(Follower {
            index,
            events: rx,
            stop,
            thread: Some(thread),
        })
    }
    #[cfg(not(windows))]
    {
        let stopped = io::Error::new(
            io::ErrorKind::Unsupported,
            "the change journal needs Windows",
        );
        send(&tx, &notify, FollowEvent::Stopped(stopped));
        Ok(Follower {
            index,
            events: rx,
            stop,
            thread: None,
        })
    }
}

/// Sends `event`; false once the `Follower` (and its receiver) is gone.
fn send(tx: &Sender<FollowEvent>, notify: &Notify, event: FollowEvent) -> bool {
    let sent = tx.send(event).is_ok();
    if sent {
        notify();
    }
    sent
}

/// Applies one `FSCTL_READ_USN_JOURNAL` result (the next USN, then records)
/// and moves the index's journal position past it. Returns how many records
/// changed the index. On an error the position stays, so the same records are
/// read again (applying a record twice is harmless).
pub fn apply_journal_buffer(ix: &mut VolumeIndex, buf: &[u8]) -> io::Result<usize> {
    let next = buf
        .get(..8)
        .and_then(|b| b.try_into().ok())
        .map(i64::from_le_bytes)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "journal buffer too short"))?;
    let mut changes = 0;
    for record in Records::new(&buf[8..]) {
        if ix.apply(&record?)? != Change::None {
            changes += 1;
        }
    }
    let id = ix.journal().id;
    ix.set_journal(JournalPos { id, next_usn: next });
    Ok(changes)
}

/// Applies one journal result (see [`apply_journal_buffer`]) to the shared
/// index, asks `facts_of` for the size and date of the files it changed, and
/// frees what deleted files took once that is worth it. Returns how many
/// records changed the index. Only the thread that follows may call this.
///
/// The index holds one name per file. When a file got or lost a hard link,
/// `name_of` is asked for one it has now: what `FSCTL_ENUM_USN_DATA` answers
/// from that file on.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn apply_batch(
    index: &Shared,
    bytes: &[u8],
    facts_of: impl Fn(u64) -> Option<(u64, i64)>,
    name_of: impl Fn(u64) -> Option<Vec<u8>>,
) -> io::Result<usize> {
    let (mut changes, resized, relinked) = {
        let mut ix = write(index);
        let changes = apply_journal_buffer(&mut ix, bytes)?;
        (changes, ix.take_resized(), ix.take_relinked())
    };
    for frn in relinked {
        // `None`, or the next file, if it is gone: its deletion follows.
        let Some(answer) = name_of(frn) else { continue };
        let Ok((_, mut records)) = enum_buffer(&answer) else {
            continue;
        };
        let first = records.next().and_then(Result::ok);
        if let Some(record) = first.filter(|r| r.frn == frn) {
            changes += usize::from(write(index).apply(&record)? != Change::None);
        }
    }
    if !resized.is_empty() {
        // Asked of the file system outside the lock: searches go on.
        let facts: Vec<(u64, (u64, i64))> = resized
            .into_iter()
            .filter_map(|frn| Some((frn, facts_of(frn)?)))
            .collect();
        let mut ix = write(index);
        for (frn, (size, modified)) in facts {
            let resized = ix.set_size(frn, size);
            changes += usize::from(ix.set_modified(frn, modified) || resized);
        }
    }
    compact_if_wasteful(index);
    Ok(changes)
}

/// Every change from before following started is applied: some of them can be
/// older than what the index holds, as it was read while they were made (see
/// [`VolumeIndex::apply`]). From here on every change carries its difference.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn settle(index: &Shared) {
    write(index).add_up_folders();
}

/// Following a journal from where the index stood until it is up to date.
#[cfg_attr(not(windows), allow(dead_code))]
struct CatchUp {
    /// Where the journal stood when following started.
    target: i64,
    /// What changed the index so far; `None` once it is up to date.
    changes: Option<usize>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl CatchUp {
    fn new(target: i64) -> Self {
        Self {
            target,
            changes: Some(0),
        }
    }

    /// After `changes` more were applied: all of them, the one time the index
    /// is up to date. Nobody may hold a lock on the index here, not even in an
    /// argument of the call: it is taken for reading, then for writing.
    fn reached(&mut self, index: &Shared, changes: usize) -> Option<usize> {
        let all = self.changes.as_mut()?;
        *all += changes;
        let next = read(index).journal().next_usn;
        if next < self.target {
            return None;
        }
        let all = self.changes.take()?;
        if all > 0 {
            settle(index);
        }
        Some(all)
    }
}

/// Swaps in a compacted copy of a wasteful index. The copy is made under the
/// read lock, so searches go on; nothing else writes meanwhile (see
/// [`apply_batch`]).
#[cfg_attr(not(windows), allow(dead_code))]
fn compact_if_wasteful(index: &Shared) {
    let compacted = {
        let ix = read(index);
        if !ix.is_wasteful() {
            return;
        }
        ix.compacted()
    };
    // Cannot fail for an index that was built or loaded; if it did, the index
    // would go on as it is.
    if let Ok(fresh) = compacted {
        let old = std::mem::replace(&mut *write(index), fresh);
        // Freed after the lock is given back.
        drop(old);
    }
}

/// The read lock; a panic elsewhere while writing does not lose the index.
pub(crate) fn read(index: &Shared) -> RwLockReadGuard<'_, VolumeIndex> {
    index.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn write(index: &Shared) -> RwLockWriteGuard<'_, VolumeIndex> {
    index.write().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(windows)]
mod imp {
    use super::{apply_batch, read, write, CatchUp, FollowEvent, Shared, Stop};
    use crate::mft::imp::record_from;
    use crate::mft::read_volume_sized_until;
    use crate::sizes::imp::facts_by_id;
    use crate::win::{as_bytes, open_volume, query_journal, win_err, Event, Owned};
    use std::ffi::c_void;
    use std::io;
    use std::time::Instant;
    use windows::Win32::Foundation::{WAIT_EVENT, WAIT_OBJECT_0};
    use windows::Win32::System::Ioctl::{FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1};
    use windows::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};
    use windows::Win32::System::IO::{
        CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
    };

    /// Bytes of records per read.
    const BUFFER: usize = 64 << 10;
    const ERROR_IO_PENDING: i32 = 997;
    const ERROR_JOURNAL_DELETE_IN_PROGRESS: i32 = 1178;
    const ERROR_JOURNAL_NOT_ACTIVE: i32 = 1179;
    const ERROR_JOURNAL_ENTRY_DELETED: i32 = 1181;

    enum Outcome {
        Stopped,
        Rebuild(String),
    }

    /// Follows until stopped (`Ok`) or following fails (`Err`).
    pub fn run(index: &Shared, stop: &Stop, send: &dyn Fn(FollowEvent) -> bool) -> io::Result<()> {
        let root = read(index).root().to_owned();
        loop {
            match follow_journal(&root, index, stop, send)? {
                Outcome::Stopped => return Ok(()),
                Outcome::Rebuild(why) => {
                    if !send(FollowEvent::Rebuilding(why)) {
                        return Ok(());
                    }
                    let start = Instant::now();
                    let fresh = match read_volume_sized_until(&root, &stop.set) {
                        Err(_) if stop.is_set() => return Ok(()),
                        read => read?,
                    };
                    *write(index) = fresh;
                    if !send(FollowEvent::Rebuilt {
                        took: start.elapsed(),
                    }) {
                        return Ok(());
                    }
                }
            }
        }
    }

    fn follow_journal(
        root: &str,
        index: &Shared,
        stop: &Stop,
        send: &dyn Fn(FollowEvent) -> bool,
    ) -> io::Result<Outcome> {
        let start = Instant::now();
        let pos = read(index).journal();
        // For what is asked and answered at once.
        let plain = open_volume(root, false)?;
        let journal = query_journal(&plain)?;
        if journal.UsnJournalID != pos.id {
            return Ok(Outcome::Rebuild("the change journal was recreated".into()));
        }
        if pos.next_usn < journal.FirstUsn {
            return Ok(Outcome::Rebuild(gone()));
        }
        let volume = open_volume(root, true)?;
        let done = Event::new()?;
        let mut buf = vec![0u64; BUFFER / 8];
        let mut catching_up = CatchUp::new(journal.NextUsn);
        let mut caught_up = |changes: usize| -> bool {
            match catching_up.reached(index, changes) {
                Some(changes) => send(FollowEvent::CaughtUp {
                    changes,
                    took: start.elapsed(),
                }),
                None => true,
            }
        };
        if !caught_up(0) {
            return Ok(Outcome::Stopped);
        }
        loop {
            // While there is more to read, the wait below never sees it.
            if stop.is_set() {
                return Ok(Outcome::Stopped);
            }
            let input = READ_USN_JOURNAL_DATA_V1 {
                StartUsn: read(index).journal().next_usn,
                ReasonMask: u32::MAX,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                // Wait until there is at least one record.
                BytesToWaitFor: 1,
                UsnJournalID: pos.id,
                MinMajorVersion: 2,
                MaxMajorVersion: 3,
            };
            done.reset()?;
            let n = match read_once(&volume, &done, &stop.event, &input, &mut buf) {
                Ok(Some(n)) => n,
                Ok(None) => return Ok(Outcome::Stopped),
                Err(e) if is_gone(&e) => return Ok(Outcome::Rebuild(gone())),
                Err(e) => return Err(e),
            };
            let bytes = &as_bytes(&buf)[..n.min(BUFFER)];
            let changes = apply_batch(
                index,
                bytes,
                |frn| facts_by_id(&volume, frn),
                |frn| record_from(&plain, frn),
            )?;
            if changes > 0 && !send(FollowEvent::Applied { changes }) {
                return Ok(Outcome::Stopped);
            }
            if !caught_up(changes) {
                return Ok(Outcome::Stopped);
            }
        }
    }

    fn gone() -> String {
        "the change journal no longer reaches back to the index".into()
    }

    fn is_gone(e: &io::Error) -> bool {
        matches!(
            e.raw_os_error(),
            Some(
                ERROR_JOURNAL_ENTRY_DELETED
                    | ERROR_JOURNAL_DELETE_IN_PROGRESS
                    | ERROR_JOURNAL_NOT_ACTIVE
            )
        )
    }

    /// Issues one journal read and waits for it or for `stop`: the bytes read,
    /// or `None` on stop. The request never outlives this call: on stop it is
    /// cancelled and its completion awaited, so `input`, `buf` and the
    /// OVERLAPPED stay valid for as long as the kernel may use them.
    fn read_once(
        volume: &Owned,
        done: &Event,
        stop: &Event,
        input: &READ_USN_JOURNAL_DATA_V1,
        buf: &mut [u64],
    ) -> io::Result<Option<usize>> {
        let mut overlapped = OVERLAPPED {
            hEvent: done.handle(),
            ..Default::default()
        };
        let size = u32::try_from(size_of_val(buf)).unwrap_or(!7);
        // SAFETY: `volume` was opened with FILE_FLAG_OVERLAPPED. `input`, `buf`
        // (8-byte aligned, `size` bytes) and `overlapped` live until the request
        // has completed: every path below sees it complete or cancels it and
        // waits for completion.
        let started = unsafe {
            DeviceIoControl(
                volume.0,
                FSCTL_READ_USN_JOURNAL,
                Some(input as *const _ as *const c_void),
                size_of::<READ_USN_JOURNAL_DATA_V1>() as u32,
                Some(buf.as_mut_ptr() as *mut c_void),
                size,
                None,
                Some(&mut overlapped),
            )
        };
        if let Err(e) = started.map_err(win_err) {
            if e.raw_os_error() != Some(ERROR_IO_PENDING) {
                return Err(e);
            }
        }
        // SAFETY: both handles are live events owned by the caller.
        let woke: WAIT_EVENT =
            unsafe { WaitForMultipleObjects(&[done.handle(), stop.handle()], false, INFINITE) };
        let mut bytes = 0u32;
        if woke == WAIT_OBJECT_0 {
            // SAFETY: the request completed (its event is set); this only reads
            // its status from `overlapped`.
            unsafe { GetOverlappedResult(volume.0, &overlapped, &mut bytes, false) }
                .map_err(win_err)?;
            return Ok(Some(bytes as usize));
        }
        // SAFETY: cancels only this request on our own handle, then blocks until
        // it has completed (cancelled or not).
        unsafe {
            let _ = CancelIoEx(volume.0, Some(&overlapped));
            let _ = GetOverlappedResult(volume.0, &overlapped, &mut bytes, true);
        }
        if woke == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            Ok(None)
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::build::v2;
    use crate::store::Builder;

    #[test]
    fn a_journal_buffer_is_applied_and_moves_the_position() {
        let mut b = Builder::new(r"C:\");
        b.add(20 | 1 << 48, 5, 0x10, "Docs".encode_utf16()).unwrap();
        let mut ix = b.finish(JournalPos {
            id: 7,
            next_usn: 100,
        });
        let mut buf = 250i64.to_le_bytes().to_vec();
        buf.extend(v2(30 | 1 << 48, 20 | 1 << 48, 100, 0x100, 0, "new.txt"));
        buf.extend(v2(
            30 | 1 << 48,
            20 | 1 << 48,
            150,
            0x8000_0100,
            0,
            "new.txt",
        ));
        buf.extend(v2(20 | 1 << 48, 5, 200, 0x2000, 0x10, "Renamed"));
        assert_eq!(apply_journal_buffer(&mut ix, &buf).unwrap(), 2);
        assert_eq!(
            ix.journal(),
            JournalPos {
                id: 7,
                next_usn: 250
            }
        );
        let new = ix.slot_of(30 | 1 << 48).unwrap();
        assert_eq!(ix.path_wtf8(new).unwrap(), br"C:\Renamed\new.txt");
    }

    /// It once waited for its own lock here, for ever, and everyone who asked
    /// the index with it.
    #[test]
    fn catching_up_with_changes_ends() {
        let ix = Builder::new(r"C:\").finish(JournalPos { id: 7, next_usn: 0 });
        let index: Shared = Arc::new(RwLock::new(ix));
        let (done, wait) = crossbeam_channel::bounded(1);
        let shared = Arc::clone(&index);
        std::thread::spawn(move || {
            let mut catching_up = CatchUp::new(64);
            let mut told = vec![catching_up.reached(&shared, 0)];
            for usn in [0, 32, 64] {
                let bytes = made_and_deleted(usn);
                let changes = apply_batch(&shared, &bytes, |_| None, |_| None).unwrap();
                assert!(changes > 0);
                told.push(catching_up.reached(&shared, changes));
            }
            let _ = done.send(told);
        });
        let told = wait.recv_timeout(std::time::Duration::from_secs(20));
        let told = told.expect("it waits for itself");
        assert_eq!(told[..2], [None, None]);
        assert!(told[2].is_some_and(|changes| changes > 0));
        assert_eq!(told[3], None);
        assert!(index.try_write().is_ok());
    }

    /// One journal result: 16 new files, each with its deletion.
    fn made_and_deleted(usn: i64) -> Vec<u8> {
        let mut buf = (usn + 32).to_le_bytes().to_vec();
        for i in 0..16 {
            // NTFS uses a record again, with the next sequence number.
            let frn = (usn as u64 / 32 % 60_000 + 1) << 48 | (30_000 + i);
            let name = format!("temporary-{usn}-{i}.txt");
            buf.extend(v2(frn, 5 | 5 << 48, usn, 0x100, 0, &name));
            buf.extend(v2(frn, 5 | 5 << 48, usn, 0x8000_0200, 0, &name));
        }
        buf
    }

    #[test]
    fn deleted_files_are_freed_while_following() {
        let mut b = Builder::new(r"C:\");
        for r in 0..2_000u64 {
            let name = format!("file-{r}.txt");
            b.add(1 << 48 | (100 + r), 5, 0, name.encode_utf16())
                .unwrap();
        }
        let mut ix = b.finish(JournalPos { id: 7, next_usn: 0 });
        ix.set_file_sizes(|_| Some(10));
        let first = ix.memory_bytes();
        let index: Shared = Arc::new(RwLock::new(ix));
        // Written and closed: a recent change, with a new size.
        let mut buf = 32i64.to_le_bytes().to_vec();
        buf.extend(v2(1 << 48 | 100, 5, 0, 0x8000_0002, 0, "file-0.txt"));
        assert_eq!(
            apply_batch(&index, &buf, |_| Some((50, 0)), |_| None).unwrap(),
            1
        );
        let mut most = 0;
        for batch in 1..=10_000 {
            apply_batch(&index, &made_and_deleted(batch * 32), |_| None, |_| None).unwrap();
            most = most.max(read(&index).slot_count());
        }
        // 160,000 files came and went.
        assert!(most < 15_000, "{most} slots");
        let ix = read(&index);
        assert_eq!(ix.len(), 2_000);
        // Up to 10,000 dead ones stay, and the table of 30,016 record numbers.
        assert!(ix.memory_bytes() < first + 1_500_000);
        assert_eq!(ix.size(ix.root_slot()), Some(1_999 * 10 + 50));
        let recent: Vec<_> = ix.recent().map(|(s, _)| ix.name(s).unwrap()).collect();
        assert_eq!(recent, [b"file-0.txt"]);
        assert_eq!(ix.journal().next_usn, 10_001 * 32);
    }

    #[test]
    fn a_file_that_loses_the_indexed_link_shows_another() {
        const LINK: u32 = 0x1_0000;
        const CLOSE: u32 = 0x8000_0000;
        let (a, b, file) = (1 << 48 | 20, 1 << 48 | 21, 3 << 48 | 30);
        let start = || -> Shared {
            let mut ix = Builder::new(r"C:\");
            ix.add(a, 5, 0x10, "A".encode_utf16()).unwrap();
            ix.add(b, 5, 0x10, "B".encode_utf16()).unwrap();
            ix.add(file, a, 0, "one.txt".encode_utf16()).unwrap();
            let mut ix = ix.finish(JournalPos::default());
            ix.set_file_sizes(|_| Some(10));
            Arc::new(RwLock::new(ix))
        };
        // One journal record; `now` is what the file system answers.
        let apply = |index: &Shared, reason, parent, name: &str, now: Option<Vec<u8>>| {
            let mut buf = 9i64.to_le_bytes().to_vec();
            buf.extend(v2(file, parent, 1, reason, 0, name));
            let name_of = |frn| {
                assert_eq!(frn, file);
                now.clone()
            };
            apply_batch(index, &buf, |_| None, name_of).unwrap()
        };
        let answer = |frn, parent, name: &str| {
            let mut buf = 31u64.to_le_bytes().to_vec();
            buf.extend(v2(frn, parent, 1, 0, 0, name));
            Some(buf)
        };
        let found = |index: &Shared| -> Vec<String> {
            let ix = read(index);
            let files = ix.slots().filter(|&s| !ix.is_dir(s));
            files
                .map(|s| String::from_utf8(ix.path_wtf8(s).unwrap()).unwrap())
                .collect()
        };
        let total = |index: &Shared, folder| {
            let ix = read(index);
            ix.size(ix.slot_of(folder).unwrap()).unwrap()
        };

        // A second link, B\two.txt: the name in the index is as good.
        let index = start();
        let one = || answer(file, a, "one.txt");
        assert_eq!(apply(&index, LINK, b, "two.txt", one()), 0);
        assert_eq!(found(&index), [r"C:\A\one.txt"]);
        // The first one is deleted. Whichever link the record names, the file
        // shows with the one it has left, and counts there.
        for (parent, name) in [(a, "one.txt"), (b, "two.txt")] {
            let index = start();
            let two = answer(file, b, "two.txt");
            assert_eq!(apply(&index, LINK | CLOSE, parent, name, two), 1);
            assert_eq!(found(&index), [r"C:\B\two.txt"]);
            assert_eq!((total(&index, a), total(&index, b)), (0, 10));
        }
        // Linked and renamed while it was open.
        let renamed = answer(file, a, "new.txt");
        apply(&index, 0x2000 | LINK, a, "new.txt", renamed);
        assert_eq!(found(&index), [r"C:\A\new.txt"]);
        // Gone by the time of asking (the next file answers): deleted next.
        for gone in [None, answer(1 << 48 | 31, b, "other.txt")] {
            assert_eq!(apply(&index, LINK, a, "new.txt", gone), 0);
            assert_eq!(found(&index), [r"C:\A\new.txt"]);
        }
        apply(&index, 0x200 | LINK | CLOSE, a, "new.txt", None);
        assert_eq!(found(&index), [""; 0]);
        assert_eq!(total(&index, a), 0);
    }

    #[test]
    fn old_names_are_freed_too() {
        let mut b = Builder::new(r"C:\");
        b.add(1 << 48 | 100, 5, 0, "a".encode_utf16()).unwrap();
        let index: Shared = Arc::new(RwLock::new(b.finish(JournalPos::default())));
        for i in 0..20_000i64 {
            let mut buf = i.to_le_bytes().to_vec();
            let name = format!("{i}-{}", "n".repeat(200));
            buf.extend(v2(1 << 48 | 100, 5, i, 0x2000, 0, &name));
            apply_batch(&index, &buf, |_| None, |_| None).unwrap();
        }
        let ix = read(&index);
        assert!(ix.memory_bytes() < 2 << 20, "{} bytes", ix.memory_bytes());
        assert_eq!(ix.len(), 1);
    }

    #[test]
    fn a_compacted_copy_keeps_what_waits_for_sizes() {
        let mut ix = Builder::new(r"C:\").finish(JournalPos::default());
        ix.set_file_sizes(|_| None);
        let mut buf = 0i64.to_le_bytes().to_vec();
        buf.extend(v2(1 << 48 | 100, 5, 9, 0x8000_0100, 0, "new.txt"));
        apply_journal_buffer(&mut ix, &buf).unwrap();
        let mut copy = ix.compacted().unwrap();
        assert_eq!(copy.recent().count(), 1);
        assert_eq!(copy.take_resized(), [1 << 48 | 100]);
    }

    #[test]
    fn a_damaged_buffer_keeps_the_position() {
        let mut ix = Builder::new(r"C:\").finish(JournalPos {
            id: 7,
            next_usn: 100,
        });
        let mut buf = 250i64.to_le_bytes().to_vec();
        buf.extend([1, 2, 3]);
        assert!(apply_journal_buffer(&mut ix, &buf).is_err());
        assert_eq!(ix.journal().next_usn, 100);
        assert!(apply_journal_buffer(&mut ix, &[0; 4]).is_err());
    }

    /// Reads the system drive and follows it: opt-in, like
    /// `mft::tests::reads_the_system_drive`.
    #[test]
    #[cfg(windows)]
    #[ignore = "reads the whole system drive"]
    fn follows_a_new_file_and_stops_on_drop() {
        let dir = std::env::temp_dir().join(format!("crowbar-journal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = format!("{}\\", &dir.to_str().unwrap()[..2]);
        let ix = match crate::read_volume(&root, crate::DEFAULT_BUFFER) {
            Ok(ix) => ix,
            Err(e) => {
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
                return;
            }
        };
        let follower = follow(ix, || {}).unwrap();
        let file = dir.join("followed.txt");
        std::fs::write(&file, b"x").unwrap();
        let frn = crate::file_reference(&file).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while read(follower.index()).slot_of(frn).is_none() {
            assert!(std::time::Instant::now() < deadline, "not seen");
            let _ = follower.events().recv_timeout(Duration::from_millis(100));
        }
        let slot = read(follower.index()).slot_of(frn).unwrap();
        assert_eq!(read(follower.index()).path(slot), Some(file.clone()));
        let events = follower.events().clone();
        drop(follower);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match events.recv_deadline(deadline) {
                Ok(FollowEvent::Stopped(e)) => panic!("stop is not an error: {e}"),
                Ok(_) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                Err(e) => panic!("follower thread did not exit: {e}"),
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
