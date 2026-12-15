//! Watching one folder for changes, on a background thread.
//!
//! The watcher only says *that* the folder changed, not what changed: a UI
//! re-lists the folder instead of patching its entries (cheap with the fast
//! listers, and always correct, even after a buffer overflow).
//!
//! On Windows it uses overlapped `ReadDirectoryChangesW` (names, sizes, write
//! times, attributes; not subfolders), on Linux inotify (the same, through
//! one watch on the folder). Elsewhere watching is not supported: the watcher
//! reports [`WatchEvent::Stopped`] at once and the folder still works without
//! live updates.

use crossbeam_channel::{Receiver, Sender};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

#[derive(Debug)]
pub enum WatchEvent {
    /// The watcher is armed: changes from now on are reported.
    Started,
    /// Something in the folder changed (or so much changed that the details
    /// were lost). Several changes may arrive as one event.
    Changed,
    /// Watching ended for good: the folder could not be watched (missing,
    /// access denied, a network share that does not support it) or went away.
    /// Always the last event.
    Stopped(io::Error),
}

type Notify = Arc<dyn Fn() + Send + Sync>;

/// A folder being watched. Dropping it stops the watcher thread without
/// waiting for it.
pub struct Watcher {
    events: Receiver<WatchEvent>,
    armed: Arc<OnceLock<Instant>>,
    #[cfg(any(windows, target_os = "linux"))]
    stop: Arc<imp::Event>,
}

impl Watcher {
    /// The events, read with `try_recv`/`try_iter` after `notify` woke the UI.
    pub fn events(&self) -> &Receiver<WatchEvent> {
        &self.events
    }

    /// When the watcher was armed (stamped on its thread before [`WatchEvent::Started`]
    /// is sent). A listing that finished before this may have missed a change.
    pub fn armed_at(&self) -> Option<Instant> {
        self.armed.get().copied()
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        #[cfg(any(windows, target_os = "linux"))]
        self.stop.set();
    }
}

/// Starts watching `dir`. Opening the folder happens on the watcher thread
/// (it can be slow on a network share), so this returns at once; failures
/// arrive as [`WatchEvent::Stopped`]. `notify` runs after each event is sent.
///
/// Errors only if the thread or its stop event cannot be created.
pub fn watch_folder(
    dir: PathBuf,
    notify: impl Fn() + Send + Sync + 'static,
) -> io::Result<Watcher> {
    let (tx, rx) = crossbeam_channel::unbounded();
    let notify: Notify = Arc::new(notify);
    let armed = Arc::new(OnceLock::new());
    #[cfg(any(windows, target_os = "linux"))]
    {
        let stop = Arc::new(imp::Event::new()?);
        let (thread_stop, thread_armed) = (Arc::clone(&stop), Arc::clone(&armed));
        std::thread::Builder::new()
            .name("crowbar-watch".into())
            .spawn(move || {
                let send = |event| send(&tx, &notify, event);
                if let Err(e) = imp::run(&dir, &thread_stop, &thread_armed, &send) {
                    send(WatchEvent::Stopped(e));
                }
            })?;
        Ok(Watcher {
            events: rx,
            armed,
            stop,
        })
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = dir;
        send(
            &tx,
            &notify,
            WatchEvent::Stopped(io::Error::new(
                io::ErrorKind::Unsupported,
                "folder watching needs Windows",
            )),
        );
        Ok(Watcher { events: rx, armed })
    }
}

/// Sends `event`; false once the `Watcher` (and its receiver) is gone.
fn send(tx: &Sender<WatchEvent>, notify: &Notify, event: WatchEvent) -> bool {
    let sent = tx.send(event).is_ok();
    if sent {
        notify();
    }
    sent
}

#[cfg(windows)]
mod imp {
    use super::WatchEvent;
    use crate::win;
    use std::io;
    use std::path::Path;
    use std::sync::OnceLock;
    use std::time::Instant;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_NOTIFY_ENUM_DIR, HANDLE, WAIT_EVENT, WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_ATTRIBUTES,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    /// What counts as a change: everything the details view shows.
    const FILTER: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE(
        FILE_NOTIFY_CHANGE_FILE_NAME.0
            | FILE_NOTIFY_CHANGE_DIR_NAME.0
            | FILE_NOTIFY_CHANGE_SIZE.0
            | FILE_NOTIFY_CHANGE_LAST_WRITE.0
            | FILE_NOTIFY_CHANGE_ATTRIBUTES.0,
    );

    /// Bytes of change records per request. 64 KB is the most a network share
    /// accepts; the records are never read (only "something changed" is).
    const BUFFER: usize = 64 * 1024;

    /// An owned handle, closed on drop.
    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle came from a successful Create* call and is
            // closed exactly once, here.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// A manual-reset Win32 event, shared between threads.
    pub struct Event(Owned);

    // SAFETY: an event handle is a kernel object reference; SetEvent, ResetEvent
    // and waits on it are thread-safe, and it is closed only once, on drop.
    unsafe impl Send for Event {}
    // SAFETY: as above; `&Event` only allows those thread-safe calls.
    unsafe impl Sync for Event {}

