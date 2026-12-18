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

/// Without the Windows clipboard: the desktop's (Linux), as file managers
/// write it, so files go between Crowbar and other programs both ways. The
/// app also keeps what it put there itself, which is what a paste uses when
/// the desktop clipboard cannot be read, and which remembers a cut where
/// the desktop's clipboard has no way to say so (X11 through arboard).
#[cfg(not(windows))]
mod portable {
    use super::{Effect, Files};
    use std::io;
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct State {
        /// What the app put on the clipboard last, while it is still there.
        ours: Option<Files>,
        /// A count of changes the app saw (the clipboard's sequence).
        sequence: u32,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        ours: None,
        sequence: 0,
    });

    fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
        // A panic while holding it leaves plain data: still usable.
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    pub fn put_files(_owner: isize, paths: &[PathBuf], effect: Effect) -> io::Result<u32> {
        let files = Files {
            paths: paths.to_vec(),
            effect,
        };
        // The desktop's clipboard failing still leaves pasting in the app.
        #[cfg(target_os = "linux")]
        let _ = super::desktop::put(&files);
        Ok(with(|state| {
            state.ours = Some(files);
            state.sequence = state.sequence.wrapping_add(1);
            state.sequence
        }))
    }

    /// The files to paste: the desktop clipboard's, or the app's own when it
    /// cannot be read.
    pub fn files(_owner: isize) -> io::Result<Option<Files>> {
        #[cfg(target_os = "linux")]
        if let Some(found) = super::desktop::read() {
            return Ok(with(|state| settle(state, found)));
        }
        Ok(with(|state| state.ours.clone()))
    }

    /// What was read from the desktop, squared with what the app put there:
    /// its own files keep their cut; anything else means the app's are gone.
    fn settle(state: &mut State, found: Option<Files>) -> Option<Files> {
        match (found, &state.ours) {
            (Some(found), Some(ours)) if found.paths == ours.paths => {
                // X11 cannot say "cut": the app remembers it.
                Some(Files {
                    paths: found.paths,
                    effect: if ours.effect == Effect::Move {
                        Effect::Move
                    } else {
                        found.effect
                    },
                })
            }
            (found, _) => {
                if state.ours.take().is_some() {
                    state.sequence = state.sequence.wrapping_add(1);
                }
                found
            }
        }
    }

    pub fn text(_owner: isize) -> Option<String> {
        None
    }

    pub fn sequence() -> u32 {
        with(|state| state.sequence)
    }

    pub fn has_files() -> bool {
        #[cfg(target_os = "linux")]
        if let Some(has) = super::desktop::has_files() {
            return has;
        }
        with(|state| state.ours.is_some())
    }

    /// Empties it if nothing was put on it since `expected` (after a paste
    /// of cut files).
    pub fn clear_if_unchanged(_owner: isize, expected: u32) {
        let cleared = with(|state| {
            let unchanged = state.sequence == expected;
            if unchanged {
                state.ours = None;
                state.sequence = state.sequence.wrapping_add(1);
            }
            unchanged
        });
        #[cfg(target_os = "linux")]
        if cleared {
            super::desktop::clear();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = cleared;
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn files(paths: &[&str], effect: Effect) -> Files {
            Files {
                paths: paths.iter().map(PathBuf::from).collect(),
                effect,
            }
        }

        #[test]
        fn the_desktop_clipboard_is_squared_with_the_apps_own() {
            let mut state = State {
                ours: Some(files(&["/a"], Effect::Move)),
                sequence: 7,
            };
            // Our own files, read back without the cut (X11): still a cut.
            let got = settle(&mut state, Some(files(&["/a"], Effect::Copy)));
            assert_eq!(got, Some(files(&["/a"], Effect::Move)));
            assert_eq!(state.sequence, 7);
            // Another program's files: ours are gone, the sequence moves on.
            let got = settle(&mut state, Some(files(&["/b"], Effect::Copy)));
            assert_eq!(got, Some(files(&["/b"], Effect::Copy)));
            assert!(state.ours.is_none());
            assert_eq!(state.sequence, 8);
            // Nothing there: nothing to paste.
            assert_eq!(settle(&mut state, None), None);
            assert_eq!(state.sequence, 8);
        }
    }
}

/// The Linux desktop's clipboard, as file managers fill it: `text/uri-list`
/// (Dolphin and most programs), `x-special/gnome-copied-files` (GNOME
/// Files, which says "cut" there), `application/x-kde-cutselection` (KDE's
/// "cut") and the paths as text. Wayland through its data-control
/// protocol; X11 (or a compositor without the protocol) through arboard,
/// with file lists only. Every call gives up after a moment so a program
/// that does not answer cannot hang the window.
#[cfg(target_os = "linux")]
mod desktop {
    use super::{Effect, Files};
    use std::io::Read;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use wl_clipboard_rs::{copy, paste};

