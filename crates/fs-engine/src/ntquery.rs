//! `NtQueryDirectoryFile` backend.
//!
//! Opens the folder once with `CreateFileW` and asks the kernel to fill a large,
//! reused buffer with `FILE_FULL_DIR_INFORMATION` records, so one syscall returns
//! hundreds or thousands of entries.
//!
//! Why `FileFullDirectoryInformation`: it has every field `Entry` needs, and for a
//! reparse point its `EaSize` field holds the reparse tag, which tells a junction or
//! symlink (`Entry::link`) from a OneDrive placeholder. That costs 4 bytes per record
//! over `FileDirectoryInformation` (68 vs 64 + name), which has no tag (phase 1b used
//! it). `FileIdBothDirectoryInformation` would add a 24-byte 8.3 short name and a file
//! ID we don't use; the index (Phase 4) gets file IDs from the MFT instead.

use crate::{win, Batcher, ControlFlow, Entry, Lister, Sink};
use std::ffi::OsString;
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Wdk::Storage::FileSystem::{
    FileFullDirectoryInformation, NtQueryDirectoryFile, RtlNtStatusToDosErrorNoTeb,
    FILE_FULL_DIR_INFORMATION,
};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, NTSTATUS, STATUS_NO_MORE_FILES, STATUS_NO_SUCH_FILE, STATUS_SUCCESS,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;

/// Lists with `NtQueryDirectoryFile` + `FileFullDirectoryInformation` into a buffer of
/// a chosen size.
///
/// Like [`crate::FindFirstLister`], a directory symlink or junction counts as a
/// directory (`is_dir` follows `FILE_ATTRIBUTE_DIRECTORY`).
pub struct NtQueryLister {
    buffer_size: usize,
    name: String,
}

impl NtQueryLister {
    /// Smallest buffer accepted: comfortably above one record with a 255-character name.
    pub const MIN_BUFFER: usize = 4 * 1024;
    /// Largest buffer accepted: the syscall takes a 32-bit length; kept 8-byte aligned.
    pub const MAX_BUFFER: usize = 0xFFFF_FFF8;

    /// A lister that asks for up to `buffer_size` bytes of records per syscall.
    /// The size is clamped to `MIN_BUFFER..=u32::MAX` and rounded up to 8 bytes.
    ///
    /// Note: SMB servers usually cap a directory query at 64 KB, so bigger buffers
    /// only help on local volumes.
    pub fn new(buffer_size: usize) -> Self {
        let buffer_size = buffer_size
            .clamp(Self::MIN_BUFFER, Self::MAX_BUFFER)
            .next_multiple_of(8);
        Self {
            buffer_size,
            name: format!("NtQueryDirectoryFile {}", human_size(buffer_size)),
        }
    }

    pub fn buffer_size(&self) -> usize {
        self.buffer_size
    }
}

impl Lister for NtQueryLister {
    fn name(&self) -> &str {
        &self.name
    }

    fn list(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
        let mut path = win::verbatim_path(dir)?;
        path.push(0);
        let handle = DirHandle::open(&path)?;
        let mut buf = AlignedBuf::new(self.buffer_size);
        let mut scratch = Vec::new();
        let mut batcher = Batcher::new(sink);
        let mut first = true;
        while let Some(len) = handle.query(&mut buf, first)? {
            first = false;
            let flow = parse_records(buf.bytes(len), &mut scratch, |e| batcher.push(e))?;
            if flow.is_break() {
                return Ok(());
            }
        }
        batcher.finish();
        Ok(())
    }
}

fn human_size(bytes: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = 1024 * KB;
    if bytes.is_multiple_of(MB) {
        format!("{} MB", bytes / MB)
    } else if bytes.is_multiple_of(KB) {
        format!("{} KB", bytes / KB)
    } else {
        format!("{bytes} B")
    }
}

/// A byte buffer with 8-byte alignment, which `NtQueryDirectoryFile` requires.
struct AlignedBuf(Vec<u64>);

impl AlignedBuf {
    fn new(bytes: usize) -> Self {
        Self(vec![0; bytes.div_ceil(8)])
    }

    fn len_bytes(&self) -> usize {
        self.0.len() * 8
    }

    fn as_mut_ptr(&mut self) -> *mut core::ffi::c_void {
        self.0.as_mut_ptr().cast()
    }

    /// The first `len` bytes (clamped to the buffer size).
    fn bytes(&self, len: usize) -> &[u8] {
        let len = len.min(self.len_bytes());
        // SAFETY: the Vec<u64> owns at least `len` initialised bytes, u8 has no
        // alignment requirement, and the slice borrows `self` so it cannot outlive it.
        unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), len) }
    }
}

/// A directory opened for listing, closed on drop.
struct DirHandle(HANDLE);

