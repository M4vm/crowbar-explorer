//! RARLAB's UnRAR, called directly: reads a RAR's headers and hands a
//! file's data over piece by piece.
//!
//! UnRAR is only ever asked to test files, which unpacks them into memory:
//! it writes nothing itself. So it cannot follow or make the links an
//! archive describes, nor set the permissions one asks for; the caller
//! makes each file as for the other kinds of archive.
//!
//! `wchar_t` is 32 bits here (a whole character), and paths go in as UTF-8.

use crate::ControlFlow;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::raw::{c_int, c_uint};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::NonNull;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unrar_ng_sys as sys;

/// Room for a name: the longest path Linux takes.
const NAME: usize = 4096;

/// `RARHeaderDataEx::HostOS` of an entry packed on Unix.
const HOST_UNIX: c_uint = 3;

/// Takes unpacked data; `Break` stops.
type Data<'a> = dyn FnMut(&[u8]) -> ControlFlow<()> + 'a;

/// What an archive is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Headers only, passing over the data.
    List,
    Unpack,
}

/// What an entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    File,
    Folder,
    /// The same data as this earlier entry (a hard link, or a file packed
    /// once for several): it has none of its own.
    SameAs(String),
    /// A link to a path, or a kind not known.
    Link,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub what: What,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// Its Unix file mode, if it was packed on Unix.
    pub mode: Option<u32>,
    /// The rest of a file that began in an earlier part.
    pub continued: bool,
}

/// An open RAR.
pub struct Rar {
    handle: NonNull<sys::Handle>,
    /// Keeps the path given to UnRAR valid when that is a descriptor's.
    _file: File,
}

/// UnRAR's questions and data. `user` is null, or a `*mut &mut Data`.
extern "C" fn callback(
    message: sys::UINT,
    user: sys::LPARAM,
    p1: sys::LPARAM,
    p2: sys::LPARAM,
) -> c_int {
    const STOP: c_int = -1;
    match message {
        // No password is known.
        sys::UCM_NEEDPASSWORD | sys::UCM_NEEDPASSWORDW => STOP,
        // The next part is missing, and nobody can be asked for it.
        sys::UCM_CHANGEVOLUME | sys::UCM_CHANGEVOLUMEW if p2 == sys::RAR_VOL_ASK => STOP,
        sys::UCM_PROCESSDATA if user != 0 => {
            let Ok(len) = usize::try_from(p2) else {
                return STOP;
            };
            if p1 == 0 || len == 0 {
                return 0;
            }
            // SAFETY: `unpack` passes a pointer to its own `&mut Data`,
            // which lives until UnRAR returns and is used only here.
            let data = unsafe { &mut *(user as *mut &mut Data<'_>) };
            // SAFETY: UnRAR passes `p2` bytes at `p1`, its own until this
            // returns.
            let bytes = unsafe { std::slice::from_raw_parts(p1 as *const u8, len) };
            match data(bytes) {
                ControlFlow::Continue(()) => 0,
                ControlFlow::Break(()) => STOP,
            }
        }
        // A dictionary over the limit is refused by not agreeing to it.
        _ => 0,
    }
}

impl Rar {
    pub fn open(path: &Path, mode: Mode) -> io::Result<Rar> {
        #[allow(clippy::disallowed_methods)] // Off the UI thread (see `archive`).
        let file = crate::open_regular(path)?;
        // UnRAR takes UTF-8 paths only. Another goes in by its descriptor;
        // the further parts of a split archive are then not found.
        let name = match path.to_str() {
            Some(_) => CString::new(path.as_os_str().as_bytes())?,
            None => CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))?,
        };
        let mode = match mode {
            Mode::List => sys::RAR_OM_LIST,
            Mode::Unpack => sys::RAR_OM_EXTRACT,
        };
        let mut open = sys::OpenArchiveDataEx::new(name.as_ptr(), mode);
        open.callback = Some(callback);
        // SAFETY: a filled-in struct whose name outlives the call; UnRAR
        // writes its answer into it.
        let handle = unsafe { sys::RAROpenArchiveEx(&raw mut open) };
        let opened = NonNull::new(handle.cast_mut()).map(|handle| Rar {
            handle,
            _file: file,
        });
        // On an error a handle may come back too: dropped, so closed.
        check(open.open_result as c_int)?;
        opened.ok_or_else(|| io::Error::other("cannot open the archive"))
    }

    /// The next entry; [`Rar::skip`] or [`Rar::unpack`] must follow.
    pub fn next(&mut self) -> io::Result<Option<Header>> {
        let mut name: Vec<sys::WCHAR> = vec![0; NAME];
        let mut target: Vec<sys::WCHAR> = vec![0; NAME];
        let mut h = Box::<sys::HeaderDataEx>::default();
        h.file_name_ex = name.as_mut_ptr();
        h.file_name_ex_size = NAME as c_uint;
        h.redir_name = target.as_mut_ptr();
        h.redir_name_size = NAME as c_uint;
        // SAFETY: an open archive, and a struct whose two buffers are as
        // long as it says and outlive the call.
        let code = unsafe { sys::RARReadHeaderEx(self.handle.as_ptr(), &raw const *h) };
        if code == sys::ERAR_END_ARCHIVE {
            return Ok(None);
        }
        check(code)?;
        let size = u64::from(h.unp_size_high) << 32 | u64::from(h.unp_size);
        let what = match h.redir_type {
            0 if h.flags & sys::RHDF_DIRECTORY != 0 => What::Folder,
            0 => What::File,
            // A hard link, a copy.
            4 | 5 => What::SameAs(text(&target)),
            _ => What::Link,
        };
        Ok(Some(Header {
            name: text(&name),
            what,
            // The largest number says the size was not known when packing.
            size: if size >= i64::MAX as u64 >> 1 {
                0
            } else {
                size
            },
            modified: file_time(u64::from(h.mtime_high) << 32 | u64::from(h.mtime_low)),
            mode: (h.host_os == HOST_UNIX).then_some(h.file_attr),
            continued: h.flags & sys::RHDF_SPLITBEFORE != 0,
        }))
    }

    /// Passes over the entry (in a solid archive, by unpacking it).
    pub fn skip(&mut self) -> io::Result<()> {
        self.process(sys::RAR_SKIP, 0)
    }

    /// Unpacks the entry into `data` and checks it. After a `Break` this is
    /// an error, and the archive is of no further use.
    pub fn unpack(&mut self, mut data: &mut Data<'_>) -> io::Result<()> {
        let user = &raw mut data as sys::LPARAM;
        let result = self.process(sys::RAR_TEST, user);
        // `data` is gone after this: UnRAR forgets it.
        self.set_user(0);
        result
    }

    fn set_user(&mut self, user: sys::LPARAM) {
        // SAFETY: an open archive; `callback` takes null and what `unpack`
        // passes.
        unsafe { sys::RARSetCallback(self.handle.as_ptr(), Some(callback), user) };
    }

    fn process(&mut self, operation: c_int, user: sys::LPARAM) -> io::Result<()> {
        self.set_user(user);
        let none = std::ptr::null();
        // SAFETY: an open archive; no path is given, as nothing is written.
        let code = unsafe { sys::RARProcessFile(self.handle.as_ptr(), operation, none, none) };
        if code == sys::ERAR_EOPEN {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "a part of the archive is missing",
            ));
        }
        check(code)
    }
}

