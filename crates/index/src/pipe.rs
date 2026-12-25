//! The named pipe between the app and the index helper, locked to one user.
//!
//! - The name carries the user's SID: `\\.\pipe\crowbar-index-S-1-5-21-…`.
//! - The pipe's DACL lets that user read and write (not create instances, so
//!   they cannot stand in for the helper), the helper's own account do
//!   everything, and nobody else connect. Remote clients are refused.
//! - The first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`: if
//!   another program took the name first, the helper fails to start instead of
//!   sharing it.
//! - After the first request the helper checks the client's account again
//!   ([`Pipe::client_sid`]).
//! - The client opens the pipe at identification level (the helper can read
//!   who it is, not act as it) and refuses a pipe not owned by SYSTEM,
//!   Administrators or itself: a non-admin squatter can be none of those.
//!
//! Handles are overlapped, so one thread can read requests while another
//! writes results on the same connection.

use crate::win::{win_err, Event, Owned};
use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    LocalFree, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
    HLOCAL, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, RevertToSelf, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_DATA, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, ImpersonateNamedPipeClient,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken, WaitForMultipleObjects,
    INFINITE,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// What a client may do: read, write data, read attributes and the owner.
/// Not `FILE_CREATE_PIPE_INSTANCE`.
const CLIENT_ACCESS: u32 = FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0;
/// One for each client, the one being refused, and the next to come in on:
/// making one more fails, which would end the helper.
const MAX_INSTANCES: u32 = crate::remote::MAX_CLIENTS as u32 + 2;
const BUFFER: u32 = 64 * 1024;
const SYSTEM_SID: &str = "S-1-5-18";
const ADMINS_SID: &str = "S-1-5-32-544";

/// The helper's pipe for the user with string SID `user_sid`.
pub fn pipe_name(user_sid: &str) -> String {
    format!(r"\\.\pipe\crowbar-index-{user_sid}")
}

/// The string SID of the account this process runs as.
pub fn current_user_sid() -> io::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle needs no closing; `token` receives an owned
    // handle on success.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(win_err)?;
    token_user_sid(&Owned(token))
}

/// Whether `sid` looks like a string SID (`S-1-5-21-…`): digits and dashes
/// only, so it cannot inject anything into a security descriptor string.
pub fn is_sid(sid: &str) -> bool {
    let Some(rest) = sid.strip_prefix("S-1-") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// The pipe's security descriptor: the server's own account and SYSTEM get
/// full access, `client` reads and writes, nobody else gets in.
pub fn security_descriptor(own: &str, client: &str) -> io::Result<String> {
    if !is_sid(own) || !is_sid(client) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a SID: {own:?} / {client:?}"),
        ));
    }
    Ok(format!(
        "D:P(A;;GA;;;SY)(A;;GA;;;{own})(A;;{CLIENT_ACCESS:#x};;;{client})"
    ))
}

/// One end of a connection. `&Pipe` implements `Read` and `Write`; a read and
/// a write may run at the same time from two threads.
pub struct Pipe {
    handle: Owned,
    /// Set by [`Pipe::cancel`]: every read and write fails from then on.
    cancelled: AtomicBool,
}

// SAFETY: the handle is a kernel object reference; every operation on it uses
// its own OVERLAPPED and event, so concurrent calls from several threads are
// fine, and it is closed only once, on drop.
unsafe impl Send for Pipe {}
// SAFETY: as above.
unsafe impl Sync for Pipe {}

impl Pipe {
    fn new(handle: HANDLE) -> Self {
        Self {
            handle: Owned(handle),
            cancelled: AtomicBool::new(false),
        }
    }

