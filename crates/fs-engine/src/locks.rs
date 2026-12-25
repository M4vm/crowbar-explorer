//! Who is using a file: the programs that hold it open, from Windows'
//! Restart Manager, and three ways to make one let go: bring its window
//! forward, ask it to close (as its X button does, so it can ask to save),
//! or end it.
//!
//! Every call here blocks (Restart Manager asks each process and service;
//! a folder is walked first), so callers run them on a thread of their own.
//! A folder is checked as itself and the files and folders inside it, up to
//! [`MAX_ITEMS`].
//!
//! Files go to Restart Manager (about 0.1 ms a file), which names the
//! programs and says what kind they are. It takes files only, so folders
//! are asked which processes have them open
//! (`FileProcessIdsUsingFileInformation`): that finds a program whose
//! current folder it is (a terminal open there). That call costs about
//! 30 ms (the kernel looks through every open handle), so at most
//! [`MAX_FOLDERS`] folders are asked, the ones asked about first. This
//! app's own handles on folders (it watches the one shown) are left out:
//! they do not stop a delete.
//!
//! On Linux `/proc` tells what each process holds, and closing one is a
//! signal: see `locks/linux.rs`.

use crate::ControlFlow;
#[cfg(not(target_os = "linux"))]
use crate::{default_lister, Entry};
#[cfg(not(target_os = "linux"))]
use rayon::prelude::*;
use std::io;
use std::path::PathBuf;

/// Items checked at most when a folder is asked about.
pub const MAX_ITEMS: usize = 20_000;
/// Folders asked which processes have them open, at most.
pub const MAX_FOLDERS: usize = 256;
/// Files per Restart Manager session.
#[cfg(not(target_os = "linux"))]
const BATCH: usize = 500;

/// A program holding something open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locker {
    pub pid: u32,
    /// When the process started (a `FILETIME`; on Linux, clock ticks since
    /// the computer started): with the id, it names this
    /// process and not a later one given the same id.
    pub started: u64,
    /// Its name as Windows shows it ("Microsoft Word", "Notepad").
    pub name: String,
    /// The service's short name, for a service.
    pub service: Option<String>,
    pub kind: LockerKind,
    /// It has a window shown: it can be brought forward and closed (Restart
    /// Manager calls some of these consoles).
    pub windowed: bool,
    /// Its program file, when this user may look.
    pub exe: Option<PathBuf>,
}

/// What kind of program: what can be done about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockerKind {
    /// A program with a window: it can be shown and closed.
    Window,
    /// A Windows service.
    Service,
    /// Windows Explorer.
    Explorer,
    /// A console program (a terminal, a script).
    Console,
    /// Part of Windows that must keep running: never ended.
    Critical,
    Other,
}

impl Locker {
    /// This process: ending it would end the app.
    pub fn is_us(&self) -> bool {
        self.pid == std::process::id()
    }

    /// It may be ended (not Windows itself, not us).
    pub fn can_end(&self) -> bool {
        self.kind != LockerKind::Critical && !self.is_us()
    }

    /// It may be asked to close: on Windows it needs a window for that, on
    /// Linux a signal asks.
    pub fn can_close(&self) -> bool {
        if cfg!(windows) {
            self.windowed && !self.is_us()
        } else {
            self.can_end()
        }
    }
}

/// What a check found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    pub lockers: Vec<Locker>,
    /// Files and folders checked.
    pub checked: usize,
    /// A folder held more than [`MAX_ITEMS`]: the rest was not checked.
    pub capped: bool,
    /// Files Restart Manager could not check (it fails on some batches).
    pub skipped: usize,
    /// Some programs could not be looked into (Linux: other users' and
    /// protected ones, without root), so one of those may be using it.
    pub unseen: bool,
}

/// The programs using `paths` (files, or folders and what is inside them).
pub fn who_uses(paths: &[PathBuf]) -> io::Result<Found> {
    who_uses_with(paths, &mut |_, _| ControlFlow::Continue(()))
}