    impl Event {
        pub fn new() -> io::Result<Self> {
            // SAFETY: no security attributes and no name; the handle is owned.
            let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }?;
            Ok(Self(Owned(handle)))
        }

        pub fn set(&self) {
            // SAFETY: the handle is a live event (closed only on drop).
            let _ = unsafe { SetEvent(self.0 .0) };
        }

        fn reset(&self) -> io::Result<()> {
            // SAFETY: the handle is a live event (closed only on drop).
            unsafe { ResetEvent(self.0 .0) }?;
            Ok(())
        }
    }

    /// Watches until `stop` is set (`Ok`) or watching fails (`Err`).
    pub fn run(
        dir: &Path,
        stop: &Event,
        armed: &OnceLock<Instant>,
        send: &dyn Fn(WatchEvent) -> bool,
    ) -> io::Result<()> {
        let mut path = win::verbatim_path(dir)?;
        path.push(0);
        // SAFETY: `path` is NUL-terminated and outlives the call; no security
        // attributes or template handle are passed.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            )
        }?;
        let dir = Owned(handle);
        let done = Event::new()?;
        // u32 elements: change records must be DWORD-aligned.
        let mut buf = vec![0u32; BUFFER / 4];
        // Stamp and announce the first time a request is in place.
        let mut on_armed = || armed.set(Instant::now()).is_err() || send(WatchEvent::Started);
        loop {
            done.reset()?;
            match wait_once(&dir, &done, stop, &mut buf, &mut on_armed)? {
                Wake::Stop => return Ok(()),
                Wake::Changed => {
                    if !send(WatchEvent::Changed) {
                        return Ok(());
                    }
                }
            }
        }
    }

    enum Wake {
        Stop,
        Changed,
    }

    /// Issues one change request, calls `on_armed` (false means stop), and
    /// waits for the request to complete or for `stop`. The request never
    /// outlives this call: on stop it is cancelled and its completion awaited
    /// before returning, so `buf` and the OVERLAPPED stay valid for as long as
    /// the kernel may write to them.
    fn wait_once(
        dir: &Owned,
        done: &Event,
        stop: &Event,
        buf: &mut [u32],
        on_armed: &mut dyn FnMut() -> bool,
    ) -> io::Result<Wake> {
        let mut overlapped = OVERLAPPED {
            hEvent: done.0 .0,
            ..Default::default()
        };
        let len = u32::try_from(std::mem::size_of_val(buf)).unwrap_or(u32::MAX);
        // SAFETY: `dir` was opened with FILE_LIST_DIRECTORY and
        // FILE_FLAG_OVERLAPPED. `buf` (DWORD-aligned, `len` bytes) and
        // `overlapped` live until the request has completed: every path below
        // either sees it complete or cancels it and waits for completion.
        unsafe {
            ReadDirectoryChangesW(
                dir.0,
                buf.as_mut_ptr().cast(),
                len,
                false,
                FILTER,
                None,
                Some(&mut overlapped),
                None,
            )
        }?;
        if !on_armed() {
            stop.set();
        }
        // SAFETY: both handles are live events owned by the caller.
        let woke: WAIT_EVENT =
            unsafe { WaitForMultipleObjects(&[done.0 .0, stop.0 .0], false, INFINITE) };
        if woke == WAIT_OBJECT_0 {
            let mut bytes = 0u32;
            // SAFETY: the request completed (its event is set); this only reads
            // its status from `overlapped`.
            let result = unsafe { GetOverlappedResult(dir.0, &overlapped, &mut bytes, false) };
            return match result {
                // Zero bytes means the records overflowed: still a change.
                Ok(()) => Ok(Wake::Changed),
                Err(e) if e.code() == ERROR_NOTIFY_ENUM_DIR.to_hresult() => Ok(Wake::Changed),
                Err(e) => Err(e.into()),
            };
        }
        // Stop (or a failed wait): cancel the request and wait until the
        // kernel is done with `buf` and `overlapped`.
        let mut bytes = 0u32;
        // SAFETY: cancels only this request on our own handle, then blocks
        // until it has completed (cancelled or not).
        unsafe {
            let _ = CancelIoEx(dir.0, Some(&overlapped));
            let _ = GetOverlappedResult(dir.0, &overlapped, &mut bytes, true);
        }
        if woke == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            Ok(Wake::Stop)
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// inotify: one watch on the folder, woken by an eventfd to stop.
#[cfg(target_os = "linux")]
mod imp {
    use super::WatchEvent;
    use std::ffi::CString;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::OnceLock;
    use std::time::Instant;

    /// What counts as a change: everything the details view shows.
    const MASK: u32 = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_ONLYDIR;

    /// The folder itself is gone (deleted, moved, unmounted).
    const GONE: u32 =
        libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED | libc::IN_UNMOUNT;

    /// An eventfd: `set` from any thread wakes the watcher thread.
    pub struct Event(OwnedFd);

    impl Event {
        pub fn new() -> io::Result<Self> {
            // SAFETY: no pointers; a new descriptor or -1.
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            Ok(Self(owned(fd)?))
        }

        pub fn set(&self) {
            let one = 1u64.to_ne_bytes();
            // SAFETY: the descriptor is live; writes 8 bytes from a local buffer.
            let _ = unsafe { libc::write(self.0.as_raw_fd(), one.as_ptr().cast(), one.len()) };
        }
    }

    fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh descriptor this code owns from now on.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Watches until `stop` is set (`Ok`) or watching fails (`Err`).
    pub fn run(
        dir: &Path,
        stop: &Event,
        armed: &OnceLock<Instant>,
        send: &dyn Fn(WatchEvent) -> bool,
    ) -> io::Result<()> {
        // SAFETY: no pointers; a new descriptor or -1.
        let inotify = owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) })?;
        let path = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL in the path"))?;
        // SAFETY: the descriptor is live and the path NUL-terminated.
        let wd = unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), path.as_ptr(), MASK) };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = armed.set(Instant::now());
        if !send(WatchEvent::Started) {
            return Ok(());
        }
        // Event records are read in bulk and only scanned for the folder going away.
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: inotify.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop.0.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two live descriptors in a local array of the given length.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
            if ready < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if fds[1].revents != 0 {
                return Ok(());
            }
            let mut changed = false;
            loop {
                // SAFETY: the descriptor is live; reads at most the buffer's length into it.
                let read = unsafe {
                    libc::read(
                        inotify.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if read < 0 {
                    let e = io::Error::last_os_error();
                    match e.kind() {
                        io::ErrorKind::WouldBlock => break,
                        io::ErrorKind::Interrupted => continue,
                        _ => return Err(e),
                    }
                }
                let read = read as usize;
                if read == 0 {
                    break;
                }
                if gone(&buffer[..read]) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "the folder went away",
                    ));
                }
                changed = true;
            }
            if changed && !send(WatchEvent::Changed) {
                return Ok(());
            }
        }
    }

    /// Whether any record says the watched folder itself went away.
    fn gone(mut records: &[u8]) -> bool {
        const HEAD: usize = std::mem::size_of::<libc::inotify_event>();
        while records.len() >= HEAD {
            // The mask is the second u32 field; len (of the name) the fourth.
            let field = |at: usize| {
                u32::from_ne_bytes([
                    records[at],
                    records[at + 1],
                    records[at + 2],
                    records[at + 3],
                ])
            };
            if field(4) & GONE != 0 {
                return true;
            }
            let next = HEAD + field(12) as usize;
            records = records.get(next..).unwrap_or(&[]);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(windows, target_os = "linux"))]
    use crossbeam_channel::RecvTimeoutError;
    #[cfg(any(windows, target_os = "linux"))]
    use std::fs;
    use std::time::Duration;

    #[cfg(any(windows, target_os = "linux"))]
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-watch-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The next event within `timeout`, or `None`.
    fn next(rx: &Receiver<WatchEvent>, timeout: Duration) -> Option<WatchEvent> {
        rx.recv_timeout(timeout).ok()
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn reports_changes_then_stops_on_drop() {
        let dir = scratch("changes");
        let watcher = watch_folder(dir.clone(), || {}).unwrap();
        let rx = watcher.events().clone();
        assert!(matches!(
            next(&rx, Duration::from_secs(5)),
            Some(WatchEvent::Started)
        ));
        assert!(watcher.armed_at().is_some());

        fs::write(dir.join("new.txt"), b"x").unwrap();
        assert!(matches!(
            next(&rx, Duration::from_secs(1)),
            Some(WatchEvent::Changed)
        ));
        // Drain the rest of that burst, then a rename is seen too.
        while next(&rx, Duration::from_millis(100)).is_some() {}
        fs::rename(dir.join("new.txt"), dir.join("renamed.txt")).unwrap();
        assert!(matches!(
            next(&rx, Duration::from_secs(1)),
            Some(WatchEvent::Changed)
        ));

        // Dropping the watcher ends its thread: the channel disconnects.
        drop(watcher);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match rx.recv_deadline(deadline) {
                Ok(WatchEvent::Stopped(e)) => panic!("stop is not an error: {e}"),
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("watcher thread did not exit"),
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_deleted_while_watched_stops_it() {
        let dir = scratch("gone");
        let watcher = watch_folder(dir.clone(), || {}).unwrap();
        let rx = watcher.events().clone();
        assert!(matches!(
            next(&rx, Duration::from_secs(5)),
            Some(WatchEvent::Started)
        ));
        fs::remove_dir_all(&dir).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match rx.recv_deadline(deadline) {
                Ok(WatchEvent::Stopped(_)) => break,
                Ok(_) => {}
                Err(e) => panic!("no Stopped: {e:?}"),
            }
        }
    }

    #[test]
    fn a_missing_folder_stops_with_an_error() {
        let dir = std::env::temp_dir().join("crowbar-watch-does-not-exist-3b");
        let watcher = watch_folder(dir, || {}).unwrap();
        match next(watcher.events(), Duration::from_secs(5)) {
            Some(WatchEvent::Stopped(_)) => {}
            other => panic!("expected Stopped, got {other:?}"),
        }
    }
}
