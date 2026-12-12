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
    /// Open `item` with its default program (or the "Open with" dialog).
    Open { item: PathBuf },
}

#[derive(Debug)]
pub enum OpEvent {
    /// The operation left the queue and is running.
    Started(OpId),
    /// The operation created or renamed an item; this is its final path (after
    /// any "- Copy" or conflict renaming), so a UI can select it.
    Created { id: OpId, path: PathBuf },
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
    use super::{cancelled, shell_path, Notify, Op, OpEvent, OpId, OpsOptions};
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
        FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl,
        IShellItem, SHCreateItemFromParsingName, ShellExecuteExW, COPYENGINE_E_USER_CANCELLED,
        FILEOPERATION_FLAGS, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION,
        FOF_NOCONFIRMMKDIR, FOF_NOERRORUI, FOF_RENAMEONCOLLISION, FOF_SILENT, SEE_MASK_FLAG_NO_UI,
        SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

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
        // SAFETY: COM is initialized on this thread (see `Com`).
        let fo: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }?;
        let mut flags = FOF_NOCONFIRMMKDIR | FOF_ALLOWUNDO;
        if let Op::Delete { recycle, .. } = op {
            flags = if *recycle {
                flags | FOFX_RECYCLEONDELETE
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
            flags |= FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOERRORUI;
        }
        // Copies and moves report every nested item too; only those created
        // directly in the destination are results to select.
        let top = match op {
            Op::Copy { dest, .. } | Op::Move { dest, .. } => item_path(&item(dest)?),
            _ => None,
        };
        let first_error = Arc::new(Mutex::new(None));
        let sink: IFileOperationProgressSink = Sink {
            id,
            events: events.clone(),
            notify: Arc::clone(notify),
            first_error: Arc::clone(&first_error),
            top,
        }
        .into();
        // SAFETY: `fo` is a live IFileOperation on this STA thread; every
        // argument outlives the call that takes it.
        let (cookie, performed, aborted) = unsafe {
            fo.SetOperationFlags(flags)?;
            if options.owner != 0 {
                fo.SetOwnerWindow(HWND(options.owner as *mut _))?;
            }
            let cookie = fo.Advise(&sink)?;
            queue(&fo, op)?;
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
    ///
    /// # Safety
    /// `fo` must be a live IFileOperation on the current STA thread.
    unsafe fn queue(fo: &IFileOperation, op: &Op) -> io::Result<()> {
        // SAFETY: as documented; every wide string lives until its call returns.
        unsafe {
            match op {
                Op::Copy { sources, dest } => {
                    let dest = item(dest)?;
                    for source in sources {
                        fo.CopyItem(&item(source)?, &dest, PCWSTR::null(), None)?;
                    }
                }
                Op::Move { sources, dest } => {
                    let dest = item(dest)?;
                    for source in sources {
                        fo.MoveItem(&item(source)?, &dest, PCWSTR::null(), None)?;
                    }
                }
                Op::Delete { items, .. } => {
                    for path in items {
                        fo.DeleteItem(&item(path)?, None)?;
                    }
                }
                Op::Rename {
                    item: path,
                    new_name,
                } => {
                    let name = wide(new_name);
                    fo.RenameItem(&item(path)?, PCWSTR(name.as_ptr()), None)?;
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
                }
                Op::Open { .. } => {}
            }
        }
        Ok(())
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
        /// For copies and moves: the destination folder, as the shell names it.
        top: Option<PathBuf>,
    }

    impl Sink {
        fn report(&self, hr: HRESULT, created: Option<&IShellItem>) {
            if hr.is_err() {
                if let Ok(mut first) = self.first_error.lock() {
                    first.get_or_insert(hr);
                }
                return;
            }
            if let Some(path) = created.and_then(item_path) {
                if self
                    .events
                    .send(OpEvent::Created { id: self.id, path })
                    .is_ok()
                {
                    (self.notify)();
                }
            }
        }
    }

    impl Sink {
        /// `report` for an item created in `dest`, skipped unless `dest` is the
        /// operation's own destination (failures always count).
        fn report_in(&self, dest: Option<&IShellItem>, hr: HRESULT, created: Option<&IShellItem>) {
            let nested = self.top.is_some() && dest.and_then(item_path) != self.top;
            self.report(hr, if nested { None } else { created });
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
            _: Ref<IShellItem>,
            _: &PCWSTR,
            hr: HRESULT,
            created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            self.report(hr, created.as_ref());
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
            _: Ref<IShellItem>,
            dest: Ref<IShellItem>,
            _: &PCWSTR,
            hr: HRESULT,
            created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            self.report_in(dest.as_ref(), hr, created.as_ref());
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
            _: Ref<IShellItem>,
            dest: Ref<IShellItem>,
            _: &PCWSTR,
            hr: HRESULT,
            created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            self.report_in(dest.as_ref(), hr, created.as_ref());
            Ok(())
        }
        fn PreDeleteItem(&self, _: u32, _: Ref<IShellItem>) -> windows::core::Result<()> {
            Ok(())
        }
        fn PostDeleteItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            hr: HRESULT,
            _: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            // The "created" item of a delete is its Recycle Bin entry: not a
            // result to select, but failures still count.
            self.report(hr, None);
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
            self.report(hr, created.as_ref());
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

/// `std::fs` stand-ins for platforms without the Windows shell. No Recycle Bin,
/// no conflict renaming (an existing target is an error), no opening files.
#[cfg(not(windows))]
mod portable {
    use super::{Op, OpEvent, OpId, OpsOptions};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    pub fn run(id: OpId, op: &Op, _: OpsOptions, send: &dyn Fn(OpEvent)) -> io::Result<()> {
        let created = |path: PathBuf| send(OpEvent::Created { id, path });
        match op {
            Op::Copy { sources, dest } => {
                for source in sources {
                    let target = into(dest, source)?;
                    copy_tree(source, &target)?;
                    created(target);
                }
            }
            Op::Move { sources, dest } => {
                for source in sources {
                    let target = into(dest, source)?;
                    fs::rename(source, &target)?;
                    created(target);
                }
            }
            Op::Delete { recycle: true, .. } => {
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
                    if fs::symlink_metadata(item)?.is_dir() {
                        fs::remove_dir_all(item)?;
                    } else {
                        fs::remove_file(item)?;
                    }
                }
            }
            Op::Rename { item, new_name } => {
                let target = item.with_file_name(new_name);
                if target.exists() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                fs::rename(item, &target)?;
                created(target);
            }
            Op::NewFolder { parent, name } => {
                // Like the shell: a taken name becomes "name (2)", "name (3)"...
                let mut target = parent.join(name);
                let mut n = 2;
                while target.exists() {
                    let mut numbered = name.clone();
                    numbered.push(format!(" ({n})"));
                    target = parent.join(numbered);
                    n += 1;
                }
                fs::create_dir(&target)?;
                created(target);
            }
            Op::Open { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "opening files needs the Windows shell",
                ));
            }
        }
        Ok(())
    }

    /// `dest/<source's name>`, which must not exist yet.
    fn into(dest: &Path, source: &Path) -> io::Result<PathBuf> {
        let name = source
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
        let target = dest.join(name);
        if target.exists() {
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
                OpEvent::Created { id: of, path } => {
                    assert_eq!(of, id);
                    created.push(path);
                }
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