impl Drop for Rar {
    fn drop(&mut self) {
        // SAFETY: a handle this value owns, closed once.
        unsafe { sys::RARCloseArchive(self.handle.as_ptr()) };
    }
}

fn check(code: c_int) -> io::Result<()> {
    Err(match code {
        sys::ERAR_SUCCESS => return Ok(()),
        sys::ERAR_MISSING_PASSWORD | sys::ERAR_BAD_PASSWORD => io::Error::new(
            io::ErrorKind::Unsupported,
            "the archive is protected by a password",
        ),
        sys::ERAR_NO_MEMORY => {
            io::Error::new(io::ErrorKind::OutOfMemory, "not enough memory to unpack it")
        }
        sys::ERAR_LARGE_DICT => io::Error::new(
            io::ErrorKind::Unsupported,
            "it needs too much memory to unpack",
        ),
        sys::ERAR_EOPEN => io::Error::new(io::ErrorKind::NotFound, "cannot open the archive"),
        sys::ERAR_EREAD => io::Error::other("cannot read the archive"),
        sys::ERAR_BAD_DATA => super::bad("its data does not match its checksum"),
        sys::ERAR_BAD_ARCHIVE | sys::ERAR_UNKNOWN_FORMAT => super::bad("not a RAR file"),
        other => io::Error::other(format!("cannot unpack it (UnRAR error {other})")),
    })
}

/// Characters up to a zero; one that is not valid becomes U+FFFD.
fn text(wide: &[sys::WCHAR]) -> String {
    wide.iter()
        .take_while(|&&c| c != 0)
        .map(|&c| {
            u32::try_from(c)
                .ok()
                .and_then(char::from_u32)
                .unwrap_or(char::REPLACEMENT_CHARACTER)
        })
        .collect()
}

/// A Windows file time (0.1 microseconds since 1601, UTC); 0 is none.
fn file_time(ticks: u64) -> Option<SystemTime> {
    /// From 1601 to 1970.
    const UNIX: u64 = 116_444_736_000_000_000;
    let ticks = ticks.checked_sub(UNIX)?;
    UNIX_EPOCH.checked_add(Duration::from_nanos(ticks.checked_mul(100)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_text_and_times() {
        let wide = [0x41, 0x1F600, 0xD800, -1, 0, 0x42];
        assert_eq!(text(&wide), "A\u{1F600}\u{FFFD}\u{FFFD}");
        assert_eq!(file_time(0), None);
        assert_eq!(
            file_time(133_444_736_000_000_000),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        // Past what nanoseconds can say: none, not a panic.
        assert_eq!(file_time(u64::MAX), None);
    }
}