    fn io(&self, read: Option<&mut [u8]>, write: Option<&[u8]>) -> io::Result<usize> {
        let aborted = || io::Error::from_raw_os_error(995); // ERROR_OPERATION_ABORTED
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(aborted());
        }
        let event = Event::new()?;
        let mut ov = OVERLAPPED {
            hEvent: event.handle(),
            ..Default::default()
        };
        let started = match (read, write) {
            // SAFETY: the buffer and `ov` outlive the I/O: GetOverlappedResult
            // below waits for it to finish before either is dropped.
            (Some(buf), _) => unsafe { ReadFile(self.handle.0, Some(buf), None, Some(&mut ov)) },
            // SAFETY: as above.
            (None, Some(buf)) => unsafe {
                WriteFile(self.handle.0, Some(buf), None, Some(&mut ov))
            },
            (None, None) => return Ok(0),
        };
        if let Err(e) = started {
            if e.code() != ERROR_IO_PENDING.to_hresult() {
                return Err(win_err(e));
            }
            // A cancel that came between the check above and the start missed
            // this I/O: cancel it here.
            if self.cancelled.load(Ordering::SeqCst) {
                // SAFETY: cancels only the I/O described by `ov`; waited for below.
                let _ = unsafe { CancelIoEx(self.handle.0, Some(&ov)) };
            }
        }
        let mut n = 0u32;
        // SAFETY: `ov` describes the I/O started above; waiting keeps the
        // buffer borrowed until it is done.
        unsafe { GetOverlappedResult(self.handle.0, &ov, &mut n, true) }.map_err(win_err)?;
        Ok(n as usize)
    }

    /// Ends every read and write on this connection, now and later (they
    /// fail with "operation aborted"), from any thread.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        // SAFETY: the handle is live; cancelling I/O that is not there is a
        // harmless error.
        let _ = unsafe { CancelIoEx(self.handle.0, None) };
    }

    /// The string SID of the account at the other end. On the server only,
    /// and only after a read: Windows refuses to identify a client before.
    pub fn client_sid(&self) -> io::Result<String> {
        // SAFETY: the handle is a live server end of a pipe.
        unsafe { ImpersonateNamedPipeClient(self.handle.0) }.map_err(win_err)?;
        let _revert = Revert;
        let mut token = HANDLE::default();
        // SAFETY: opens this thread's impersonation token for querying, with
        // the process's own rights; `token` receives an owned handle.
        unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) }
            .map_err(win_err)?;
        token_user_sid(&Owned(token))
    }

    /// The string SID of the pipe's owner (the account that created it).
    fn owner_sid(&self) -> io::Result<String> {
        let mut owner = PSID::default();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the handle is live; on success `owner` points into `sd`,
        // which is freed below after the SID is copied out.
        let err = unsafe {
            GetSecurityInfo(
                self.handle.0,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                None,
                None,
                Some(&mut sd),
            )
        };
        if err.0 != 0 {
            return Err(io::Error::from_raw_os_error(err.0 as i32));
        }
        let sid = sid_string(owner);
        // SAFETY: `sd` was allocated by GetSecurityInfo for the caller to free.
        unsafe { LocalFree(Some(HLOCAL(sd.0))) };
        sid
    }
}

impl Read for &Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize);
        match self.io(Some(&mut buf[..len]), None) {
            // The other end closed the pipe: end of stream.
            Err(e) if e.raw_os_error() == Some(109) => Ok(0),
            r => r,
        }
    }
}

impl Write for &Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize);
        self.io(None, Some(&buf[..len]))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Undoes `ImpersonateNamedPipeClient` when dropped.
struct Revert;

impl Drop for Revert {
    fn drop(&mut self) {
        // SAFETY: no arguments; ends this thread's impersonation.
        if unsafe { RevertToSelf() }.is_err() {
            // Running on as the client would be a security hole.
            std::process::abort();
        }
    }
}

/// The server end: accepts connections one at a time until stopped.
pub struct Server {
    name: Vec<u16>,
    descriptor: Descriptor,
    allowed: String,
    stop: Event,
    /// The next instance, created before a connection is handed out so a
    /// client never finds the name missing. `None` before the first.
    next: std::sync::Mutex<Option<Owned>>,
    first: std::sync::atomic::AtomicBool,
}

// SAFETY: the descriptor is only read after creation; handles are kernel
// object references used behind a mutex or through thread-safe calls.
unsafe impl Send for Server {}
// SAFETY: as above.
unsafe impl Sync for Server {}

