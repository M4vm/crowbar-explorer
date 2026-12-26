//! File operations: copy, move, delete, rename, new folder and open, run one at a
//! time on a background thread.
//!
//! On Windows every operation goes through the shell, as in Explorer:
//! `IFileOperation` (Recycle Bin, conflict dialogs, UAC prompts and progress
//! dialogs come with it) and `ShellExecuteExW`. Elsewhere a small `std::fs`
//! fallback does the same jobs so the crate and its tests stay portable.
//!
//! The caller never waits: [`FileOps::submit`] queues an [`Op`] and returns its
//! id; progress arrives as [`OpEvent`]s on a channel, with `notify` called after
//! each one so a UI can wake up.

use crossbeam_channel::{Receiver, Sender};
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

/// Identifies one submitted operation in its events.
pub type OpId = u64;

/// One file operation. Paths may be verbatim (`\\?\`); they are converted for
/// the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Copy each source into the folder `dest`.
    Copy {
        sources: Vec<PathBuf>,
        dest: PathBuf,
    },
    /// Move each source into the folder `dest`.
    Move {
        sources: Vec<PathBuf>,
        dest: PathBuf,
    },
    /// Delete the items: to the Recycle Bin, or permanently.
    Delete { items: Vec<PathBuf>, recycle: bool },
    /// Give `item` a new name in the same folder.
    Rename { item: PathBuf, new_name: OsString },
    /// Create a folder called `name` in `parent`.
    NewFolder { parent: PathBuf, name: OsString },
    /// Create a file called `name` in `parent`: empty, or with what is in
    /// `template` (not on Windows, whose shell menu does it).
    NewFile {
        parent: PathBuf,
        name: OsString,
        template: Option<PathBuf>,
    },
    /// Open `item` with its default program (or the "Open with" dialog).
    Open { item: PathBuf },
    /// Move each `from` to exactly `to` (its folder and name): for undo and
    /// redo. An item no longer there is skipped.
    MoveTo { pairs: Vec<(PathBuf, PathBuf)> },
    /// Rename each `from` to `to`, never replacing; a swap or a chain goes
    /// through a temporary name (`rename::apply`). For undo and redo.
    Renames { pairs: Vec<(PathBuf, PathBuf)> },
    /// Put items back from the Recycle Bin, each at the path it had.
    Restore { items: Vec<(BinItem, PathBuf)> },
    /// Put items shown in a trash (on Linux in its `files/`, on Windows in
    /// its folder in `$Recycle.Bin`) back where each says it was.
    PutBack { items: Vec<PathBuf> },
    /// Delete everything in the trash shown as `folder` for good. The caller
    /// asks first: nothing more is asked.
    EmptyTrash { folder: PathBuf },
    /// Open `items` with `app` ("Open with"; Linux).
    OpenWith {
        app: crate::apps::App,
        items: Vec<PathBuf>,
    },
    /// Open the user's terminal in `folder` (Linux).
    Terminal { folder: PathBuf },
    /// What was answered to [`OpEvent::AskRun`] (Linux).
    Run { item: PathBuf, how: How },
}

/// What to do with a program or a script that may be executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// Open it in its default program, as a text.
    Open,
    Run,
    /// Run it in the user's terminal, which stays until Enter.
    Terminal,
}

/// An item in the Recycle Bin: the file that holds it there (`$R…` in
/// `$Recycle.Bin`; on Linux, in the trash's `files/`), enough to find it
/// and put it back.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub struct BinItem(PathBuf);

#[derive(Debug)]
pub enum OpEvent {
    /// The operation left the queue and is running.
    Started(OpId),
    /// The operation created, moved or renamed an item; `path` is its final
    /// path (after any "- Copy" or conflict renaming), so a UI can select it,
    /// and `from` what it came from (none for a new folder).
    Created {
        id: OpId,
        from: Option<PathBuf>,
        path: PathBuf,
    },
    /// `from` went to the Recycle Bin, as `bin`.
    Recycled {
        id: OpId,
        from: PathBuf,
        bin: BinItem,
    },
    /// [`Op::Open`] met a program or a script that may be executed (Linux)
    /// and did nothing: ask whether to run it, then send [`Op::Run`].
    AskRun {
        item: PathBuf,
        /// What the desktop calls this kind of program ("Executable"); none
        /// for a script, which can be opened as a text too.
        program: Option<String>,
    },
    /// The operation ended. A user who cancels gets `ErrorKind::Interrupted`.
    Finished { id: OpId, result: io::Result<()> },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OpsOptions {
    /// The window that owns the shell's dialogs (an `HWND` on Windows), or 0.
    pub owner: isize,
    /// No progress, confirmation or error dialogs, and conflicts overwrite.
    /// For tests and automation, never for a user's files.
    pub quiet: bool,
}

type Notify = Arc<dyn Fn() + Send + Sync>;

/// The file-operations thread. Dropping it lets the thread finish the current
/// operation (which may be showing a dialog) and exit; queued ones are dropped.
pub struct FileOps {
    jobs: Sender<(OpId, Op)>,
    events: Receiver<OpEvent>,
    next_id: OpId,
}

impl FileOps {
    pub fn spawn(
        options: OpsOptions,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let (jobs_tx, jobs_rx) = crossbeam_channel::unbounded::<(OpId, Op)>();
        let (events_tx, events_rx) = crossbeam_channel::unbounded();
        let notify: Notify = Arc::new(notify);
        thread::Builder::new()
            .name("crowbar-fileops".into())
            .spawn(move || worker(options, &jobs_rx, &events_tx, &notify))?;
        Ok(Self {
            jobs: jobs_tx,
            events: events_rx,
            next_id: 1,
        })
    }

    /// Queues `op` and returns its id at once.
    pub fn submit(&mut self, op: Op) -> OpId {
        let id = self.next_id;
        self.next_id += 1;
        // The worker only stops when `self.jobs` is dropped, so this cannot fail
        // unless the thread died; its Finished event is then simply never sent.
        let _ = self.jobs.send((id, op));
        id
    }

    pub fn events(&self) -> &Receiver<OpEvent> {
        &self.events
    }
}

fn worker(
    options: OpsOptions,
    jobs: &Receiver<(OpId, Op)>,
    events: &Sender<OpEvent>,
    notify: &Notify,
) {
    let send = |event: OpEvent| {
        if events.send(event).is_ok() {
            notify();
        }
    };
    #[cfg(windows)]
    let com = shell::Com::init();
    for (id, op) in jobs {
        send(OpEvent::Started(id));
        if let Op::Renames { pairs } = &op {
            let result = renames(id, pairs, &send);
            send(OpEvent::Finished { id, result });
            continue;
        }
        #[cfg(windows)]
        let result = match &com {
            Ok(_) => shell::run(id, &op, options, events, notify),
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!("COM is not available: {e}"),
            )),
        };
        #[cfg(not(windows))]
        let result = portable::run(id, &op, options, &send);
        send(OpEvent::Finished { id, result });
    }
}

