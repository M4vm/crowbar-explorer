//! Volume handles and other Win32 pieces shared by the MFT reader and the
//! journal follower.

use std::ffi::c_void;
use std::io;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{FSCTL_QUERY_USN_JOURNAL, USN_JOURNAL_DATA_V0};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};
use windows::Win32::System::IO::DeviceIoControl;

/// An owned handle, closed on drop.
pub struct Owned(pub HANDLE);

impl Owned {
    /// Gives up ownership: the caller closes the handle.
    pub fn into_raw(self) -> HANDLE {
        let handle = self.0;
        std::mem::forget(self);
        handle
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful Create* call and is closed
        // exactly once, here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Opens the volume whose root is `root` (`C:\`) as `\\.\C:`. Needs admin.
pub fn open_volume(root: &str, overlapped: bool) -> io::Result<Owned> {
    open_volume_for(root, GENERIC_READ.0, overlapped)
}

/// [`open_volume`] with these access rights; 0 only to ask what it is.
pub fn open_volume_for(root: &str, access: u32, overlapped: bool) -> io::Result<Owned> {
    let letter = match root.as_bytes() {
        [l, b':'] | [l, b':', b'\\'] if l.is_ascii_alphabetic() => *l as char,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a drive root: {root:?}"),
            ))
        }
    };
    let device: Vec<u16> = format!(r"\\.\{letter}:")
        .encode_utf16()
        .chain([0])
        .collect();
    let flags = if overlapped {
        FILE_FLAG_OVERLAPPED
    } else {
        FILE_FLAGS_AND_ATTRIBUTES(0)
    };
    // SAFETY: `device` is NUL-terminated and outlives the call; no security
    // attributes or template handle are passed.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(device.as_ptr()),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    }
    .map_err(win_err)?;
    Ok(Owned(handle))
}

/// The volume's change-journal state. The handle must not be overlapped.
pub fn query_journal(volume: &Owned) -> io::Result<USN_JOURNAL_DATA_V0> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut returned = 0u32;
    // SAFETY: the output pointer and size describe `data`, which lives across
    // the synchronous call; there is no input buffer.
    unsafe {
        DeviceIoControl(
            volume.0,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut data as *mut _ as *mut c_void),
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(win_err)?;
    Ok(data)
}

/// The file reference number of `path` (its MFT record and sequence number),
/// the key [`crate::VolumeIndex::slot_of`] takes. Opens the file without data
/// access and without following links, so a cloud-only file stays online-only.
pub fn file_reference(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    let abs = std::path::absolute(path)?;
    let mut wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
    if !wide.starts_with(&[b'\\' as u16, b'\\' as u16]) {
        wide.splice(0..0, r"\\?\".encode_utf16());
    }
    wide.push(0);
    // SAFETY: `wide` is NUL-terminated and outlives the call; access 0 asks
    // for no data rights; no security attributes or template handle.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(win_err)?;
    let file = Owned(handle);
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is a live handle and `info` is written within its size.
    unsafe { GetFileInformationByHandle(file.0, &mut info) }.map_err(win_err)?;
    Ok((u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow))
}

/// A manual-reset Win32 event, shared between threads.
pub struct Event(pub Owned);

// SAFETY: an event handle is a kernel object reference; SetEvent, ResetEvent and
// waits on it are thread-safe, and it is closed only once, on drop.
unsafe impl Send for Event {}
// SAFETY: as above; `&Event` only allows those thread-safe calls.
unsafe impl Sync for Event {}

impl Event {
    pub fn new() -> io::Result<Self> {
        // SAFETY: no security attributes and no name; the handle is owned.
        let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(win_err)?;
        Ok(Self(Owned(handle)))
    }

    pub fn set(&self) {
        // SAFETY: the handle is a live event (closed only on drop).
        let _ = unsafe { SetEvent(self.0 .0) };
    }

    pub fn reset(&self) -> io::Result<()> {
        // SAFETY: the handle is a live event (closed only on drop).
        unsafe { ResetEvent(self.0 .0) }.map_err(win_err)
    }

    pub fn handle(&self) -> HANDLE {
        self.0 .0
    }
}

/// Views a `u64` buffer as bytes.
pub fn as_bytes(buf: &[u64]) -> &[u8] {
    // SAFETY: u64 has no padding and every byte of it is initialized, so the
    // same memory read as bytes is valid for `size_of_val(buf)` bytes.
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), size_of_val(buf)) }
}

/// A Win32 error as an `io::Error` with its Win32 code, so `kind()` works
/// (`PermissionDenied` without admin rights).
pub fn win_err(e: windows::core::Error) -> io::Error {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((hr & 0xFFFF) as i32)
    } else {
        io::Error::other(e)
    }
}