impl Server {
    /// A server for pipe `name` that lets the account with SID `allowed` in.
    /// Creates the first instance now, so a name taken by another program is
    /// an error here.
    pub fn new(name: &str, allowed: &str) -> io::Result<Self> {
        let own = current_user_sid()?;
        let descriptor = Descriptor::from_sddl(&security_descriptor(&own, allowed)?)?;
        let server = Self {
            name: name.encode_utf16().chain([0]).collect(),
            descriptor,
            allowed: allowed.to_owned(),
            stop: Event::new()?,
            next: std::sync::Mutex::new(None),
            first: std::sync::atomic::AtomicBool::new(true),
        };
        let first = server.instance()?;
        *server.next.lock().unwrap_or_else(|e| e.into_inner()) = Some(first);
        Ok(server)
    }

    /// The SID clients must have.
    pub fn allowed(&self) -> &str {
        &self.allowed
    }

    fn instance(&self) -> io::Result<Owned> {
        let mut open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if self.first.swap(false, std::sync::atomic::Ordering::Relaxed) {
            open |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0 .0,
            bInheritHandle: false.into(),
        };
        // SAFETY: the name is NUL-terminated; `attributes` and the descriptor
        // it points to outlive the call.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(self.name.as_ptr()),
                open,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                MAX_INSTANCES,
                BUFFER,
                BUFFER,
                0,
                Some(&attributes),
            )
        };
        if handle.is_invalid() {
            let e = io::Error::last_os_error();
            return Err(if e.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(
                    e.kind(),
                    format!("the pipe name is taken by another program ({e})"),
                )
            } else {
                e
            });
        }
        Ok(Owned(handle))
    }

    /// Waits for the next client: `Ok(None)` once [`Self::stop`] is called.
    pub fn accept(&self) -> io::Result<Option<Pipe>> {
        loop {
            if let Some(accepted) = self.accept_one()? {
                return Ok(accepted);
            }
        }
    }

    /// One try: `Ok(None)` when a client connected and left before it could
    /// be accepted (try again), `Ok(Some(None))` when stopped.
    fn accept_one(&self) -> io::Result<Option<Option<Pipe>>> {
        let taken = self.next.lock().unwrap_or_else(|e| e.into_inner()).take();
        let pipe = match taken {
            Some(p) => p,
            None => self.instance()?,
        };
        let event = Event::new()?;
        let mut ov = OVERLAPPED {
            hEvent: event.handle(),
            ..Default::default()
        };
        // SAFETY: `ov` outlives the connect: it is waited for or cancelled and
        // waited for below before returning.
        let started = unsafe { ConnectNamedPipe(pipe.0, Some(&mut ov)) };
        let connected = match started {
            Ok(()) => true,
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => false,
            // The client came and went already. Reset this instance and keep
            // it, so the name never has no instance listening.
            Err(e) if e.code() == ERROR_NO_DATA.to_hresult() => {
                // SAFETY: the handle is a live server end of a pipe.
                unsafe { DisconnectNamedPipe(pipe.0) }.map_err(win_err)?;
                *self.next.lock().unwrap_or_else(|e| e.into_inner()) = Some(pipe);
                return Ok(None);
            }
            Err(e) => return Err(win_err(e)),
        };
        if !connected {
            // SAFETY: both handles are live events.
            let woke = unsafe {
                WaitForMultipleObjects(&[event.handle(), self.stop.handle()], false, INFINITE)
            };
            let mut n = 0u32;
            if woke != WAIT_OBJECT_0 {
                // SAFETY: cancels the connect started above, then waits for it
                // to finish so `ov` can be dropped.
                unsafe {
                    let _ = CancelIoEx(pipe.0, Some(&ov));
                    let _ = GetOverlappedResult(pipe.0, &ov, &mut n, true);
                }
                return Ok(Some(None));
            }
            // SAFETY: the connect has finished (its event is set).
            unsafe { GetOverlappedResult(pipe.0, &ov, &mut n, false) }.map_err(win_err)?;
        }
        *self.next.lock().unwrap_or_else(|e| e.into_inner()) = Some(self.instance()?);
        Ok(Some(Some(Pipe::new(Owned::into_raw(pipe)))))
    }

    /// Makes [`Self::accept`] return `None`, now and from then on.
    pub fn stop(&self) {
        self.stop.set();
    }
}