/// `Op::Renames`: the same on every platform (no shell).
fn renames(id: OpId, pairs: &[(PathBuf, PathBuf)], send: &dyn Fn(OpEvent)) -> io::Result<()> {
    let mut first = None;
    for result in crate::rename::apply(pairs) {
        match result {
            Ok(done) => send(OpEvent::Created {
                id,
                from: Some(done.from),
                path: done.to,
            }),
            Err(e) => {
                first.get_or_insert(e);
            }
        }
    }
    first.map_or(Ok(()), Err)
}

#[cfg(windows)]
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

/// The path as the shell wants it: without a `\\?\` prefix (the shell parses
/// display names, which do not use it).
#[cfg(windows)]
pub fn shell_path(path: &std::path::Path) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let unc: Vec<u16> = r"\\?\UNC\".encode_utf16().collect();
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    if wide.starts_with(&unc) {
        let mut out: Vec<u16> = r"\\".encode_utf16().collect();
        out.extend_from_slice(&wide[unc.len()..]);
        PathBuf::from(OsString::from_wide(&out))
    } else if wide.starts_with(&verbatim) {
        PathBuf::from(OsString::from_wide(&wide[verbatim.len()..]))
    } else {
        path.to_path_buf()
    }
}

#[cfg(windows)]
mod shell {
    use super::{cancelled, shell_path, BinItem, Notify, Op, OpEvent, OpId, OpsOptions};
    use crate::recycle_bin;
    use crossbeam_channel::Sender;
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use windows::core::{implement, Ref, HRESULT, PCWSTR};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::{
        BHID_EnumItems, BHID_SFUIObject, FileOperation, IContextMenu, IEnumShellItems,
        IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
        SHCreateItemFromParsingName, SHEmptyRecycleBinW, ShellExecuteExW, CMF_NORMAL,
        CMINVOKECOMMANDINFO, COPYENGINE_E_USER_CANCELLED, FILEOPERATION_FLAGS,
        FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOCONFIRMMKDIR, FOF_NOERRORUI,
        FOF_RENAMEONCOLLISION, FOF_SILENT, FOF_WANTNUKEWARNING, SEE_MASK_FLAG_NO_UI,
        SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI,
        SHERB_NOSOUND, SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{CreatePopupMenu, DestroyMenu, SW_SHOWNORMAL};

    /// COM initialized as a single-threaded apartment for this thread (the
    /// shell's copy engine and dialogs need one).
    pub struct Com;

    impl Com {
        pub fn init() -> io::Result<Self> {
            // SAFETY: called once on the worker thread, which owns the apartment
            // until `Com` is dropped at the end of that thread.
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
                .ok()?;
            Ok(Self)
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: balances the successful CoInitializeEx in `init`, on the same thread.
            unsafe { CoUninitialize() };
        }
    }

    pub fn run(
        id: OpId,
        op: &Op,
        options: OpsOptions,
        events: &Sender<OpEvent>,
        notify: &Notify,
    ) -> io::Result<()> {
        if let Op::Open { item } = op {
            return open(item, options);
        }
        if let Op::Restore { items } = op {
            return restore(id, items, options, events, notify);
        }
        if let Op::PutBack { items } = op {
            let origin = |item: &PathBuf| {
                let to = recycle_bin::origin(item)?;
                Ok((BinItem(shell_path(item)), to))
            };
            let items = items.iter().map(origin).collect::<io::Result<Vec<_>>>()?;
            return restore(id, &items, options, events, notify);
        }
        if let Op::EmptyTrash { folder } = op {
            return empty(folder, options);
        }
        // In the bin there is only deleting for good, which the caller asks
        // about: the shell would, with the name the file has in there.
        if let Op::Delete { items, .. } = op {
            if !items.is_empty() && items.iter().all(|i| recycle_bin::bin_of(i).is_some()) {
                let mut first = None;
                for item in items {
                    if let Err(e) = recycle_bin::erase(item) {
                        first.get_or_insert(e);
                    }
                }
                return first.map_or(Ok(()), Err);
            }
        }
        if matches!(
            op,
            Op::NewFile { .. } | Op::OpenWith { .. } | Op::Terminal { .. } | Op::Run { .. }
        ) {
            // The shell's own menu does these on Windows.
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "use the shell menu",
            ));
        }
        // SAFETY: COM is initialized on this thread (see `Com`).
        let fo: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }?;
        let mut flags = FOF_NOCONFIRMMKDIR | FOF_ALLOWUNDO;
        if let Op::Delete { recycle, .. } = op {
            flags = if *recycle {
                // Asks before it deletes for good what cannot go into the
                // bin: too big for it, or on a drive without one.
                flags | FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING
            } else {
                FILEOPERATION_FLAGS(flags.0 & !FOF_ALLOWUNDO.0)
            };
        }
        // Copying into the item's own folder makes "name - Copy", as Explorer
        // does; without this flag the shell fails with COPYENGINE_E_SAME_FILE.
        // A new folder whose name is taken becomes "New folder (2)".
        match op {
            Op::Copy { sources, dest }
                if sources.iter().any(|s| s.parent() == Some(dest.as_path())) =>
            {
                flags |= FOF_RENAMEONCOLLISION;
            }
            Op::NewFolder { .. } => flags |= FOF_RENAMEONCOLLISION,
            _ => {}
        }
        if options.quiet {
            flags = FILEOPERATION_FLAGS(flags.0 & !FOF_WANTNUKEWARNING.0);
            flags |= FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOERRORUI;
        }
        // Copies and moves report every nested item too; only those created
        // directly in the destinations are results to select.
        let mut tops = Vec::new();
        let dests: Vec<&Path> = match op {
            Op::Copy { dest, .. } | Op::Move { dest, .. } => vec![dest.as_path()],
            Op::MoveTo { pairs } => pairs.iter().filter_map(|(_, to)| to.parent()).collect(),
            _ => Vec::new(),
        };
        for dest in dests {
            if let Some(top) = item_path(&item(dest)?) {
                if !tops.contains(&top) {
                    tops.push(top);
                }
            }
        }
        let first_error = Arc::new(Mutex::new(None));
        let sink: IFileOperationProgressSink = Sink {
            id,
            events: events.clone(),
            notify: Arc::clone(notify),
            first_error: Arc::clone(&first_error),
            tops,
        }
        .into();
        // SAFETY: `fo` is a live IFileOperation on this STA thread; every
        // argument outlives the call that takes it.
        let (cookie, performed, aborted) = unsafe {
            fo.SetOperationFlags(flags)?;
            if options.owner != 0 {
                fo.SetOwnerWindow(HWND(options.owner as *mut _))?;
            }
            // Nothing left to do (every item is gone): done.
            if queue(&fo, op)? == 0 {
                return Ok(());
            }
            let cookie = fo.Advise(&sink)?;
            let performed = fo.PerformOperations();
            let aborted = fo.GetAnyOperationsAborted().is_ok_and(|b| b.as_bool());
            (cookie, performed, aborted)
        };
        // SAFETY: `cookie` came from Advise on this same object.
        let _ = unsafe { fo.Unadvise(cookie) };
        let user_cancelled =
            |hr: HRESULT| hr == COPYENGINE_E_USER_CANCELLED || hr == ERROR_CANCELLED.to_hresult();
        match performed {
            Err(e) if user_cancelled(e.code()) => Err(cancelled()),
            Err(e) => Err(e.into()),
            Ok(()) => match first_error.lock().ok().and_then(|g| *g) {
                Some(hr) if user_cancelled(hr) => Err(cancelled()),
                Some(hr) => Err(windows::core::Error::from(hr).into()),
                None if aborted => Err(cancelled()),
                None => Ok(()),
            },
        }
    }

    /// Adds the items of `op` to `fo`; the shell runs them all in one go.
    /// Returns how many were added.
    ///
    /// # Safety
    /// `fo` must be a live IFileOperation on the current STA thread.
    unsafe fn queue(fo: &IFileOperation, op: &Op) -> io::Result<usize> {
        let mut added = 0;
        // SAFETY: as documented; every wide string lives until its call returns.
        unsafe {
            match op {
                Op::Copy { sources, dest } => {
                    let dest = item(dest)?;
                    for source in sources {
                        fo.CopyItem(&item(source)?, &dest, PCWSTR::null(), None)?;
                        added += 1;
                    }
                }
                Op::Move { sources, dest } => {
                    let dest = item(dest)?;
                    for source in sources {
                        fo.MoveItem(&item(source)?, &dest, PCWSTR::null(), None)?;
                        added += 1;
                    }
                }
                // Items gone already are skipped: nothing to delete.
                Op::Delete { items, .. } => {
                    for path in items {
                        if let Ok(it) = item(path) {
                            fo.DeleteItem(&it, None)?;
                            added += 1;
                        }
                    }
                }
                Op::MoveTo { pairs } => {
                    for (from, to) in pairs {
                        let Ok(source) = item(from) else {
                            continue;
                        };
                        let (dest, name) = place(to)?;
                        fo.MoveItem(&source, &dest, PCWSTR(name.as_ptr()), None)?;
                        added += 1;
                    }
                }

                Op::Rename {
                    item: path,
                    new_name,
                } => {
                    let name = wide(new_name);
                    fo.RenameItem(&item(path)?, PCWSTR(name.as_ptr()), None)?;
                    added += 1;
                }
                Op::NewFolder { parent, name } => {
                    let name = wide(name);
                    fo.NewItem(
                        &item(parent)?,
                        FILE_ATTRIBUTE_DIRECTORY.0,
                        PCWSTR(name.as_ptr()),
                        PCWSTR::null(),
                        None,
                    )?;
                    added += 1;
                }
                // Run elsewhere: `open`, `restore`, `empty` and `renames`.
                Op::Open { .. }
                | Op::Restore { .. }
                | Op::PutBack { .. }
                | Op::EmptyTrash { .. }
                | Op::Renames { .. }
                | Op::NewFile { .. }
                | Op::OpenWith { .. }
                | Op::Terminal { .. }
                | Op::Run { .. } => {}
            }
        }
        Ok(added)
    }

    /// Each item back from the Recycle Bin by the bin's own Restore command:
    /// moving its file out would leave the bin listing it. The bin puts it
    /// where it was (asking on a conflict), so `to` is only for the report.
    fn restore(
        id: OpId,
        items: &[(BinItem, PathBuf)],
        options: OpsOptions,
        events: &Sender<OpEvent>,
        notify: &Notify,
    ) -> io::Result<()> {
        let mut listed = bin_items()?;
        let mut first = None;
        for (bin, to) in items {
            let at = listed
                .iter()
                .position(|(file, _)| file.as_os_str().eq_ignore_ascii_case(bin.0.as_os_str()));
            let found = at.map(|at| listed.swap_remove(at).1).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "it is no longer in the Recycle Bin",
                )
            });
            match found.and_then(|item| undelete(&item, options)) {
                Ok(()) => {
                    if events
                        .send(OpEvent::Created {
                            id,
                            from: None,
                            path: to.clone(),
                        })
                        .is_ok()
                    {
                        notify();
                    }
                }
                Err(e) => {
                    first.get_or_insert(e);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Empties `bin`, this user's Recycle Bin on its drive, without asking.
    fn empty(bin: &Path, options: OpsOptions) -> io::Result<()> {
        // The shell is told the drive, and empties this user's bin on it: it
        // must be the one that was shown.
        let root = bin
            .ancestors()
            .last()
            .filter(|_| recycle_bin::bin_of(bin) == Some(bin));
        let root = root.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not your Recycle Bin", bin.display()),
            )
        })?;
        // Emptying an empty one is an error to the shell.
        if !recycle_bin::has_items(bin) {
            return Ok(());
        }
        let root = wide(shell_path(root).as_os_str());
        let mut flags = SHERB_NOCONFIRMATION;
        if options.quiet {
            flags |= SHERB_NOPROGRESSUI | SHERB_NOSOUND;
        }
        let owner = (options.owner != 0).then_some(HWND(options.owner as *mut _));
        // SAFETY: `root` is NUL-terminated and lives until the call returns.
        let done = unsafe { SHEmptyRecycleBinW(owner, PCWSTR(root.as_ptr()), flags) };
        match done {
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Err(cancelled()),
            Err(e) => Err(e.into()),
            Ok(()) if recycle_bin::has_items(bin) => {
                Err(io::Error::other("some items could not be deleted"))
            }
            Ok(()) => Ok(()),
        }
    }

    /// Runs the "undelete" command of a Recycle Bin item.
    fn undelete(item: &IShellItem, options: OpsOptions) -> io::Result<()> {
        // SAFETY: a plain COM call on a live item; no bind context.
        let menu: IContextMenu = unsafe { item.BindToHandler(None, &BHID_SFUIObject) }?;
        // SAFETY: a menu we create, fill and destroy here; its ids are ours;
        // the verb is a static string.
        unsafe {
            let popup = CreatePopupMenu()?;
            let filled = menu.QueryContextMenu(popup, 0, 1, 0x7FFF, CMF_NORMAL).ok();
            let info = CMINVOKECOMMANDINFO {
                cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
                // CMIC_MASK_FLAG_NO_UI has the same value as SEE_MASK_FLAG_NO_UI.
                fMask: if options.quiet {
                    SEE_MASK_FLAG_NO_UI
                } else {
                    0
                },
                hwnd: HWND(options.owner as *mut _),
                lpVerb: windows::core::s!("undelete"),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let ran = filled.and_then(|()| menu.InvokeCommand(&info));
            let _ = DestroyMenu(popup);
            match ran {
                Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Err(cancelled()),
                Err(e) if e.code() == COPYENGINE_E_USER_CANCELLED => Err(cancelled()),
                ran => Ok(ran?),
            }
        }
    }

    /// The folder `to` goes into, and its name there (NUL-terminated).
    fn place(to: &Path) -> io::Result<(IShellItem, Vec<u16>)> {
        let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no folder or name",
            ));
        };
        Ok((item(parent)?, wide(name)))
    }

    /// The Recycle Bin's items, each with the file that holds it.
    fn bin_items() -> io::Result<Vec<(PathBuf, IShellItem)>> {
        // SAFETY: a NUL-terminated literal; no bind context.
        let bin: IShellItem = unsafe {
            SHCreateItemFromParsingName(windows::core::w!("shell:RecycleBinFolder"), None)
        }?;
        // SAFETY: a plain COM call on a live item; no bind context.
        let items: IEnumShellItems = unsafe { bin.BindToHandler(None, &BHID_EnumItems) }?;
        let mut out = Vec::new();
        loop {
            let mut next = [None];
            // SAFETY: a one-slot array; the shell fills it or returns S_FALSE.
            let got = unsafe { items.Next(&mut next, None) };
            match next[0].take() {
                Some(item) if got.is_ok() => {
                    if let Some(file) = item_path(&item) {
                        out.push((file, item));
                    }
                }
                _ => break,
            }
        }
        Ok(out)
    }

    fn open(path: &Path, options: OpsOptions) -> io::Result<()> {
        let file = wide(shell_path(path).as_os_str());
        let dir = path.parent().map(|p| wide(shell_path(p).as_os_str()));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            // Wait for the launch on this thread (it may go async otherwise and
            // outlive our strings); no error dialogs in quiet mode.
            fMask: SEE_MASK_NOASYNC
                | if options.quiet {
                    SEE_MASK_FLAG_NO_UI
                } else {
                    0
                },
            hwnd: HWND(options.owner as *mut _),
            lpFile: PCWSTR(file.as_ptr()),
            lpDirectory: dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        // SAFETY: `info` and the strings it points to outlive the call, and
        // SEE_MASK_NOASYNC keeps the shell from using them after it returns.
        match unsafe { ShellExecuteExW(&mut info) } {
            // The user closed the "Open with" dialog or a UAC prompt.
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Err(cancelled()),
            result => Ok(result?),
        }
    }

    /// The shell item for `path`.
    fn item(path: &Path) -> io::Result<IShellItem> {
        let name = wide(shell_path(path).as_os_str());
        // SAFETY: `name` is NUL-terminated and lives until the call returns.
        Ok(unsafe { SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None) }?)
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// The file-system path of a shell item.
    fn item_path(item: &IShellItem) -> Option<PathBuf> {
        // SAFETY: GetDisplayName returns a CoTaskMemAlloc'd string that we copy
        // and then free exactly once.
        unsafe {
            let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = PathBuf::from(OsString::from_wide(name.as_wide()));
            CoTaskMemFree(Some(name.0 as *const _));
            Some(path)
        }
    }

    /// Reports the final path of each created or renamed item, and remembers
    /// the first per-item failure (the shell may still return S_OK overall).
    #[implement(IFileOperationProgressSink)]
    struct Sink {
        id: OpId,
        events: Sender<OpEvent>,
        notify: Notify,
        first_error: Arc<Mutex<Option<HRESULT>>>,
        /// For copies and moves: the destination folders, as the shell names
        /// them.
        tops: Vec<PathBuf>,
    }

    impl Sink {
        fn send(&self, event: OpEvent) {
            if self.events.send(event).is_ok() {
                (self.notify)();
            }
        }

        /// Remembers a failure, or reports what `from` became.
        fn report(&self, hr: HRESULT, from: Option<&IShellItem>, created: Option<&IShellItem>) {
            if hr.is_err() {
                if let Ok(mut first) = self.first_error.lock() {
                    first.get_or_insert(hr);
                }
                return;
            }
            if let Some(path) = created.and_then(item_path) {
                let from = from.and_then(item_path);
                self.send(OpEvent::Created {
                    id: self.id,
                    from,
                    path,
                });
            }
        }

        /// `report` for an item created in `dest`, skipped unless `dest` is
        /// one of the operation's own destinations (failures always count).
        fn report_in(
            &self,
            dest: Option<&IShellItem>,
            hr: HRESULT,
            from: Option<&IShellItem>,
            created: Option<&IShellItem>,
        ) {
            let nested = !self.tops.is_empty()
                && !dest
                    .and_then(item_path)
                    .is_some_and(|d| self.tops.contains(&d));
            self.report(hr, from, if nested { None } else { created });
        }
    }

    #[allow(non_snake_case)]
    impl IFileOperationProgressSink_Impl for Sink_Impl {
        fn StartOperations(&self) -> windows::core::Result<()> {
            Ok(())
        }
        fn FinishOperations(&self, _: HRESULT) -> windows::core::Result<()> {
            Ok(())
        }
        fn PreRenameItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn PostRenameItem(
            &self,
            _: u32,
            from: Ref<IShellItem>,
            _: &PCWSTR,
            hr: HRESULT,
            created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            self.report(hr, from.as_ref(), created.as_ref());
            Ok(())
        }
        fn PreMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn PostMoveItem(
            &self,
            _: u32,
            from: Ref<IShellItem>,
            dest: Ref<IShellItem>,
            _: &PCWSTR,
            hr: HRESULT,
            created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            self.report_in(dest.as_ref(), hr, from.as_ref(), created.as_ref());
            Ok(())
        }
        fn PreCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn PostCopyItem(
            &self,
            _: u32,
            from: Ref<IShellItem>,
            dest: Ref<IShellItem>,
            _: &PCWSTR,
            hr: HRESULT,
            created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            self.report_in(dest.as_ref(), hr, from.as_ref(), created.as_ref());
            Ok(())
        }
        fn PreDeleteItem(&self, _: u32, _: Ref<IShellItem>) -> windows::core::Result<()> {
            Ok(())
        }
        fn PostDeleteItem(
            &self,
            _: u32,
            from: Ref<IShellItem>,
            hr: HRESULT,
            created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            // The "created" item of a delete is its Recycle Bin entry: not a
            // result to select, but what an undo puts back.
            self.report(hr, None, None);
            if hr.is_ok() {
                let from = from.as_ref().and_then(item_path);
                let bin = created.as_ref().and_then(item_path).map(BinItem);
                if let (Some(from), Some(bin)) = (from, bin) {
                    self.send(OpEvent::Recycled {
                        id: self.id,
                        from,
                        bin,
                    });
                }
            }
            Ok(())
        }
        fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
            Ok(())
        }
        fn PostNewItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: &PCWSTR,
            _: u32,
            hr: HRESULT,
            created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            self.report(hr, None, created.as_ref());
            Ok(())
        }
        fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> {
            Ok(())
        }
        fn ResetTimer(&self) -> windows::core::Result<()> {
            Ok(())
        }
        fn PauseTimer(&self) -> windows::core::Result<()> {
            Ok(())
        }
        fn ResumeTimer(&self) -> windows::core::Result<()> {
            Ok(())
        }
    }
}