/// [`who_uses`], telling `progress` how many of how many items are checked
/// after each batch; `Break` stops it (`ErrorKind::Interrupted`).
/// On Linux the items counted are the processes looked into.
pub fn who_uses_with(
    paths: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize) -> ControlFlow<()>,
) -> io::Result<Found> {
    #[cfg(target_os = "linux")]
    {
        imp::who_uses(paths, progress)
    }
    #[cfg(not(target_os = "linux"))]
    {
        check_items(paths, progress)
    }
}

/// [`who_uses_with`], asking about each item.
#[cfg(not(target_os = "linux"))]
fn check_items(
    paths: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize) -> ControlFlow<()>,
) -> io::Result<Found> {
    imp::supported()?;
    let (items, capped) = items_to_check(paths, MAX_ITEMS);
    let total = items.len();
    let stopped = || io::Error::new(io::ErrorKind::Interrupted, "stopped");
    if progress(0, total).is_break() {
        return Err(stopped());
    }
    let files: Vec<PathBuf> = items
        .iter()
        .filter(|i| !i.dir)
        .map(|i| i.path.clone())
        .collect();
    let mut lockers = Vec::new();
    let mut skipped = 0;
    let mut first_error = None;
    let mut done = 0;
    // A session per batch: progress shows, and a batch Restart Manager
    // fails on costs its own files only.
    for batch in files.chunks(BATCH) {
        match imp::lockers(batch) {
            Ok(found) => lockers.extend(found),
            Err(e) => {
                skipped += batch.len();
                first_error.get_or_insert(e);
            }
        }
        done += batch.len();
        if progress(done, total).is_break() {
            return Err(stopped());
        }
    }
    if let Some(e) = first_error.take_if(|_| skipped == files.len()) {
        return Err(e);
    }
    // The folders asked about come first in `items`. One that cannot be
    // opened is skipped, not the whole check.
    let us = std::process::id();
    let folders: Vec<&Item> = items.iter().filter(|i| i.dir).take(MAX_FOLDERS).collect();
    let mut pids: Vec<u32> = crate::on_walk_threads(|| {
        folders
            .par_iter()
            .flat_map_iter(|i| imp::holders(&i.path).unwrap_or_default())
            .filter(|&p| p != us)
            .collect()
    })?;
    pids.sort_unstable();
    pids.dedup();
    pids.retain(|p| !lockers.iter().any(|l| l.pid == *p));
    lockers.extend(pids.into_iter().filter_map(imp::process));
    sort(&mut lockers);
    lockers.dedup_by(|a, b| a.pid == b.pid && a.started == b.started);
    let _ = progress(total, total);
    Ok(Found {
        lockers,
        checked: total - skipped,
        capped,
        skipped,
        unseen: false,
    })
}

/// By name, what must keep running last.
fn sort(lockers: &mut [Locker]) {
    lockers.sort_by(|a, b| {
        (a.kind == LockerKind::Critical, a.name.to_lowercase(), a.pid).cmp(&(
            b.kind == LockerKind::Critical,
            b.name.to_lowercase(),
            b.pid,
        ))
    });
}

/// A file or folder to check.
#[cfg(not(target_os = "linux"))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Item {
    path: PathBuf,
    dir: bool,
}

/// Brings the program's window forward (restored if minimised).
pub fn show(locker: &Locker) -> io::Result<()> {
    imp::show(locker)
}

/// Asks the program to close, as its X button does: it may ask to save
/// first, or refuse. The number of windows asked. On Linux it gets SIGTERM:
/// most programs then quit without asking to save.
pub fn close(locker: &Locker) -> io::Result<usize> {
    imp::close(locker)
}

/// Ends the program at once; unsaved work in it is lost. Refused for parts
/// of Windows and for this app, and when the id now names another process.
pub fn end(locker: &Locker) -> io::Result<()> {
    if locker.is_us() {
        return Err(io::Error::other("that is this window"));
    }
    if locker.kind == LockerKind::Critical {
        return Err(io::Error::other(if cfg!(windows) {
            "Windows needs it to keep running"
        } else {
            "the system needs it to keep running"
        }));
    }
    imp::end(locker)
}

