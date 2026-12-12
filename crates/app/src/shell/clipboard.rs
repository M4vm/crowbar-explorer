//! Files on the Windows clipboard, the way Explorer reads and writes them:
//! `CF_HDROP` (a list of paths) plus "Preferred DropEffect" (copy or move,
//! which is what tells a paste that the files were cut).
//!
//! Plain Win32 clipboard calls: no disk access, no COM. They run on the UI
//! thread, which owns the window the clipboard needs. Another program can
//! hold the clipboard open for a moment, so opening it retries briefly
//! (at most about 10 ms) before giving up.

use std::path::PathBuf;

/// What a paste should do with the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Copy,
    /// The files were cut: a paste moves them.
    Move,
}

/// Files found on the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    pub paths: Vec<PathBuf>,
    pub effect: Effect,
}

/// `DROPEFFECT_COPY` and `DROPEFFECT_MOVE`, as "Preferred DropEffect" stores them.
#[cfg(windows)]
const DROPEFFECT_COPY: u32 = 1;
#[cfg(windows)]
const DROPEFFECT_MOVE: u32 = 2;

/// The bytes of a `CF_HDROP` block: a `DROPFILES` header, then each path as
/// UTF-16 with a NUL, then one more NUL.
#[cfg(windows)]
fn hdrop_bytes(paths: &[Vec<u16>]) -> Vec<u8> {
    // DROPFILES: pFiles (u32), pt (two i32), fNC (i32), fWide (i32) = 20 bytes.
    const HEADER: u32 = 20;
    let mut out = Vec::new();
    out.extend_from_slice(&HEADER.to_le_bytes());
    out.extend_from_slice(&[0; 12]); // pt and fNC
    out.extend_from_slice(&1u32.to_le_bytes()); // fWide: UTF-16 paths
    for path in paths {
        for unit in path.iter().chain([&0u16]) {
            out.extend_from_slice(&unit.to_le_bytes());
        }
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(windows)]
pub(crate) use imp::query_files;
#[cfg(windows)]
pub use imp::{clear_if_unchanged, files, has_files, put_files, sequence, text};

#[cfg(not(windows))]
mod portable {
    use super::{Effect, Files};
    use std::io;
    use std::path::PathBuf;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "the file clipboard needs Windows",
        )
    }

    pub fn put_files(_owner: isize, _paths: &[PathBuf], _effect: Effect) -> io::Result<u32> {
        Err(unsupported())
    }

    pub fn files(_owner: isize) -> io::Result<Option<Files>> {
        Ok(None)
    }

    pub fn text(_owner: isize) -> Option<String> {
        None
    }

    pub fn sequence() -> u32 {
        0
    }

    pub fn has_files() -> bool {
        false
    }

    pub fn clear_if_unchanged(_owner: isize, _sequence: u32) {}
}

#[cfg(not(windows))]
pub use portable::{clear_if_unchanged, files, has_files, put_files, sequence, text};