/// Connects to pipe `name`, waiting up to `timeout` while every instance is
/// busy. Refuses a pipe not owned by SYSTEM, Administrators or this account.
pub fn connect(name: &str, timeout: Duration) -> io::Result<Pipe> {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let deadline = Instant::now() + timeout;
    let pipe = loop {
        // SAFETY: the name is NUL-terminated; no security attributes or
        // template. SQOS limits the server to identifying this client.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                CLIENT_ACCESS,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED
                    | FILE_FLAGS_AND_ATTRIBUTES(
                        SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0,
                    ),
                None,
            )
        };
        match opened {
            Ok(h) => break Pipe::new(h),
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the index helper is busy",
                    ));
                }
                let ms = left.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32;
                // SAFETY: the name is NUL-terminated.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), ms) };
            }
            Err(e) => return Err(win_err(e)),
        }
    };
    let owner = pipe.owner_sid()?;
    if owner != SYSTEM_SID && owner != ADMINS_SID && owner != current_user_sid()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the pipe belongs to {owner}, not the index helper"),
        ));
    }
    Ok(pipe)
}

/// A security descriptor from `ConvertStringSecurityDescriptorToSecurityDescriptorW`,
/// freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the string is NUL-terminated; `sd` receives a LocalAlloc'd
        // descriptor that Drop frees.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(win_err)?;
        Ok(Self(sd))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW
        // and freed once.
        unsafe { LocalFree(Some(HLOCAL(self.0 .0))) };
    }
}

/// The user SID of a token, as a string.
fn token_user_sid(token: &Owned) -> io::Result<String> {
    let mut len = 0u32;
    // SAFETY: a size query: no buffer, `len` receives the size needed. It
    // "fails" with ERROR_INSUFFICIENT_BUFFER, which is expected.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut len) };
    // u64s keep the buffer aligned for TOKEN_USER.
    let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
    // SAFETY: the buffer holds at least `len` bytes and lives across the call.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            len,
            &mut len,
        )
    }
    .map_err(win_err)?;
    // SAFETY: on success the buffer starts with a TOKEN_USER whose SID points
    // into the same buffer, which outlives `sid_string`.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