/// `paths`, and for each folder what is inside it (links not followed),
/// at most `max` in all; true when some were left out.
#[cfg(not(target_os = "linux"))]
fn items_to_check(paths: &[PathBuf], max: usize) -> (Vec<Item>, bool) {
    let lister = default_lister();
    let mut items = Vec::new();
    let mut folders = Vec::new();
    for path in paths {
        if items.len() >= max {
            return (items, true);
        }
        let dir = imp::is_plain_dir(path);
        items.push(Item {
            path: path.clone(),
            dir,
        });
        if dir {
            folders.push(path.clone());
        }
    }
    let mut folders = std::collections::VecDeque::from(folders);
    while let Some(folder) = folders.pop_front() {
        let mut full = false;
        let mut sink = |batch: Vec<Entry>| {
            for e in batch {
                if items.len() >= max {
                    full = true;
                    return ControlFlow::Break(());
                }
                let path = folder.join(&e.name);
                let dir = e.is_dir && !e.link;
                if dir {
                    folders.push_back(path.clone());
                }
                items.push(Item { path, dir });
            }
            ControlFlow::Continue(())
        };
        // A folder that cannot be listed is still checked as itself.
        let _ = lister.list_in_walk(&folder, &mut sink);
        if full {
            return (items, true);
        }
    }
    (items, false)
}

#[cfg(target_os = "linux")]
#[path = "locks/linux.rs"]
mod imp;

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::Locker;
    use std::io;
    use std::path::{Path, PathBuf};

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "only on Windows and Linux")
    }

    pub fn supported() -> io::Result<()> {
        Err(unsupported())
    }

    pub fn lockers(_items: &[PathBuf]) -> io::Result<Vec<Locker>> {
        Err(unsupported())
    }

    pub fn holders(_dir: &Path) -> io::Result<Vec<u32>> {
        Err(unsupported())
    }

    pub fn process(_pid: u32) -> Option<Locker> {
        None
    }

    pub fn show(_locker: &Locker) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn close(_locker: &Locker) -> io::Result<usize> {
        Err(unsupported())
    }

    pub fn end(_locker: &Locker) -> io::Result<()> {
        Err(unsupported())
    }

    #[allow(clippy::disallowed_methods)] // Called on the caller's thread, never the UI's.
    pub fn is_plain_dir(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
    }
}