/// `std::fs` stand-ins for platforms without the Windows shell: no conflict
/// renaming (an existing target is an error). On Linux the freedesktop
/// trash stands in for the Recycle Bin and `xdg-open` opens files; elsewhere
/// neither is there.
#[cfg(not(windows))]
mod portable {
    #[cfg(target_os = "linux")]
    use super::{BinItem, How};
    use super::{Op, OpEvent, OpId, OpsOptions};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    pub fn run(id: OpId, op: &Op, _: OpsOptions, send: &dyn Fn(OpEvent)) -> io::Result<()> {
        let created = |from: Option<&Path>, path: PathBuf| {
            send(OpEvent::Created {
                id,
                from: from.map(Path::to_path_buf),
                path,
            })
        };
        may_run(op, crate::is_root())?;
        match op {
            Op::Copy { sources, dest } => {
                for source in sources {
                    let target = into(dest, source)?;
                    copy_tree(source, &target)?;
                    created(Some(source), target);
                }
            }
            Op::Move { sources, dest } => {
                for source in sources {
                    let target = into(dest, source)?;
                    crate::queue::rename_no_replace(source, &target)?;
                    created(Some(source), target);
                }
            }
            // Same drive only, as `fs::rename` is; never replacing.
            Op::MoveTo { pairs } => {
                for (from, to) in pairs {
                    if fs::symlink_metadata(from).is_err() {
                        continue; // gone already
                    }
                    crate::queue::rename_no_replace(from, to)?;
                    created(Some(from), to.clone());
                }
            }
            #[cfg(target_os = "linux")]
            Op::Restore { items } => {
                for (BinItem(bin), to) in items {
                    if fs::symlink_metadata(bin).is_err() {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "it is no longer in the trash",
                        ));
                    }
                    crate::trash::restore(bin, to)?;
                    created(None, to.clone());
                }
            }
            #[cfg(target_os = "linux")]
            Op::Delete {
                items,
                recycle: true,
            } => {
                for item in items {
                    if fs::symlink_metadata(item).is_err() {
                        continue; // gone already
                    }
                    let bin = crate::trash::trash(item)?;
                    send(OpEvent::Recycled {
                        id,
                        from: item.clone(),
                        bin: BinItem(bin),
                    });
                }
            }
            #[cfg(target_os = "linux")]
            Op::PutBack { items } => {
                for item in items {
                    let to = crate::trash::put_back(item)?;
                    created(None, to);
                }
            }
            #[cfg(target_os = "linux")]
            Op::EmptyTrash { folder } => crate::trash::empty(folder)?,
            #[cfg(not(target_os = "linux"))]
            Op::Restore { .. }
            | Op::PutBack { .. }
            | Op::EmptyTrash { .. }
            | Op::Delete { recycle: true, .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no Recycle Bin on this platform",
                ));
            }
            Op::Delete {
                items,
                recycle: false,
            } => {
                for item in items {
                    erase(item)?;
                }
            }
            Op::Rename { item, new_name } => {
                let target = item.with_file_name(new_name);
                crate::queue::rename_no_replace(item, &target)?;
                created(Some(item), target);
            }
            Op::NewFolder { parent, name } => {
                // Like the shell: a taken name becomes "name (2)", "name (3)"...
                let mut target = parent.join(name);
                let mut n = 2;
                while let Err(e) = fs::create_dir(&target) {
                    if e.kind() != io::ErrorKind::AlreadyExists {
                        return Err(e);
                    }
                    let mut numbered = name.clone();
                    numbered.push(format!(" ({n})"));
                    target = parent.join(numbered);
                    n += 1;
                }
                created(None, target);
            }
            Op::NewFile {
                parent,
                name,
                template,
            } => created(None, new_file(parent, name, template.as_deref())?),
            // Run by the worker itself.
            Op::Renames { .. } => {}
            #[cfg(target_os = "linux")]
            Op::Open { item } if is_script(item) => send(OpEvent::AskRun {
                item: item.clone(),
                program: None,
            }),
            #[cfg(target_os = "linux")]
            Op::Open { item } if is_program(item) => {
                may_execute(item)?;
                send(OpEvent::AskRun {
                    item: item.clone(),
                    program: Some(crate::apps::type_name(item)),
                });
            }
            #[cfg(target_os = "linux")]
            Op::Open { item } => open(item)?,
            #[cfg(target_os = "linux")]
            Op::Run { item, how } => match how {
                How::Open => open(item)?,
                How::Run => crate::apps::spawn(&[item.into()], item.parent())?,
                How::Terminal => crate::apps::run_in_terminal(item)?,
            },
            #[cfg(target_os = "linux")]
            Op::OpenWith { app, items } => crate::apps::launch(app, items)?,
            #[cfg(target_os = "linux")]
            Op::Terminal { folder } => crate::apps::open_terminal(folder)?,
            #[cfg(not(target_os = "linux"))]
            Op::OpenWith { .. } | Op::Terminal { .. } | Op::Run { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "needs the Linux desktop",
                ));
            }
            #[cfg(not(target_os = "linux"))]
            Op::Open { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "opening files needs the Windows shell",
                ));
            }
        }
        Ok(())
    }

    /// Makes a file in `parent`, empty or with `template`'s contents, and
    /// says where; a taken name becomes "name (2).txt". Never replaces one.
    fn new_file(
        parent: &Path,
        name: &std::ffi::OsStr,
        template: Option<&Path>,
    ) -> io::Result<PathBuf> {
        // Opened first: without it no file is made.
        let mut source = template.map(crate::open_regular).transpose()?;
        let mut target = parent.join(name);
        let mut n = 2;
        let mut file = loop {
            match fs::File::create_new(&target) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let name = Path::new(name);
                    let mut numbered = name.file_stem().unwrap_or_default().to_owned();
                    numbered.push(format!(" ({n})"));
                    if let Some(ext) = name.extension() {
                        numbered.push(".");
                        numbered.push(ext);
                    }
                    target = parent.join(numbered);
                    n += 1;
                }
                made => break made?,
            }
        };
        if let Some(source) = &mut source {
            if let Err(e) = io::copy(source, &mut file) {
                // Ours, made just above, and only half there.
                let _ = fs::remove_file(&target);
                return Err(e);
            }
        }
        Ok(target)
    }

    /// As root, no program is started: it would run as root too.
    fn may_run(op: &Op, root: bool) -> io::Result<()> {
        let starts = matches!(
            op,
            Op::Open { .. } | Op::OpenWith { .. } | Op::Terminal { .. } | Op::Run { .. }
        );
        if root && starts {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "programs are not started from a root window",
            ));
        }
        Ok(())
    }

    #[cfg(all(test, target_os = "linux"))]
    #[test]
    fn programs_run_only_when_allowed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("crowbar-run-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let elf = |name: &str, kind: u8| {
            let mut head = b"\x7fELF\x02\x01\x01".to_vec();
            head.resize(16, 0);
            head.extend([kind, 0]);
            let path = dir.join(name);
            fs::write(&path, head).unwrap();
            path
        };
        assert!(is_program(&elf("tool.x86_64", 2)) && is_program(&elf("pie", 3)));
        assert!(!is_program(&elf("a.o", 1)));
        assert!(!is_program(&elf("liba.so", 3)) && !is_program(&elf("liba.so.1.2", 3)));
        assert!(!is_program(&dir));
        let text = dir.join("run.sh");
        fs::write(&text, "#!/bin/sh\necho a longer script\n").unwrap();
        assert!(!is_program(&text) && !is_script(&text));
        fs::set_permissions(&text, fs::Permissions::from_mode(0o755)).unwrap();
        // It is asked about, and run only once that is answered.
        fs::write(&text, "#!/bin/sh\necho ran > made-here\n").unwrap();
        let asked = std::cell::Cell::new(false);
        let go = |op: Op| {
            run(1, &op, OpsOptions::default(), &|e| {
                asked.set(matches!(e, OpEvent::AskRun { .. }));
            })
        };
        go(Op::Open { item: text.clone() }).unwrap();
        assert!(asked.get());
        let how = How::Run;
        go(Op::Run { item: text, how }).unwrap();
        let start = std::time::Instant::now();
        while !dir.join("made-here").exists() {
            assert!(start.elapsed().as_secs() < 10, "the script did not run");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // A program: refused without the permission, else asked about too.
        let tool = dir.join("true");
        fs::copy("/usr/bin/true", &tool).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o644)).unwrap();
        let refused = go(Op::Open { item: tool.clone() }).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        asked.set(false);
        go(Op::Open { item: tool.clone() }).unwrap();
        assert!(asked.get());
        let how = How::Run;
        go(Op::Run { item: tool, how }).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(test)]
    #[test]
    fn root_starts_no_programs() {
        let item = PathBuf::from("/x");
        let open = Op::Open { item: item.clone() };
        let terminal = Op::Terminal { folder: item };
        assert!(may_run(&open, true).is_err());
        assert!(may_run(&terminal, true).is_err());
        assert!(may_run(&open, false).is_ok());
        let copy = Op::Copy {
            sources: Vec::new(),
            dest: PathBuf::from("/y"),
        };
        assert!(may_run(&copy, true).is_ok());
    }

    /// Deletes `item` for good. Out of the trash, its record goes too.
    #[cfg(target_os = "linux")]
    fn erase(item: &Path) -> io::Result<()> {
        crate::trash::erase(item)
    }

    #[cfg(not(target_os = "linux"))]
    fn erase(item: &Path) -> io::Result<()> {
        match fs::symlink_metadata(item) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(item),
            Ok(_) => fs::remove_file(item),
            Err(_) => Ok(()), // gone already
        }
    }

    /// Whether `item` is a compiled program (an ELF file, AppImages too).
    /// Libraries are of the same kind, so their names tell them apart.
    #[cfg(target_os = "linux")]
    fn is_program(item: &Path) -> bool {
        use std::io::Read;
        let name = item.file_name().unwrap_or_default().to_string_lossy();
        if name.ends_with(".so") || name.contains(".so.") {
            return false;
        }
        let mut head = [0u8; 18];
        let read = crate::open_regular(item).and_then(|mut f| f.read_exact(&mut head));
        if read.is_err() || !head.starts_with(b"\x7fELF") {
            return false;
        }
        let kind = [head[16], head[17]];
        let kind = match head[5] {
            2 => u16::from_be_bytes(kind),
            _ => u16::from_le_bytes(kind),
        };
        // ET_EXEC, ET_DYN; not object files or core dumps.
        matches!(kind, 2 | 3)
    }

    /// Whether `item` is a script (`#!`) that may be executed.
    #[cfg(target_os = "linux")]
    fn is_script(item: &Path) -> bool {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let runs = |f: &fs::File| {
            f.metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
        };
        let mut head = [0u8; 2];
        crate::open_regular(item).is_ok_and(|mut f| runs(&f) && f.read_exact(&mut head).is_ok())
            && head == *b"#!"
    }

    /// Why the program `item` cannot run, if nobody may execute it.
    #[cfg(target_os = "linux")]
    fn may_execute(item: &Path) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(item)?.permissions().mode() & 0o111 != 0 {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "this program is not allowed to run; to allow it, tick Execute in \
             Properties, Permissions",
        ))
    }

    /// Opens `item` in its default program through `xdg-open`, which the
    /// desktop provides. Not waited for: a thread reaps it.
    ///
    /// Not for programs: KDE's `xdg-open` refuses to start them.
    #[cfg(target_os = "linux")]
    fn open(item: &Path) -> io::Result<()> {
        use std::process::{Command, Stdio};
        let mut child = Command::new("xdg-open")
            .arg(item)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("cannot run xdg-open: {e}")))?;
        std::thread::spawn(move || child.wait());
        Ok(())
    }

    /// `dest/<source's name>`, which must not exist yet.
    fn into(dest: &Path, source: &Path) -> io::Result<PathBuf> {
        let name = source
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
        let target = dest.join(name);
        // A broken link is something too: a copy would be written through it.
        if fs::symlink_metadata(&target).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(target)
    }

    fn copy_tree(source: &Path, target: &Path) -> io::Result<()> {
        if fs::symlink_metadata(source)?.is_dir() {
            fs::create_dir(target)?;
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                copy_tree(&entry.path(), &target.join(entry.file_name()))?;
            }
        } else {
            fs::copy(source, target)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    /// A fresh scratch folder under the temp dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("crowbar-ops-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn quiet_ops() -> FileOps {
        FileOps::spawn(
            OpsOptions {
                owner: 0,
                quiet: true,
            },
            || {},
        )
        .unwrap()
    }

    /// Runs `op` and returns the created paths and the result.
    fn run(ops: &mut FileOps, op: Op) -> (Vec<PathBuf>, io::Result<()>) {
        let id = ops.submit(op);
        let mut created = Vec::new();
        loop {
            match ops
                .events()
                .recv_timeout(Duration::from_secs(30))
                .expect("operation timed out")
            {
                OpEvent::Started(started) => assert_eq!(started, id),
                OpEvent::AskRun { item, .. } => panic!("asked about {item:?}"),
                OpEvent::Created { id: of, path, .. } => {
                    assert_eq!(of, id);
                    created.push(path);
                }
                OpEvent::Recycled { id: of, .. } => assert_eq!(of, id),
                OpEvent::Finished { id: of, result } => {
                    assert_eq!(of, id);
                    return (created, result);
                }
            }
        }
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        let mut v: Vec<String> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn write(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
    }

    #[test]
    fn copy_move_rename_new_folder_and_delete() {
        let s = Scratch::new("all");
        let (src, dst) = (s.0.join("src"), s.0.join("dst"));
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir(&dst).unwrap();
        write(&src.join("a.txt"), "alpha");
        write(&src.join("sub").join("b.txt"), "beta");
        let mut ops = quiet_ops();

        // Copy a file and a folder (recursively).
        let (created, result) = run(
            &mut ops,
            Op::Copy {
                sources: vec![src.join("a.txt"), src.join("sub")],
                dest: dst.clone(),
            },
        );
        result.unwrap();
        assert_eq!(names(&created), ["a.txt", "sub"]);
        assert_eq!(
            fs::read_to_string(dst.join("sub").join("b.txt")).unwrap(),
            "beta"
        );
        assert!(src.join("a.txt").exists(), "copy keeps the source");

        // Rename, then move it back to src under its new name.
        let (created, result) = run(
            &mut ops,
            Op::Rename {
                item: dst.join("a.txt"),
                new_name: "renamed.txt".into(),
            },
        );
        result.unwrap();
        assert_eq!(names(&created), ["renamed.txt"]);
        let (created, result) = run(
            &mut ops,
            Op::Move {
                sources: vec![dst.join("renamed.txt")],
                dest: src.clone(),
            },
        );
        result.unwrap();
        assert_eq!(names(&created), ["renamed.txt"]);
        assert!(!dst.join("renamed.txt").exists(), "move removes the source");
        assert_eq!(
            fs::read_to_string(src.join("renamed.txt")).unwrap(),
            "alpha"
        );

        // New folder.
        let (created, result) = run(
            &mut ops,
            Op::NewFolder {
                parent: dst.clone(),
                name: "Fresh folder".into(),
            },
        );
        result.unwrap();
        assert_eq!(names(&created), ["Fresh folder"]);
        assert!(dst.join("Fresh folder").is_dir());

        // Permanent delete of a file and a non-empty folder.
        let (_, result) = run(
            &mut ops,
            Op::Delete {
                items: vec![dst.join("sub"), src.join("renamed.txt")],
                recycle: false,
            },
        );
        result.unwrap();
        assert!(!dst.join("sub").exists());
        assert!(!src.join("renamed.txt").exists());
    }

    /// Runs `op` and returns each `(from, to)` it reported.
    fn moves(ops: &mut FileOps, op: Op) -> (Vec<(Option<PathBuf>, PathBuf)>, io::Result<()>) {
        let id = ops.submit(op);
        let mut made = Vec::new();
        loop {
            match ops.events().recv_timeout(Duration::from_secs(30)).unwrap() {
                OpEvent::Created { id: of, from, path } if of == id => made.push((from, path)),
                OpEvent::Finished { id: of, result } if of == id => return (made, result),
                _ => {}
            }
        }
    }

    /// A broken link has its name too: nothing replaces it or writes to
    /// where it leads.
    #[cfg(unix)]
    #[test]
    fn a_broken_link_is_not_replaced() {
        let s = Scratch::new("brokenlink");
        let (file, link) = (s.0.join("a.txt"), s.0.join("link"));
        let below = s.0.join("sub").join("link");
        fs::create_dir(s.0.join("sub")).unwrap();
        write(&file, "alpha");
        write(&below, "beta");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        let mut ops = quiet_ops();
        let into = |from: &Path| (vec![from.to_path_buf()], s.0.clone());
        let (sources, dest) = into(&below);
        let taken = [
            Op::Rename {
                item: file.clone(),
                new_name: "link".into(),
            },
            Op::MoveTo {
                pairs: vec![(file.clone(), link.clone())],
            },
            Op::Renames {
                pairs: vec![(file.clone(), link.clone())],
            },
            Op::Move {
                sources: sources.clone(),
                dest: dest.clone(),
            },
            Op::Copy { sources, dest },
        ];
        for op in taken {
            let (created, result) = run(&mut ops, op.clone());
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert!(created.is_empty(), "{op:?}");
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("nowhere"));
        }
        assert!(file.exists() && below.exists() && !s.0.join("nowhere").exists());
        let new = Op::NewFolder {
            parent: s.0.clone(),
            name: "link".into(),
        };
        assert_eq!(names(&run(&mut ops, new).0), ["link (2)"]);
    }

    #[test]
    fn undo_steps_move_back_rename_back_and_skip_what_is_gone() {
        let s = Scratch::new("undo");
        let (a, b) = (s.0.join("a"), s.0.join("b"));
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        write(&b.join("one (2).txt"), "1");
        write(&a.join("x.txt"), "x");
        write(&a.join("y.txt"), "y");
        let mut ops = quiet_ops();

        // A move back, to the name it had (not "one (2)").
        let (made, result) = moves(
            &mut ops,
            Op::MoveTo {
                pairs: vec![
                    (b.join("one (2).txt"), a.join("one.txt")),
                    (b.join("gone.txt"), a.join("gone.txt")),
                ],
            },
        );
        result.unwrap();
        assert_eq!(fs::read_to_string(a.join("one.txt")).unwrap(), "1");
        assert_eq!(made.len(), 1, "the missing item is skipped");
        assert_eq!(names(&[made[0].1.clone()]), ["one.txt"]);
        assert_eq!(
            made[0].0.as_deref().and_then(Path::file_name),
            Some("one (2).txt".as_ref())
        );

        // A swap of two names, through a temporary one.
        let (made, result) = moves(
            &mut ops,
            Op::Renames {
                pairs: vec![
                    (a.join("x.txt"), a.join("y.txt")),
                    (a.join("y.txt"), a.join("x.txt")),
                ],
            },
        );
        result.unwrap();
        assert_eq!(made.len(), 2);
        assert_eq!(fs::read_to_string(a.join("x.txt")).unwrap(), "y");
        assert_eq!(fs::read_to_string(a.join("y.txt")).unwrap(), "x");

        // Deleting what is gone already does nothing, and is no failure.
        let (_, result) = run(
            &mut ops,
            Op::Delete {
                items: vec![a.join("never.txt")],
                recycle: false,
            },
        );
        result.unwrap();
    }

    /// Puts a file in the Recycle Bin and back. Ignored: it uses the real
    /// Recycle Bin. Run with `cargo test -p crowbar-fs-engine -- --ignored
    /// recycle`.
    #[cfg(windows)]
    #[test]
    #[ignore = "uses the Recycle Bin"]
    fn recycled_items_come_back() {
        let s = Scratch::new("bin");
        let name = format!("crowbar-bin-{}.txt", std::process::id());
        let file = s.0.join(&name);
        write(&file, "keep me");
        let mut ops = quiet_ops();
        let id = ops.submit(Op::Delete {
            items: vec![file.clone()],
            recycle: true,
        });
        let mut bin = None;
        loop {
            match ops.events().recv_timeout(Duration::from_secs(30)).unwrap() {
                OpEvent::Recycled {
                    id: of,
                    from,
                    bin: b,
                } if of == id => {
                    assert_eq!(from.file_name(), file.file_name());
                    bin = Some(b);
                }
                OpEvent::Finished { id: of, result } if of == id => {
                    result.unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert!(!file.exists());
        assert!(in_bin(&name), "the bin lists it");
        let (_, result) = run(
            &mut ops,
            Op::Restore {
                items: vec![(bin.expect("the bin item"), file.clone())],
            },
        );
        result.unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep me");
        assert!(
            !in_bin(&name),
            "restored, not copied: the bin no longer lists it"
        );
    }

    /// The same through the bin as the app shows it: listed by the name it
    /// had, put back, and deleted for good. Ignored: as above. The bin is not
    /// emptied: that is the user's.
    #[cfg(windows)]
    #[test]
    #[ignore = "uses the Recycle Bin"]
    fn recycled_items_are_listed_put_back_and_erased() {
        use crate::{recycle_bin, Lister};
        let s = Scratch::new("bin-shown");
        let name = format!("crowbar-shown-{}.txt", std::process::id());
        let file = s.0.join(&name);
        write(&file, "keep me");
        let root = s.0.ancestors().last().unwrap();
        let bin = recycle_bin::bin_on(root).unwrap();
        let lister = recycle_bin::WithBin(crate::default_lister());
        let mut ops = quiet_ops();
        let recycle = |ops: &mut FileOps| {
            let items = vec![file.clone()];
            let recycle = true;
            run(ops, Op::Delete { items, recycle }).1.unwrap();
            assert!(!file.exists());
            let items = lister.list_all(&bin).unwrap();
            let shown = |e: &crate::Entry| e.shown.as_deref().is_some_and(|n| *n == *name);
            bin.join(&items.iter().find(|e| shown(e)).expect("listed").name)
        };
        let item = recycle(&mut ops);
        assert_eq!(
            recycle_bin::origin(&item).unwrap().file_name(),
            file.file_name()
        );
        let items = vec![item];
        let (made, result) = run(&mut ops, Op::PutBack { items });
        result.unwrap();
        assert_eq!(names(&made), [name.as_str()]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep me");
        let item = recycle(&mut ops);
        let items = vec![item.clone()];
        let recycle = false;
        run(&mut ops, Op::Delete { items, recycle }).1.unwrap();
        assert!(!item.exists() && !in_bin(&name));
    }

    /// Whether the Recycle Bin on C: lists `name`: a `$I` record holds the
    /// original path in UTF-16, and its `$R` file the item. A record whose
    /// `$R` is gone is not listed (Windows' own Restore leaves those).
    #[cfg(windows)]
    fn in_bin(name: &str) -> bool {
        let wanted: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let Ok(users) = fs::read_dir(r"C:\$Recycle.Bin") else {
            return false;
        };
        users
            .flatten()
            .filter_map(|user| fs::read_dir(user.path()).ok())
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("$I"))
            .filter(|e| {
                let r = e.file_name().to_string_lossy().replacen("$I", "$R", 1);
                e.path().with_file_name(r).exists()
            })
            .filter_map(|e| fs::read(e.path()).ok())
            .any(|bytes| bytes.windows(wanted.len()).any(|w| w == wanted))
    }

    #[test]
    fn failures_are_reported() {
        let s = Scratch::new("fail");
        let mut ops = quiet_ops();
        let (created, result) = run(
            &mut ops,
            Op::Copy {
                sources: vec![s.0.join("does-not-exist.txt")],
                dest: s.0.clone(),
            },
        );
        assert!(result.is_err(), "copying a missing file must fail");
        assert!(created.is_empty());
        // The thread keeps working after a failure.
        let (_, result) = run(
            &mut ops,
            Op::NewFolder {
                parent: s.0.clone(),
                name: "after".into(),
            },
        );
        result.unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn new_files_never_replace_one() {
        let s = Scratch::new("newfile");
        let mut ops = quiet_ops();
        let mut make = |name: &str, template: Option<PathBuf>| {
            let op = Op::NewFile {
                parent: s.0.clone(),
                name: name.into(),
                template,
            };
            let (created, result) = run(&mut ops, op);
            result.map(|()| names(&created).join("/"))
        };
        write(&s.0.join("a.txt"), "mine");
        assert_eq!(make("a.txt", None).unwrap(), "a (2).txt");
        assert_eq!(make("a.txt", None).unwrap(), "a (3).txt");
        assert_eq!(make("New file", None).unwrap(), "New file");
        assert_eq!(make("New file", None).unwrap(), "New file (2)");
        assert_eq!(fs::read_to_string(s.0.join("a.txt")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(s.0.join("a (2).txt")).unwrap(), "");
        // From a template, also into the template's own folder.
        let template = s.0.join("a.txt");
        assert_eq!(make("a.txt", Some(template)).unwrap(), "a (4).txt");
        assert_eq!(fs::read_to_string(s.0.join("a (4).txt")).unwrap(), "mine");
        // A template that is gone leaves nothing behind.
        assert!(make("b.txt", Some(s.0.join("gone.txt"))).is_err());
        assert!(!s.0.join("b.txt").exists());
    }

    #[test]
    fn a_taken_folder_name_gets_a_number() {
        let s = Scratch::new("newdir");
        let mut ops = quiet_ops();
        let new_folder = || Op::NewFolder {
            parent: s.0.clone(),
            name: "New folder".into(),
        };
        let (first, result) = run(&mut ops, new_folder());
        result.unwrap();
        let (second, result) = run(&mut ops, new_folder());
        result.unwrap();
        assert_eq!(names(&first), ["New folder"]);
        assert_eq!(second.len(), 1);
        assert_ne!(second, first, "the second one gets another name");
        assert!(second[0].is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn copy_into_the_same_folder_gets_a_new_name() {
        let s = Scratch::new("dup");
        write(&s.0.join("x.txt"), "x");
        let mut ops = quiet_ops();
        let (created, result) = run(
            &mut ops,
            Op::Copy {
                sources: vec![s.0.join("x.txt")],
                dest: s.0.clone(),
            },
        );
        result.unwrap();
        // The shell names it "x - Copy.txt" in the user's language.
        assert_eq!(created.len(), 1);
        assert_ne!(created[0].file_name(), Some(std::ffi::OsStr::new("x.txt")));
        assert_eq!(fs::read_to_string(&created[0]).unwrap(), "x");
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_prefixes_are_removed_for_the_shell() {
        assert_eq!(
            shell_path(Path::new(r"\\?\C:\a\b")),
            PathBuf::from(r"C:\a\b")
        );
        assert_eq!(
            shell_path(Path::new(r"\\?\UNC\server\share\x")),
            PathBuf::from(r"\\server\share\x")
        );
        assert_eq!(
            shell_path(Path::new(r"C:\plain")),
            PathBuf::from(r"C:\plain")
        );
    }
}