/// A SID as `S-1-…`. `sid` must point to a valid SID.
pub fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: `sid` is a valid SID from the caller; `text` receives a
    // LocalAlloc'd string, freed below.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(win_err)?;
    // SAFETY: on success `text` is a NUL-terminated wide string.
    let s = unsafe { text.to_string() }.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
    // SAFETY: allocated by ConvertSidToStringSidW for the caller to free.
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{read_frame, write_frame, Request, Response, MAX_REQUEST, MAX_RESPONSE};
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;

    fn test_name() -> String {
        static N: AtomicU32 = AtomicU32::new(0);
        format!(
            r"\\.\pipe\crowbar-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn sids_are_checked_before_going_into_a_descriptor() {
        assert!(is_sid("S-1-5-18"));
        assert!(is_sid("S-1-5-21-1004336348-1177238915-682003330-1001"));
        for bad in [
            "",
            "S-1-",
            "S-1-5-",
            "S-1-5--18",
            "s-1-5-18",
            "S-1-5-18)(A;;GA;;;WD",
            "BA",
        ] {
            assert!(!is_sid(bad), "{bad}");
            assert!(security_descriptor("S-1-5-18", bad).is_err());
        }
        let sd = security_descriptor("S-1-5-18", "S-1-5-21-1-2-3-1001").unwrap();
        assert_eq!(
            sd,
            "D:P(A;;GA;;;SY)(A;;GA;;;S-1-5-18)(A;;0x12008b;;;S-1-5-21-1-2-3-1001)"
        );
        assert!(Descriptor::from_sddl(&sd).is_ok());
    }

    #[test]
    fn a_request_and_its_answer_cross_the_pipe() {
        let me = current_user_sid().unwrap();
        assert!(is_sid(&me), "{me}");
        let name = test_name();
        let server = Arc::new(Server::new(&name, &me).unwrap());
        let s = Arc::clone(&server);
        let handler = std::thread::spawn(move || {
            let pipe = s.accept().unwrap().unwrap();
            let request = Request::decode(&read_frame(&mut &pipe, MAX_REQUEST).unwrap()).unwrap();
            let client = pipe.client_sid().unwrap();
            let answer = Response::Error {
                id: 0,
                message: format!("{request:?} from {client}"),
            };
            write_frame(&mut &pipe, &answer.encode()).unwrap();
        });
        let pipe = connect(&name, Duration::from_secs(5)).unwrap();
        write_frame(&mut &pipe, &Request::Hello { version: 1 }.encode()).unwrap();
        let answer = Response::decode(&read_frame(&mut &pipe, MAX_RESPONSE).unwrap()).unwrap();
        assert_eq!(
            answer,
            Response::Error {
                id: 0,
                message: format!("Hello {{ version: 1 }} from {me}")
            }
        );
        handler.join().unwrap();
        // The server has made its next instance; a second client gets in too.
        let s = Arc::clone(&server);
        let second = std::thread::spawn(move || s.accept().unwrap().is_some());
        let client = connect(&name, Duration::from_secs(5)).unwrap();
        assert!(second.join().unwrap());
        drop(client);
    }

    #[test]
    fn the_name_cannot_be_taken_twice_and_stop_ends_accept() {
        let me = current_user_sid().unwrap();
        let name = test_name();
        let server = Arc::new(Server::new(&name, &me).unwrap());
        let err = Server::new(&name, &me).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        let s = Arc::clone(&server);
        let waiting = std::thread::spawn(move || s.accept().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        server.stop();
        assert!(waiting.join().unwrap());
        assert!(t.elapsed() < Duration::from_secs(1));
        assert!(server.accept().unwrap().is_none());
    }

    #[test]
    fn a_closed_server_end_reads_as_the_end_of_the_stream() {
        let me = current_user_sid().unwrap();
        let name = test_name();
        let server = Arc::new(Server::new(&name, &me).unwrap());
        let s = Arc::clone(&server);
        let handler = std::thread::spawn(move || drop(s.accept().unwrap().unwrap()));
        let pipe = connect(&name, Duration::from_secs(5)).unwrap();
        handler.join().unwrap();
        let mut buf = [0u8; 4];
        assert_eq!((&pipe).read(&mut buf).unwrap(), 0);
        assert!(read_frame(&mut &pipe, MAX_RESPONSE).is_err());
    }

    #[test]
    fn a_client_that_leaves_at_once_does_not_stop_the_server() {
        let me = current_user_sid().unwrap();
        let name = test_name();
        let server = Server::new(&name, &me).unwrap();
        // Connects to the waiting instance and leaves before accept runs.
        drop(connect(&name, Duration::from_secs(5)).unwrap());
        std::thread::scope(|scope| {
            let accepted = scope.spawn(|| server.accept().unwrap().is_some());
            let _stay = connect(&name, Duration::from_secs(5)).unwrap();
            assert!(accepted.join().unwrap());
        });
    }

    #[test]
    fn a_missing_helper_is_not_found() {
        let err = connect(&test_name(), Duration::from_millis(100))
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
    }

    #[test]
    fn cancel_ends_a_blocked_read() {
        let me = current_user_sid().unwrap();
        let name = test_name();
        let server = Arc::new(Server::new(&name, &me).unwrap());
        let s = Arc::clone(&server);
        let accepted = std::thread::spawn(move || s.accept().unwrap().unwrap());
        let _client = connect(&name, Duration::from_secs(5)).unwrap();
        let pipe = Arc::new(accepted.join().unwrap());
        let p = Arc::clone(&pipe);
        let reader = std::thread::spawn(move || read_frame(&mut &*p, MAX_REQUEST).is_err());
        std::thread::sleep(Duration::from_millis(50));
        pipe.cancel();
        assert!(reader.join().unwrap());
        // Sticky: a read started after the cancel fails at once too.
        assert!(read_frame(&mut &*pipe, MAX_REQUEST).is_err());
    }
}