#[cfg(windows)]
mod imp {
    use super::{Locker, LockerKind};
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Wdk::Storage::FileSystem::{
        FileProcessIdsUsingFileInformation, NtQueryInformationFile,
    };
    use windows::Win32::Foundation::STATUS_INFO_LENGTH_MISMATCH;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_MORE_DATA, FILETIME, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WIN32_ERROR,
        WPARAM,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, INVALID_FILE_ATTRIBUTES,
        OPEN_EXISTING,
    };
    use windows::Win32::System::RestartManager::{
        RmConsole, RmCritical, RmEndSession, RmExplorer, RmGetList, RmMainWindow, RmOtherWindow,
        RmRegisterResources, RmService, RmStartSession, CCH_RM_SESSION_KEY, RM_PROCESS_INFO,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
        WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    use windows::Win32::System::IO::IO_STATUS_BLOCK;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW,
        SetForegroundWindow, ShowWindow, GW_OWNER, SW_RESTORE, WM_CLOSE,
    };

    fn check(code: WIN32_ERROR) -> io::Result<()> {
        if code.0 == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code.0 as i32))
        }
    }

    /// A Restart Manager session, ended when dropped (a user may have only
    /// 64 at once).
    struct Session(u32);

    impl Session {
        fn start() -> io::Result<Session> {
            let mut handle = 0;
            let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
            // SAFETY: `key` has room for the key and its NUL, as asked.
            check(unsafe { RmStartSession(&mut handle, None, PWSTR(key.as_mut_ptr())) })?;
            Ok(Session(handle))
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            // SAFETY: a session this value started and nothing else ends.
            let _ = unsafe { RmEndSession(self.0) };
        }
    }

    /// A process handle, closed when dropped.
    struct Process(HANDLE);

    impl Process {
        fn open(
            pid: u32,
            access: windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS,
        ) -> io::Result<Process> {
            // SAFETY: opens a handle this value owns and closes.
            let h = unsafe { OpenProcess(access, false, pid) }?;
            Ok(Process(h))
        }

        /// When it started, as a `FILETIME` in one number.
        fn started(&self) -> io::Result<u64> {
            let mut times = [FILETIME::default(); 4];
            let [created, exited, kernel, user] = &mut times;
            // SAFETY: a live handle and four out-parameters.
            unsafe { GetProcessTimes(self.0, created, exited, kernel, user) }?;
            Ok(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
        }

        fn exe(&self) -> Option<PathBuf> {
            let mut buf = vec![0u16; 32_768];
            let mut len = buf.len() as u32;
            // SAFETY: `buf` holds `len` characters; `len` comes back as used.
            unsafe {
                QueryFullProcessImageNameW(
                    self.0,
                    PROCESS_NAME_WIN32,
                    PWSTR(buf.as_mut_ptr()),
                    &mut len,
                )
            }
            .ok()?;
            buf.truncate(len as usize);
            Some(PathBuf::from(OsString::from_wide(&buf)))
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: a handle this value owns.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// `path` NUL-terminated; long paths get `\\?\` (Restart Manager takes
    /// either, but short ones are what most programs opened).
    fn wide(path: &Path) -> Vec<u16> {
        let mut w: Vec<u16> = path.as_os_str().encode_wide().collect();
        if w.len() >= 260 {
            if let Ok(v) = crate::win::verbatim_path(path) {
                w = v;
            }
        }
        w.push(0);
        w
    }

    fn text(chars: &[u16]) -> String {
        let end = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
        String::from_utf16_lossy(&chars[..end])
    }

    pub fn supported() -> io::Result<()> {
        Ok(())
    }

    pub fn is_plain_dir(path: &Path) -> bool {
        let w = wide(path);
        // SAFETY: a NUL-terminated path; reads attributes only, so a cloud
        // file is not downloaded.
        let a = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
        a != INVALID_FILE_ATTRIBUTES
            && a & FILE_ATTRIBUTE_DIRECTORY.0 != 0
            && a & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
    }

    pub fn lockers(items: &[PathBuf]) -> io::Result<Vec<Locker>> {
        let session = Session::start()?;
        let names: Vec<Vec<u16>> = items.iter().map(|p| wide(p)).collect();
        let ptrs: Vec<PCWSTR> = names.iter().map(|n| PCWSTR(n.as_ptr())).collect();
        // SAFETY: the names live until the call returns; the session copies
        // them.
        check(unsafe { RmRegisterResources(session.0, Some(&ptrs), None, None) })
            .map_err(|e| io::Error::new(e.kind(), format!("Restart Manager took no files: {e}")))?;
        let mut infos: Vec<RM_PROCESS_INFO> = Vec::new();
        let mut reasons = 0;
        // The list can grow between the calls: ask again, a few times.
        for _ in 0..5 {
            let mut needed = 0;
            let mut count = infos.len() as u32;
            // SAFETY: `infos` has room for `count` entries.
            let code = unsafe {
                RmGetList(
                    session.0,
                    &mut needed,
                    &mut count,
                    Some(infos.as_mut_ptr()),
                    &mut reasons,
                )
            };
            if code == ERROR_MORE_DATA {
                infos.resize(needed as usize + 4, RM_PROCESS_INFO::default());
                continue;
            }
            check(code).map_err(|e| {
                io::Error::new(e.kind(), format!("Restart Manager listed no programs: {e}"))
            })?;
            infos.truncate(count as usize);
            return Ok(infos.iter().map(locker).collect());
        }
        Err(io::Error::other("the list kept changing"))
    }

    /// The processes holding `path` open (`FileProcessIdsUsingFileInformation`).
    pub fn holders(path: &Path) -> io::Result<Vec<u32>> {
        let w = wide(path);
        // SAFETY: a NUL-terminated path. Attributes-only access: nothing is
        // read, a cloud file is not downloaded (and the reparse point itself
        // is opened), and no sharing mode stands in the way.
        let h = unsafe {
            CreateFileW(
                PCWSTR(w.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }?;
        // Closed like any handle.
        let h = Process(h);
        // A count (u32, padded) then the ids, each a usize: a usize buffer
        // keeps them aligned.
        let mut buf = vec![0usize; 64];
        for _ in 0..6 {
            let mut io = IO_STATUS_BLOCK::default();
            // SAFETY: `buf` is `len` bytes, aligned for the answer.
            let status = unsafe {
                NtQueryInformationFile(
                    h.0,
                    &mut io,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * size_of::<usize>()) as u32,
                    FileProcessIdsUsingFileInformation,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                buf.resize(buf.len() * 4, 0);
                continue;
            }
            if status.is_err() {
                return Err(io::Error::from_raw_os_error(status.0));
            }
            let count = (buf[0] as u32) as usize;
            let ids = buf.get(1..1 + count).unwrap_or(&[]);
            return Ok(ids.iter().map(|&p| p as u32).collect());
        }
        Err(io::Error::other("too many programs"))
    }

    /// A process found holding a folder, named after its program file.
    pub fn process(pid: u32) -> Option<Locker> {
        let p = Process::open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
        let exe = p.exe();
        let file = exe.as_deref().and_then(Path::file_name);
        let name = file.map_or_else(
            || format!("Process {pid}"),
            |f| f.to_string_lossy().into_owned(),
        );
        let windowed = !windows_of(pid).is_empty();
        let kind = if name.eq_ignore_ascii_case("explorer.exe") {
            LockerKind::Explorer
        } else if windowed {
            LockerKind::Window
        } else {
            LockerKind::Other
        };
        Some(Locker {
            pid,
            started: p.started().ok()?,
            name,
            service: None,
            kind,
            windowed,
            exe,
        })
    }

    fn locker(info: &RM_PROCESS_INFO) -> Locker {
        let pid = info.Process.dwProcessId;
        let t = info.Process.ProcessStartTime;
        let kind = match info.ApplicationType {
            t if t == RmMainWindow || t == RmOtherWindow => LockerKind::Window,
            t if t == RmService => LockerKind::Service,
            t if t == RmExplorer => LockerKind::Explorer,
            t if t == RmConsole => LockerKind::Console,
            t if t == RmCritical => LockerKind::Critical,
            _ => LockerKind::Other,
        };
        let service = text(&info.strServiceShortName);
        Locker {
            pid,
            started: u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime),
            name: text(&info.strAppName),
            service: (!service.is_empty()).then_some(service),
            kind,
            windowed: !windows_of(pid).is_empty(),
            exe: Process::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
                .ok()
                .and_then(|p| p.exe()),
        }
    }

    /// The process `locker` names, if it still runs (not a later one with
    /// the same id).
    fn same(
        locker: &Locker,
        access: windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS,
    ) -> io::Result<Process> {
        let p = Process::open(locker.pid, access | PROCESS_QUERY_LIMITED_INFORMATION)?;
        if p.started()? != locker.started {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "it has closed already",
            ));
        }
        Ok(p)
    }

    /// The process's own top-level windows that are shown.
    fn windows_of(pid: u32) -> Vec<HWND> {
        struct Search {
            pid: u32,
            found: Vec<HWND>,
        }
        unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> windows::core::BOOL {
            // SAFETY: `data` is the `Search` passed below, alive for the
            // whole enumeration, and only this callback touches it.
            let search = unsafe { &mut *(data.0 as *mut Search) };
            let mut pid = 0;
            // SAFETY: plain queries on a window handed to us by EnumWindows.
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == search.pid
                    && IsWindowVisible(hwnd).as_bool()
                    && GetWindow(hwnd, GW_OWNER).is_err()
                {
                    search.found.push(hwnd);
                }
            }
            true.into()
        }
        let mut search = Search {
            pid,
            found: Vec::new(),
        };
        // SAFETY: the callback gets a pointer to `search`, which outlives
        // the call.
        let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut search as *mut Search as isize)) };
        search.found
    }

    pub fn show(locker: &Locker) -> io::Result<()> {
        same(locker, PROCESS_QUERY_LIMITED_INFORMATION)?;
        let Some(&hwnd) = windows_of(locker.pid).first() else {
            return Err(io::Error::other("it has no window to show"));
        };
        // SAFETY: plain calls on a window that existed a moment ago; a
        // closed one makes them fail, nothing worse.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(())
    }

    pub fn close(locker: &Locker) -> io::Result<usize> {
        same(locker, PROCESS_QUERY_LIMITED_INFORMATION)?;
        let windows = windows_of(locker.pid);
        if windows.is_empty() {
            return Err(io::Error::other("it has no window to close"));
        }
        for &hwnd in &windows {
            // SAFETY: posts a message; a window gone meanwhile makes it fail.
            unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }?;
        }
        Ok(windows.len())
    }

    pub fn end(locker: &Locker) -> io::Result<()> {
        let p = same(locker, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE)?;
        // SAFETY: a handle to the very process asked about, opened to end it.
        unsafe { TerminateProcess(p.0, 1) }?;
        // Gone before the next check, so that check does not still list it.
        let wait = Duration::from_secs(2).as_millis() as u32;
        // SAFETY: a live handle opened with SYNCHRONIZE.
        let done = unsafe { WaitForSingleObject(p.0, wait) };
        if done != WAIT_OBJECT_0 {
            return Err(io::Error::other("it is still ending"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_os = "linux"))]
    use std::path::Path;

    #[cfg(not(target_os = "linux"))]
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-locks-{name}-{}", std::process::id()));
        #[allow(clippy::disallowed_methods)] // Test setup.
        {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::fs::write(dir.join("a.txt"), b"a").unwrap();
            std::fs::write(dir.join("sub").join("b.txt"), b"b").unwrap();
        }
        dir
    }

    #[cfg(not(target_os = "linux"))]
    #[allow(clippy::disallowed_methods)] // Test cleanup.
    fn remove(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn folders_are_checked_with_what_is_inside() {
        let dir = scratch("walk");
        let (mut items, capped) = items_to_check(std::slice::from_ref(&dir), 100);
        items.sort();
        assert!(!capped);
        let item = |path: PathBuf, dir| Item { path, dir };
        let mut want = vec![
            item(dir.clone(), true),
            item(dir.join("a.txt"), false),
            item(dir.join("sub"), true),
            item(dir.join("sub").join("b.txt"), false),
        ];
        want.sort();
        assert_eq!(items, want);
        let (items, capped) = items_to_check(std::slice::from_ref(&dir), 2);
        assert!(capped);
        assert_eq!(items.len(), 2);
        // A file is itself only.
        let file = dir.join("a.txt");
        assert_eq!(
            items_to_check(std::slice::from_ref(&file), 100),
            (
                vec![Item {
                    path: file,
                    dir: false
                }],
                false
            )
        );
        remove(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn progress_is_told_and_a_stop_is_heard() {
        let dir = scratch("progress");
        let mut seen = Vec::new();
        let found = who_uses_with(std::slice::from_ref(&dir), &mut |done, total| {
            seen.push((done, total));
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(found.checked, 4);
        assert_eq!(seen.first(), Some(&(0, 4)));
        assert_eq!(seen.last(), Some(&(4, 4)));
        let stopped = who_uses_with(std::slice::from_ref(&dir), &mut |_, _| {
            ControlFlow::Break(())
        });
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
        remove(&dir);
    }

    #[test]
    fn critical_programs_and_this_app_are_not_ended() {
        let mut l = Locker {
            pid: std::process::id(),
            started: 0,
            name: "us".into(),
            service: None,
            kind: LockerKind::Window,
            windowed: true,
            exe: None,
        };
        assert!(l.is_us() && !l.can_end());
        assert!(end(&l).is_err());
        l.pid = u32::MAX - 3;
        l.kind = LockerKind::Critical;
        assert!(!l.can_end());
        assert!(end(&l).is_err());
    }

    /// A file this test holds open is found, with this process as its
    /// holder; once closed, nobody holds it.
    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn finds_the_process_holding_a_file() {
        let dir = scratch("held");
        let file = dir.join("a.txt");
        let held = std::fs::File::open(&file).unwrap();
        let found = who_uses(std::slice::from_ref(&file)).unwrap();
        assert_eq!(found.checked, 1);
        assert!(found.lockers.iter().all(|l| l.started != 0));
        let us: Vec<_> = found.lockers.iter().filter(|l| l.is_us()).collect();
        assert_eq!(us.len(), 1, "{:?}", found.lockers);
        assert!(us[0].exe.is_some());
        assert!(!us[0].can_end());
        // Asked about the folder, the file inside is found too.
        let found = who_uses(std::slice::from_ref(&dir)).unwrap();
        assert!(found.lockers.iter().any(|l| l.is_us()));
        drop(held);
        let found = who_uses(std::slice::from_ref(&file)).unwrap();
        assert!(
            !found.lockers.iter().any(|l| l.is_us()),
            "{:?}",
            found.lockers
        );
        remove(&dir);
    }

    /// A child process holding a file is found, closed by nothing (it has
    /// no window), and ended.
    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn ends_a_process_holding_a_file() {
        let dir = scratch("child");
        let file = dir.join("a.txt");
        // PowerShell opens the file and waits.
        let script = format!(
            "$f = [IO.File]::Open('{}', 'Open', 'Read', 'None'); Start-Sleep 60",
            file.display()
        );
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Kill(
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", &script])
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let mut found = Found::default();
        for _ in 0..100 {
            found = who_uses(std::slice::from_ref(&file)).unwrap();
            if found.lockers.iter().any(|l| l.pid == pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let l = found
            .lockers
            .iter()
            .find(|l| l.pid == pid)
            .unwrap_or_else(|| panic!("not found: {:?}", found.lockers))
            .clone();
        assert!(l.can_end());
        // An id that names another process (start time differs) is refused.
        let mut other = l.clone();
        other.started += 1;
        assert!(end(&other).is_err());
        end(&l).unwrap();
        let _ = child.0.wait();
        let found = who_uses(std::slice::from_ref(&file)).unwrap();
        assert!(!found.lockers.iter().any(|x| x.pid == l.pid));
        remove(&dir);
    }

    /// A program whose current folder is inside the one asked about (a
    /// terminal open there) is found, though it holds no file.
    #[cfg(windows)]
    #[test]
    fn finds_a_program_whose_current_folder_it_is() {
        let dir = scratch("cwd");
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Kill(
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", "Start-Sleep 60"])
                .current_dir(dir.join("sub"))
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let mut found = Found::default();
        for _ in 0..100 {
            found = who_uses(std::slice::from_ref(&dir)).unwrap();
            if found.lockers.iter().any(|l| l.pid == pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let l = found.lockers.iter().find(|l| l.pid == pid);
        let l = l.unwrap_or_else(|| panic!("not found: {:?}", found.lockers));
        assert!(l.name.eq_ignore_ascii_case("powershell.exe"), "{l:?}");
        // Our own handles on folders are left out.
        assert!(!found.lockers.iter().any(|l| l.is_us()));
        drop(child);
        remove(&dir);
    }
}
