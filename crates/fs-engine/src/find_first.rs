//! `FindFirstFileExW` backend.
//!
//! `FindExInfoBasic` skips the 8.3 short name, and `FIND_FIRST_EX_LARGE_FETCH`
//! asks the kernel for a larger buffer, so each syscall returns many entries.
//! Every `Entry` field comes from `WIN32_FIND_DATAW`: no per-file metadata calls.

use crate::{win, Batcher, Entry, Lister, Sink};
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};

/// Lists with `FindFirstFileExW` + `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`.
///
/// Unlike `std`, a directory symlink or junction counts as a directory here
/// (`is_dir` follows `FILE_ATTRIBUTE_DIRECTORY`), which is what Explorer shows.
pub struct FindFirstLister;

impl Lister for FindFirstLister {
    fn name(&self) -> &'static str {
        "FindFirstFileExW"
    }

    fn list(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
        let pattern = win::search_pattern(dir)?;
        let mut data = WIN32_FIND_DATAW::default();
        let Some(handle) = FindHandle::open(&pattern, &mut data)? else {
            return Ok(());
        };
        let mut batcher = Batcher::new(sink);
        loop {
            if let Some(entry) = entry_from(&data) {
                if batcher.push(entry).is_break() {
                    return Ok(());
                }
            }
            if !handle.next(&mut data)? {
                break;
            }
        }
        batcher.finish();
        Ok(())
    }
}

/// An open find handle, closed on drop.
struct FindHandle(HANDLE);

impl FindHandle {
    /// Starts a search and fills `data` with the first match.
    ///
    /// Returns `Ok(None)` when nothing matches, which only happens for an empty
    /// volume root (every other folder has `.` and `..`). A missing folder is
    /// `ERROR_PATH_NOT_FOUND`, which is returned as an error.
    fn open(pattern: &[u16], data: &mut WIN32_FIND_DATAW) -> io::Result<Option<Self>> {
        debug_assert_eq!(pattern.last(), Some(&0), "pattern must be NUL-terminated");
        // SAFETY: `pattern` is NUL-terminated and outlives the call. `data` is a
        // valid, writable WIN32_FIND_DATAW, the struct FindExInfoBasic fills.
        let result = unsafe {
            FindFirstFileExW(
                PCWSTR(pattern.as_ptr()),
                FindExInfoBasic,
                std::ptr::from_mut(data).cast(),
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        match result {
            Ok(handle) => Ok(Some(Self(handle))),
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Fills `data` with the next match. Returns `Ok(false)` when there are no more.
    fn next(&self, data: &mut WIN32_FIND_DATAW) -> io::Result<bool> {
        // SAFETY: `self.0` is an open find handle (closed only in Drop), and
        // `data` is a valid, writable WIN32_FIND_DATAW.
        match unsafe { FindNextFileW(self.0, data) } {
            Ok(()) => Ok(true),
            Err(e) if e.code() == ERROR_NO_MORE_FILES.to_hresult() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for FindHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from a successful FindFirstFileExW and is closed
        // exactly once, here. A failed close leaves nothing to recover.
        let _ = unsafe { FindClose(self.0) };
    }
}

/// Builds an `Entry` from one find result, or `None` for `.` and `..`.
fn entry_from(data: &WIN32_FIND_DATAW) -> Option<Entry> {
    const DOT: u16 = b'.' as u16;
    let len = data
        .cFileName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(data.cFileName.len());
    let name = &data.cFileName[..len];
    if name == [DOT] || name == [DOT, DOT] {
        return None;
    }
    let attrs = data.dwFileAttributes;
    let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    let size = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
    let write = data.ftLastWriteTime;
    let ticks = (u64::from(write.dwHighDateTime) << 32) | u64::from(write.dwLowDateTime);
    Some(Entry {
        name: OsString::from_wide(name),
        is_dir,
        size: if is_dir { 0 } else { size },
        modified: win::filetime_to_system_time(ticks),
        hidden: attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0,
        // dwReserved0 holds the reparse tag when FILE_ATTRIBUTE_REPARSE_POINT is set.
        link: win::is_link(attrs, data.dwReserved0),
        cloud: crate::is_cloud(attrs),
        shown: None,
    })
}