    const URI_LIST: &str = "text/uri-list";
    const GNOME: &str = "x-special/gnome-copied-files";
    const KDE_CUT: &str = "application/x-kde-cutselection";
    const WAIT: Duration = Duration::from_millis(800);

    /// arboard's clipboard, kept so that on X11 the app goes on owning (and
    /// serving) what it put there.
    static ARBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

    fn wayland() -> bool {
        std::env::var_os("WAYLAND_DISPLAY").is_some()
    }

    /// Runs `f` on a thread and waits for it up to `WAIT`.
    fn in_time<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (send, answer) = crossbeam_channel::bounded(1);
        std::thread::Builder::new()
            .name("crowbar-clipboard".into())
            .spawn(move || {
                let _ = send.send(f());
            })
            .ok()?;
        answer.recv_timeout(WAIT).ok()
    }

    fn with_arboard<T>(f: impl FnOnce(&mut arboard::Clipboard) -> T) -> Option<T> {
        let mut guard = ARBOARD.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = arboard::Clipboard::new().ok();
        }
        guard.as_mut().map(f)
    }

    pub fn uri_list(paths: &[PathBuf]) -> String {
        paths
            .iter()
            .filter_map(|p| crowbar_fs_engine::uri::file_uri(p))
            .map(|uri| uri + "\r\n")
            .collect()
    }

    /// The local paths in a `text/uri-list` (or the rest of a GNOME list).
    pub fn parse_uris(text: &str) -> Vec<PathBuf> {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(crowbar_fs_engine::uri::path_of)
            .collect()
    }

    /// `x-special/gnome-copied-files`: "copy" or "cut", then a URI a line.
    pub fn parse_gnome(text: &str) -> Option<Files> {
        let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
        let effect = match first.trim() {
            "cut" => Effect::Move,
            "copy" => Effect::Copy,
            _ => return None,
        };
        let paths = parse_uris(rest);
        (!paths.is_empty()).then_some(Files { paths, effect })
    }

    pub fn put(files: &Files) -> Result<(), String> {
        note_put();
        let uris = uri_list(&files.paths);
        if wayland() {
            let cut = files.effect == Effect::Move;
            let gnome = format!(
                "{}\n{}",
                if cut { "cut" } else { "copy" },
                uris.trim_end().replace("\r\n", "\n")
            );
            let text = files
                .paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\n");
            let mut sources = vec![
                source(URI_LIST, uris.clone().into_bytes()),
                source(GNOME, gnome.into_bytes()),
                source("text/plain;charset=utf-8", text.clone().into_bytes()),
                source("text/plain", text.into_bytes()),
            ];
            if cut {
                sources.push(source(KDE_CUT, b"1".to_vec()));
            }
            let done = in_time(move || copy::Options::new().copy_multi(sources).is_ok());
            if done == Some(true) {
                return Ok(());
            }
        }
        // X11, or no data-control: a file list, which cannot say "cut".
        let paths = files.paths.clone();
        match with_arboard(|c| c.set().file_list(&paths)) {
            Some(Ok(())) => Ok(()),
            Some(Err(e)) => Err(e.to_string()),
            None => Err("no clipboard".into()),
        }
    }

    fn source(mime: &str, bytes: Vec<u8>) -> copy::MimeSource {
        copy::MimeSource {
            source: copy::Source::Bytes(bytes.into_boxed_slice()),
            mime_type: copy::MimeType::Specific(mime.to_owned()),
        }
    }

    /// What the Wayland clipboard offers, or why it could not be read:
    /// `Ok(None)` when it is empty.
    fn wayland_types() -> Option<Result<Vec<String>, ()>> {
        in_time(|| {
            match paste::get_mime_types(paste::ClipboardType::Regular, paste::Seat::Unspecified) {
                Ok(types) => Ok(types.into_iter().collect()),
                Err(paste::Error::ClipboardEmpty) | Err(paste::Error::NoSeats) => Ok(Vec::new()),
                Err(_) => Err(()),
            }
        })
    }

    fn wayland_text(mime: &'static str) -> Option<String> {
        in_time(move || {
            let (mut pipe, _) = paste::get_contents(
                paste::ClipboardType::Regular,
                paste::Seat::Unspecified,
                paste::MimeType::Specific(mime),
            )
            .ok()?;
            let mut text = String::new();
            pipe.read_to_string(&mut text).ok()?;
            Some(text)
        })
        .flatten()
    }

    /// The files on the clipboard: `Some(None)` when it holds none, `None`
    /// when it cannot be read.
    pub fn read() -> Option<Option<Files>> {
        if wayland() {
            if let Some(Ok(types)) = wayland_types() {
                let has = |m: &str| types.iter().any(|t| t == m);
                if has(GNOME) {
                    if let Some(files) = wayland_text(GNOME).as_deref().and_then(parse_gnome) {
                        return Some(Some(files));
                    }
                }
                if !has(URI_LIST) {
                    return Some(None);
                }
                let paths = parse_uris(&wayland_text(URI_LIST)?);
                if paths.is_empty() {
                    return Some(None);
                }
                let cut = has(KDE_CUT)
                    && wayland_text(KDE_CUT).is_some_and(|t| t.trim_start().starts_with('1'));
                let effect = if cut { Effect::Move } else { Effect::Copy };
                return Some(Some(Files { paths, effect }));
            }
        }
        match with_arboard(|c| c.get().file_list())? {
            Ok(paths) if !paths.is_empty() => Some(Some(Files {
                paths,
                effect: Effect::Copy,
            })),
            Ok(_) | Err(arboard::Error::ContentNotAvailable) => Some(None),
            Err(_) => None,
        }
    }

    /// What [`has_files`] last found, and when.
    struct Seen {
        has: Option<bool>,
        at: Option<Instant>,
        asking: bool,
    }

    static SEEN: Mutex<Seen> = Mutex::new(Seen {
        has: None,
        at: None,
        asking: false,
    });

    /// Fresh enough to answer with.
    const FRESH: Duration = Duration::from_millis(500);
    /// Too old to answer with: ask and wait (a right-click after a while).
    const STALE: Duration = Duration::from_secs(2);

    fn seen<R>(f: impl FnOnce(&mut Seen) -> R) -> R {
        f(&mut SEEN.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The app put files there itself.
    pub fn note_put() {
        seen(|s| {
            s.has = Some(true);
            s.at = Some(Instant::now());
        });
    }

    /// Whether the clipboard holds files; None when it cannot be told. The
    /// command bar asks every frame: a recent answer is reused, an older one
    /// is checked again in the background, and only a stale one is waited
    /// for.
    pub fn has_files() -> Option<bool> {
        let now = Instant::now();
        let (has, age, asking) = seen(|s| (s.has, s.at.map(|at| now - at), s.asking));
        match age {
            Some(age) if age < FRESH => has,
            Some(age) if age < STALE => {
                if !asking {
                    seen(|s| s.asking = true);
                    let _ = std::thread::Builder::new()
                        .name("crowbar-clipboard".into())
                        .spawn(|| {
                            let has = ask_has_files();
                            seen(|s| {
                                s.has = has;
                                s.at = Some(Instant::now());
                                s.asking = false;
                            });
                        });
                }
                has
            }
            _ => {
                let has = ask_has_files();
                seen(|s| {
                    s.has = has;
                    s.at = Some(Instant::now());
                });
                has
            }
        }
    }

    fn ask_has_files() -> Option<bool> {
        if wayland() {
            if let Some(Ok(types)) = wayland_types() {
                return Some(types.iter().any(|t| t == URI_LIST || t == GNOME));
            }
        }
        match with_arboard(|c| c.get().file_list())? {
            Ok(paths) => Some(!paths.is_empty()),
            Err(arboard::Error::ContentNotAvailable) => Some(false),
            Err(_) => None,
        }
    }

    /// Empties the clipboard (after a paste of cut files, as Explorer does).
    pub fn clear() {
        seen(|s| s.at = None);
        if wayland() {
            let cleared =
                in_time(|| copy::clear(copy::ClipboardType::Regular, copy::Seat::All).is_ok());
            if cleared == Some(true) {
                return;
            }
        }
        let _ = with_arboard(|c| c.clear());
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn file_lists_are_written_and_read_as_file_managers_do() {
            let paths = vec![PathBuf::from("/home/me/a b.txt"), PathBuf::from("/srv")];
            let uris = uri_list(&paths);
            assert_eq!(uris, "file:///home/me/a%20b.txt\r\nfile:///srv\r\n");
            assert_eq!(parse_uris(&format!("# comment\r\n{uris}")), paths);
            let gnome = parse_gnome("cut\nfile:///home/me/a%20b.txt\nfile:///srv").unwrap();
            assert_eq!(gnome.paths, paths);
            assert_eq!(gnome.effect, Effect::Move);
            assert_eq!(
                parse_gnome("copy\nfile:///srv\n").unwrap().effect,
                Effect::Copy
            );
            assert_eq!(parse_gnome("hello\nfile:///srv"), None);
        }
    }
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