impl DirHandle {
    /// Opens `path` (NUL-terminated UTF-16) for `FILE_LIST_DIRECTORY`.
    ///
    /// No `FILE_FLAG_OVERLAPPED`, so the handle is synchronous and every query
    /// completes before it returns. Without `FILE_FLAG_OPEN_REPARSE_POINT`, a
    /// symlinked folder is followed and its target is listed.
    fn open(path: &[u16]) -> io::Result<Self> {
        debug_assert_eq!(path.last(), Some(&0), "path must be NUL-terminated");
        // SAFETY: `path` is NUL-terminated and outlives the call; no security
        // attributes or template handle are passed.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }?;
        Ok(Self(handle))
    }

    /// Fills `buf` with the next records. Returns the number of bytes written,
    /// or `None` once the listing is complete.
    fn query(&self, buf: &mut AlignedBuf, first: bool) -> io::Result<Option<usize>> {
        let mut iosb = IO_STATUS_BLOCK::default();
        // `new` caps the size at MAX_BUFFER, so this never fails in practice.
        let len = u32::try_from(buf.len_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "buffer over 4 GB"))?;
        // SAFETY: the handle is open for FILE_LIST_DIRECTORY and synchronous, so
        // the call finishes before it returns and nothing writes to `iosb` or
        // `buf` afterwards. `buf` is 8-byte aligned and writable for `len` bytes.
        // No event, APC or file-name filter is passed.
        let status = unsafe {
            NtQueryDirectoryFile(
                self.0,
                None,
                None,
                None,
                &mut iosb,
                buf.as_mut_ptr(),
                len,
                FileFullDirectoryInformation,
                0, // ReturnSingleEntry: no
                None,
                0, // RestartScan: no, a fresh handle starts at the beginning
            )
        };
        // An empty volume root (no `.` and `..`) reports NO_SUCH_FILE on the first call.
        if status == STATUS_NO_MORE_FILES || (first && status == STATUS_NO_SUCH_FILE) {
            return Ok(None);
        }
        if status != STATUS_SUCCESS {
            return Err(nt_error(status));
        }
        Ok(Some(iosb.Information))
    }
}

impl Drop for DirHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from a successful CreateFileW and is closed exactly
        // once, here. A failed close leaves nothing to recover.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Turns an NTSTATUS into an `io::Error` with the matching Win32 code, so
/// `ErrorKind` (NotFound, PermissionDenied, ...) works as usual.
fn nt_error(status: NTSTATUS) -> io::Error {
    // SAFETY: a pure table lookup on a value; it touches no memory we own.
    let code = unsafe { RtlNtStatusToDosErrorNoTeb(status) };
    io::Error::from_raw_os_error(code as i32)
}

type Info = FILE_FULL_DIR_INFORMATION;
const NEXT_ENTRY: usize = offset_of!(Info, NextEntryOffset);
const LAST_WRITE: usize = offset_of!(Info, LastWriteTime);
const END_OF_FILE: usize = offset_of!(Info, EndOfFile);
const ATTRIBUTES: usize = offset_of!(Info, FileAttributes);
const NAME_LENGTH: usize = offset_of!(Info, FileNameLength);
const EA_SIZE: usize = offset_of!(Info, EaSize);
const NAME: usize = offset_of!(Info, FileName);

fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn read_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Walks the `FILE_FULL_DIR_INFORMATION` chain in `buf` (only the bytes the
/// kernel wrote) and calls `push` for each entry except `.` and `..`, stopping
/// early if `push` returns `Break`.
///
/// Bounds-checked throughout, with no unsafe: a malformed buffer is an
/// `InvalidData` error, never a read past the end. `scratch` is reused for names.
fn parse_records(
    buf: &[u8],
    scratch: &mut Vec<u16>,
    mut push: impl FnMut(Entry) -> ControlFlow<()>,
) -> io::Result<ControlFlow<()>> {
    const DOT: u16 = b'.' as u16;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "malformed directory record");
    let mut offset = 0usize;
    loop {
        let rec = buf.get(offset..).ok_or_else(bad)?;
        let next = read_u32(rec, NEXT_ENTRY).ok_or_else(bad)? as usize;
        let name_len = read_u32(rec, NAME_LENGTH).ok_or_else(bad)? as usize;
        let name = rec.get(NAME..NAME + name_len).ok_or_else(bad)?;
        scratch.clear();
        scratch.extend(
            name.as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c)),
        );
        if scratch[..] != [DOT] && scratch[..] != [DOT, DOT] {
            let attrs = read_u32(rec, ATTRIBUTES).ok_or_else(bad)?;
            let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            let size = read_u64(rec, END_OF_FILE).ok_or_else(bad)?;
            let write = read_u64(rec, LAST_WRITE).ok_or_else(bad)?;
            // For a reparse point, EaSize holds the reparse tag instead.
            let tag = read_u32(rec, EA_SIZE).ok_or_else(bad)?;
            let flow = push(Entry {
                name: OsString::from_wide(scratch),
                is_dir,
                size: if is_dir { 0 } else { size },
                modified: win::filetime_to_system_time(write),
                hidden: attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0,
                link: win::is_link(attrs, tag),
                cloud: crate::is_cloud(attrs),
                shown: None,
            });
            if flow.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        if next == 0 {
            return Ok(ControlFlow::Continue(()));
        }
        offset = offset.checked_add(next).ok_or_else(bad)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds one record the way the kernel lays it out.
    fn record(name: &str, attrs: u32, size: u64, next: u32) -> Vec<u8> {
        let wide: Vec<u16> = name.encode_utf16().collect();
        let mut r = vec![0u8; NAME + wide.len() * 2];
        r[NEXT_ENTRY..NEXT_ENTRY + 4].copy_from_slice(&next.to_le_bytes());
        r[END_OF_FILE..END_OF_FILE + 8].copy_from_slice(&size.to_le_bytes());
        r[ATTRIBUTES..ATTRIBUTES + 4].copy_from_slice(&attrs.to_le_bytes());
        r[NAME_LENGTH..NAME_LENGTH + 4].copy_from_slice(&(wide.len() as u32 * 2).to_le_bytes());
        for (i, c) in wide.iter().enumerate() {
            r[NAME + 2 * i..NAME + 2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        r.resize(r.len().next_multiple_of(8), 0);
        r
    }

    fn chain(records: &[(&str, u32, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, &(name, attrs, size)) in records.iter().enumerate() {
            let last = i + 1 == records.len();
            let len = record(name, attrs, size, 0).len() as u32;
            out.extend(record(name, attrs, size, if last { 0 } else { len }));
        }
        out
    }

    #[test]
    fn parses_a_chain_and_skips_dots() {
        let buf = chain(&[
            (".", 0x10, 0),
            ("..", 0x10, 0),
            ("a.txt", 0x20, 5),
            ("dir", 0x10, 4096),
        ]);
        let mut got = Vec::new();
        let flow = parse_records(&buf, &mut Vec::new(), |e| {
            got.push(e);
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(flow.is_continue());
        assert_eq!(got.len(), 2);
        assert_eq!(
            (got[0].name.as_os_str(), got[0].size, got[0].is_dir),
            ("a.txt".as_ref(), 5, false)
        );
        // Directories report size 0 even if the record says otherwise.
        assert_eq!(
            (got[1].name.as_os_str(), got[1].size, got[1].is_dir),
            ("dir".as_ref(), 0, true)
        );
    }

    #[test]
    fn reparse_tag_marks_links_and_break_stops() {
        const REPARSE_DIR: u32 = 0x410;
        let mut junction = record("junction", REPARSE_DIR, 0, 0);
        junction[EA_SIZE..EA_SIZE + 4].copy_from_slice(&0xA000_0003u32.to_le_bytes());
        let mut cloud = record("OneDrive", REPARSE_DIR, 0, 0);
        cloud[EA_SIZE..EA_SIZE + 4].copy_from_slice(&0x9000_001Au32.to_le_bytes());
        let first_len = junction.len() as u32;
        junction[NEXT_ENTRY..NEXT_ENTRY + 4].copy_from_slice(&first_len.to_le_bytes());
        let buf = [junction, cloud].concat();

        let mut got = Vec::new();
        let flow = parse_records(&buf, &mut Vec::new(), |e| {
            got.push(e);
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(flow.is_continue());
        assert_eq!(
            got.iter().map(|e| e.link).collect::<Vec<_>>(),
            [true, false]
        );

        // Break after the first entry: the second is never parsed.
        let mut seen = 0;
        let flow = parse_records(&buf, &mut Vec::new(), |_| {
            seen += 1;
            ControlFlow::Break(())
        })
        .unwrap();
        assert!(flow.is_break());
        assert_eq!(seen, 1);
    }

    #[test]
    fn malformed_buffers_are_errors_not_panics() {
        let good = chain(&[("a.txt", 0x20, 1), ("b.txt", 0x20, 2)]);
        let first = record("a.txt", 0x20, 1, 0).len();
        // Truncated inside the 1st header, the 1st name, the 2nd header, the 2nd name.
        // (Trailing padding after the last record is not part of any record.)
        for cut in [10, NAME + 3, first + 10, first + NAME + 3] {
            let err = parse_records(&good[..cut], &mut Vec::new(), |_| ControlFlow::Continue(()))
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "cut at {cut}");
        }
        // NextEntryOffset pointing past the end.
        let bad = record("x", 0x20, 0, 10_000);
        assert!(parse_records(&bad, &mut Vec::new(), |_| ControlFlow::Continue(())).is_err());
    }

    #[test]
    fn buffer_sizes_are_clamped_and_named() {
        assert_eq!(
            NtQueryLister::new(0).buffer_size(),
            NtQueryLister::MIN_BUFFER
        );
        assert_eq!(
            NtQueryLister::new(64 * 1024 + 1).buffer_size(),
            64 * 1024 + 8
        );
        assert_eq!(
            NtQueryLister::new(64 * 1024).name(),
            "NtQueryDirectoryFile 64 KB"
        );
        assert_eq!(
            NtQueryLister::new(1024 * 1024).name(),
            "NtQueryDirectoryFile 1 MB"
        );
    }
}