#[cfg(windows)]
mod imp {
    use super::{hdrop_bytes, Effect, Files, DROPEFFECT_COPY, DROPEFFECT_MOVE};
    use crowbar_fs_engine::shell_path;
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::time::Duration;
    use windows::core::w;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    /// The registered "Preferred DropEffect" format, or 0 if registering failed.
    fn drop_effect_format() -> u32 {
        // SAFETY: a static, NUL-terminated name; registering is idempotent.
        unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) }
    }

    /// The clipboard, open; closed on drop.
    struct Open;

    impl Open {
        fn new(owner: isize) -> io::Result<Self> {
            let mut last = None;
            for attempt in 0..5 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(2));
                }
                // SAFETY: `owner` is our window (or 0); nothing else is passed.
                match unsafe { OpenClipboard(Some(HWND(owner as *mut _))) } {
                    Ok(()) => return Ok(Self),
                    Err(e) => last = Some(e),
                }
            }
            Err(last.map_or_else(io::Error::last_os_error, Into::into))
        }

        /// The clipboard's handle for `format`, if it has that format.
        fn get(&self, format: u32) -> Option<HANDLE> {
            if format == 0 {
                return None;
            }
            // SAFETY: the clipboard is open (we hold `Open`).
            unsafe { IsClipboardFormatAvailable(format) }.ok()?;
            // SAFETY: as above; the handle stays owned by the clipboard.
            unsafe { GetClipboardData(format) }.ok()
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            // SAFETY: balances the successful OpenClipboard in `new`.
            let _ = unsafe { CloseClipboard() };
        }
    }

    /// A movable global memory block holding `bytes`, for SetClipboardData.
    struct Block(HGLOBAL);

    impl Block {
        fn new(bytes: &[u8]) -> io::Result<Self> {
            // SAFETY: allocates `bytes.len()` bytes; the lock gives a pointer
            // to at least that many, which we fill and unlock again.
            unsafe {
                let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
                let block = Self(mem);
                let ptr = GlobalLock(mem).cast::<u8>();
                if ptr.is_null() {
                    return Err(io::Error::last_os_error());
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                let _ = GlobalUnlock(mem);
                Ok(block)
            }
        }

        /// Hands the block to the clipboard, which owns it from then on.
        fn give(self, format: u32) -> io::Result<()> {
            let mem = self.0;
            std::mem::forget(self);
            // SAFETY: the clipboard is open and emptied by us; on success the
            // system owns `mem`, on failure it is still ours to free.
            match unsafe { SetClipboardData(format, Some(HANDLE(mem.0))) } {
                Ok(_) => Ok(()),
                Err(e) => {
                    drop(Block(mem));
                    Err(e.into())
                }
            }
        }
    }

    impl Drop for Block {
        fn drop(&mut self) {
            // SAFETY: a block we allocated and still own, freed once.
            let _ = unsafe { GlobalFree(Some(self.0)) };
        }
    }

    /// Reads the bytes of a global memory block from the clipboard.
    fn read(handle: HANDLE) -> Option<Vec<u8>> {
        let mem = HGLOBAL(handle.0);
        // SAFETY: `handle` is a live clipboard block (the clipboard is open);
        // we copy `GlobalSize` bytes from its locked pointer, then unlock.
        unsafe {
            let size = GlobalSize(mem);
            let ptr = GlobalLock(mem).cast::<u8>();
            if ptr.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(mem);
            Some(bytes)
        }
    }

    /// Puts `paths` on the clipboard for a paste that copies or moves them.
    /// Returns the clipboard's sequence number right after, so the caller can
    /// tell later whether something else replaced it.
    pub fn put_files(owner: isize, paths: &[PathBuf], effect: Effect) -> io::Result<u32> {
        let wide: Vec<Vec<u16>> = paths
            .iter()
            .map(|p| shell_path(p).as_os_str().encode_wide().collect())
            .collect();
        let hdrop = Block::new(&hdrop_bytes(&wide))?;
        let value = match effect {
            Effect::Copy => DROPEFFECT_COPY,
            Effect::Move => DROPEFFECT_MOVE,
        };
        let effect_block = Block::new(&value.to_le_bytes())?;
        let format = drop_effect_format();
        let _open = Open::new(owner)?;
        // SAFETY: the clipboard is open with our window as the owner.
        unsafe { EmptyClipboard() }?;
        hdrop.give(u32::from(CF_HDROP.0))?;
        if format != 0 {
            effect_block.give(format)?;
        }
        Ok(sequence())
    }

    /// The files on the clipboard, if it holds any (from us, Explorer or
    /// another program).
    pub fn files(owner: isize) -> io::Result<Option<Files>> {
        let open = Open::new(owner)?;
        let Some(handle) = open.get(u32::from(CF_HDROP.0)) else {
            return Ok(None);
        };
        let paths = query_files(HDROP(handle.0));
        let effect = open
            .get(drop_effect_format())
            .and_then(read)
            .and_then(|b| Some(u32::from_le_bytes(b.get(..4)?.try_into().ok()?)))
            .map_or(Effect::Copy, |value| {
                if value & DROPEFFECT_MOVE != 0 && value & DROPEFFECT_COPY == 0 {
                    Effect::Move
                } else {
                    Effect::Copy
                }
            });
        Ok((!paths.is_empty()).then_some(Files { paths, effect }))
    }

    /// The paths in a `CF_HDROP` block.
    pub(crate) fn query_files(hdrop: HDROP) -> Vec<PathBuf> {
        // SAFETY: `hdrop` is a live CF_HDROP block; index u32::MAX asks for
        // the count, and each call gets a buffer of the length it reported.
        unsafe {
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            (0..count)
                .filter_map(|i| {
                    let len = DragQueryFileW(hdrop, i, None) as usize;
                    let mut buf = vec![0u16; len + 1];
                    let got = DragQueryFileW(hdrop, i, Some(&mut buf)) as usize;
                    (got > 0).then(|| PathBuf::from(OsString::from_wide(&buf[..got])))
                })
                .collect()
        }
    }

    /// Text on the clipboard (for the address and rename fields).
    pub fn text(owner: isize) -> Option<String> {
        let open = Open::new(owner).ok()?;
        let bytes = read(open.get(u32::from(CF_UNICODETEXT.0))?)?;
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .take_while(|&u| u != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    }

    /// Whether the clipboard holds files, without opening it.
    pub fn has_files() -> bool {
        // SAFETY: no pointers; works without opening the clipboard.
        unsafe { IsClipboardFormatAvailable(u32::from(CF_HDROP.0)) }.is_ok()
    }

    /// Changes every time anything is put on the clipboard.
    pub fn sequence() -> u32 {
        // SAFETY: no arguments, no side effects.
        unsafe { GetClipboardSequenceNumber() }
    }

    /// Empties the clipboard if nothing replaced what we put there (after the
    /// cut files were pasted, as Explorer does).
    pub fn clear_if_unchanged(owner: isize, expected: u32) {
        if sequence() != expected {
            return;
        }
        if let Ok(_open) = Open::new(owner) {
            // SAFETY: the clipboard is open with our window as the owner.
            let _ = unsafe { EmptyClipboard() };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Our CF_HDROP bytes read back through the shell's own parser, in a
        /// private memory block: the real clipboard is left alone.
        #[test]
        fn hdrop_round_trips_through_drag_query_file() {
            let paths = [
                PathBuf::from(r"C:\a\plain.txt"),
                PathBuf::from(r"D:\ünïcødé ✓\日本.txt"),
                PathBuf::from(r"\\server\share\x"),
            ];
            let wide: Vec<Vec<u16>> = paths
                .iter()
                .map(|p| p.as_os_str().encode_wide().collect())
                .collect();
            let block = Block::new(&hdrop_bytes(&wide)).unwrap();
            assert_eq!(query_files(HDROP(block.0 .0)), paths);
        }
    }
}
