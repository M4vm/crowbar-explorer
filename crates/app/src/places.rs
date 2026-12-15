//! What the nav pane lists: Quick access (the home folder, then the folders
//! pinned to Windows' Quick access) and the drives with their free space.
//!
//! All of it is read on a thread of its own ("crowbar-places"), never on the
//! UI thread. The drive list is checked every few seconds (a bit mask, in
//! memory) and read again when it changes; free space and the pinned
//! folders every 30 s, and the pins at once when asked (`refresh`). Network
//! drives can take many seconds to answer, so each is asked on a short-lived
//! thread and left behind after a timeout, one at a time per drive.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

/// How often the drive letters are checked.
const CHECK_EVERY: Duration = Duration::from_secs(3);
/// Reads of Quick access after a `refresh`, one per check (3 and 6 s on).
const RECHECKS: u32 = 2;
/// How often free space is read again.
const SPACE_EVERY: Duration = Duration::from_secs(30);
/// How long a network drive gets to say its name and free space.
#[cfg_attr(not(windows), allow(dead_code))]
const REMOTE_TIMEOUT: Duration = Duration::from_secs(2);

/// A folder in Quick access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// As Windows shows it (translated: "Downloads", "Téléchargements").
    pub name: String,
    pub path: PathBuf,
    /// Pinned to Quick access in Windows (it can be unpinned).
    pub pinned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum DriveKind {
    Fixed,
    Removable,
    Network,
    Optical,
    Ram,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// `C:\`
    pub root: PathBuf,
    /// The letter, `C`.
    pub letter: char,
    /// The volume's label, or empty.
    pub label: String,
    pub kind: DriveKind,
    /// Bytes, when known (no disc in the drive, a network drive that did
    /// not answer: none).
    pub space: Option<Space>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

impl Space {
    /// How full, 0 to 1.
    pub fn used(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        (self.total.saturating_sub(self.free) as f64 / self.total as f64) as f32
    }
}

impl Drive {
    /// "Local Disk (C:)", "Backup (E:)", as Explorer names them.
    pub fn title(&self) -> String {
        let name = if self.label.is_empty() {
            match self.kind {
                DriveKind::Fixed => "Local Disk",
                DriveKind::Removable => "USB Drive",
                DriveKind::Network => "Network Drive",
                DriveKind::Optical => "DVD Drive",
                DriveKind::Ram => "RAM Disk",
                DriveKind::Other => "Drive",
            }
        } else {
            &self.label
        };
        format!("{name} ({}:)", self.letter)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Places {
    pub quick: Vec<Place>,
    pub drives: Vec<Drive>,
}

/// The places, kept current by the places thread.
pub struct PlacesWatch {
    current: Arc<Places>,
    updates: Receiver<Places>,
    /// A message reads the pins again; dropped with the watch, the thread
    /// stops.
    wake: Sender<()>,
}

impl PlacesWatch {
    /// Starts the thread; `notify` is called after each change.
    pub fn start(notify: impl Fn() + Send + 'static) -> PlacesWatch {
        let (send, updates) = crossbeam_channel::unbounded();
        let (wake, woken) = crossbeam_channel::bounded::<()>(1);
        let _ = std::thread::Builder::new()
            .name("crowbar-places".into())
            .spawn(move || run(&send, &woken, &notify));
        PlacesWatch {
            current: Arc::new(Places::default()),
            updates,
            wake,
        }
    }

    /// Reads Quick access again soon (a pin may have changed). Never waits.
    pub fn refresh(&self) {
        let _ = self.wake.try_send(());
    }

    /// The latest places. Call once per frame.
    pub fn get(&mut self) -> Arc<Places> {
        if let Some(latest) = self.updates.try_iter().last() {
            self.current = Arc::new(latest);
        }
        Arc::clone(&self.current)
    }
}

fn run(send: &Sender<Places>, woken: &Receiver<()>, notify: &dyn Fn()) {
    imp::quiet_errors();
    let _com = imp::Com::init();
    let mut places = Places {
        quick: imp::quick_access(),
        drives: Vec::new(),
    };
    let mut mask = u32::MAX;
    let mut since_space = SPACE_EVERY;
    let mut last_sent = None;
    // Reads of the pins still due after a `refresh`: Windows pins and
    // unpins in the background, a second or more after the command.
    let mut rechecks = 0;
    loop {
        let now = imp::drive_mask();
        if now != mask || since_space >= SPACE_EVERY {
            places.drives = imp::drives(now);
            if since_space >= SPACE_EVERY {
                // Pinned elsewhere (in Explorer) shows up too.
                places.quick = imp::quick_access();
            }
            mask = now;
            since_space = Duration::ZERO;
        }
        if last_sent.as_ref() != Some(&places) {
            if send.send(places.clone()).is_err() {
                return;
            }
            last_sent = Some(places.clone());
            notify();
        }
        // Wait; read the pins again when asked; stop when the watch is dropped.
        match woken.recv_timeout(CHECK_EVERY) {
            Ok(()) => {
                places.quick = imp::quick_access();
                rechecks = RECHECKS;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                since_space += CHECK_EVERY;
                if rechecks > 0 {
                    rechecks -= 1;
                    places.quick = imp::quick_access();
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Takes `path` off Windows' Quick access. Windows finishes it in the
/// background; `PlacesWatch::refresh` then shows the change.
pub fn unpin(path: &std::path::Path) -> std::io::Result<()> {
    imp::unpin(path)
}

/// Runs `ask` on a thread of its own and waits up to `timeout` for it: a
/// network drive that hangs is left to finish on its own.
///
/// At most one call per `bit` of `busy` (a drive letter) runs at a time:
/// while one is left behind, the next asks nothing and answers `None` at
/// once, so a drive that never answers holds one thread, not one per read.
#[cfg_attr(not(windows), allow(dead_code))]
fn with_timeout<T: Send + 'static>(
    busy: &'static AtomicU32,
    bit: u32,
    timeout: Duration,
    ask: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    /// Frees the bit once the call is over, even if it panicked.
    struct Done(&'static AtomicU32, u32);
    impl Drop for Done {
        fn drop(&mut self) {
            self.0.fetch_and(!self.1, Ordering::AcqRel);
        }
    }
    let mask = 1u32 << bit;
    if busy.fetch_or(mask, Ordering::AcqRel) & mask != 0 {
        return None; // still waiting on the last one
    }
    let done = Done(busy, mask);
    let (send, answer) = crossbeam_channel::bounded(1);
    std::thread::Builder::new()
        .name("crowbar-places-remote".into())
        .spawn(move || {
            let _done = done;
            let _ = send.send(ask());
        })
        .ok()?;
    answer.recv_timeout(timeout).ok()
}

#[cfg(windows)]
mod imp {
    use super::{with_timeout, Drive, DriveKind, Place, Space, REMOTE_TIMEOUT};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU32;
    use windows::core::{w, Interface};
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Diagnostics::Debug::{
        SetThreadErrorMode, SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX,
    };
    use windows::Win32::UI::Shell::{
        BHID_EnumItems, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music,
        FOLDERID_Pictures, FOLDERID_Profile, FOLDERID_Videos, IEnumShellItems, IShellItem,
        IShellItem2, SHCreateItemFromParsingName, SHGetKnownFolderItem, KF_FLAG_DEFAULT, SIGDN,
        SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
    };
    use windows::Win32::UI::Shell::{
        BHID_SFUIObject, IContextMenu, CMF_NORMAL, CMINVOKECOMMANDINFO,
    };
    use windows::Win32::UI::WindowsAndMessaging::{CreatePopupMenu, DestroyMenu, SW_SHOWNORMAL};

    /// `System.Home.IsPinned`: the item is pinned, not just a frequent folder.
    const PKEY_HOME_IS_PINNED: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x30c8eef4_a832_41e2_ab32_e3c3ca28fd29),
        pid: 4,
    };

    pub struct Com(bool);

    impl Com {
        pub fn init() -> Self {
            // SAFETY: no pointers; paired with CoUninitialize in Drop.
            Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: pairs the successful CoInitializeEx above.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// No "insert a disk" dialogs for empty card readers and DVD drives.
    pub fn quiet_errors() {
        // SAFETY: no pointers; changes this thread's error mode only.
        let _ =
            unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX, None) };
    }

    pub fn drive_mask() -> u32 {
        // SAFETY: no arguments.
        unsafe { GetLogicalDrives() }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn kind_of(root: &[u16]) -> Option<DriveKind> {
        // SAFETY: a NUL-terminated root such as "C:\".
        Some(match unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } {
            2 => DriveKind::Removable,
            3 => DriveKind::Fixed,
            4 => DriveKind::Network,
            5 => DriveKind::Optical,
            6 => DriveKind::Ram,
            // 0: unknown, 1: no such root.
            0 | 1 => return None,
            _ => DriveKind::Other,
        })
    }

    /// The label and free space; none for a drive with no medium.
    fn volume(root: &str) -> Option<(String, Option<Space>)> {
        let root = wide(root);
        let mut name = [0u16; 261];
        // SAFETY: a NUL-terminated root and a buffer whose length is passed.
        unsafe {
            GetVolumeInformationW(
                PCWSTR(root.as_ptr()),
                Some(&mut name),
                None,
                None,
                None,
                None,
            )
        }
        .ok()?;
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        let label = String::from_utf16_lossy(&name[..len]);
        let (mut free, mut total) = (0u64, 0u64);
        // SAFETY: as above; two u64 outputs that outlive the call.
        let space = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(root.as_ptr()),
                Some(&mut free),
                Some(&mut total),
                None,
            )
        }
        .ok()
        .map(|()| Space { total, free });
        Some((label, space))
    }

    /// The network drives still being read, one bit per letter.
    static REMOTE_BUSY: AtomicU32 = AtomicU32::new(0);

    pub fn drives(mask: u32) -> Vec<Drive> {
        let mut out = Vec::new();
        for (bit, letter) in ('A'..='Z').enumerate() {
            if mask & (1 << bit) == 0 {
                continue;
            }
            let root = format!("{letter}:\\");
            let Some(kind) = kind_of(&wide(&root)) else {
                continue;
            };
            let read = if kind == DriveKind::Network {
                let r = root.clone();
                with_timeout(&REMOTE_BUSY, bit as u32, REMOTE_TIMEOUT, move || volume(&r)).flatten()
            } else {
                volume(&root)
            };
            let (label, space) = match read {
                Some(v) => v,
                // A card reader with no card: Explorer leaves it out.
                None if kind == DriveKind::Removable => continue,
                None => (String::new(), None),
            };
            out.push(Drive {
                root: PathBuf::from(root),
                letter,
                label,
                kind,
                space,
            });
        }
        out
    }

    fn display_name(item: &IShellItem, how: SIGDN) -> Option<std::ffi::OsString> {
        // SAFETY: a plain COM call; the string it returns is ours to free.
        let name = unsafe { item.GetDisplayName(how) }.ok()?;
        // SAFETY: a NUL-terminated string from the shell, freed right after.
        let text = unsafe { std::ffi::OsString::from_wide(name.as_wide()) };
        // SAFETY: allocated by the shell with CoTaskMemAlloc; not used after.
        unsafe { CoTaskMemFree(Some(name.0 as *const _)) };
        Some(text)
    }

    /// The home folder, then what is pinned to Windows' Quick access, in its
    /// order (folders only: virtual places such as iCloud Photos are left
    /// out). The user's known folders if Quick access cannot be read.
    pub fn quick_access() -> Vec<Place> {
        let home = known(&[FOLDERID_Profile]);
        match pinned() {
            Some(pins) if !pins.is_empty() => home.into_iter().chain(pins).collect(),
            _ => known_folders(),
        }
    }

    /// Quick access's items, in its order.
    fn quick_items() -> windows::core::Result<Vec<IShellItem>> {
        // SAFETY: a NUL-terminated literal; no bind context.
        let quick: IShellItem = unsafe {
            SHCreateItemFromParsingName(w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"), None)
        }?;
        // SAFETY: a plain COM call on a live item; no bind context.
        let items: IEnumShellItems = unsafe { quick.BindToHandler(None, &BHID_EnumItems) }?;
        let mut out = Vec::new();
        loop {
            let mut next = [None];
            // SAFETY: a one-slot array; the shell fills it or returns S_FALSE.
            let got = unsafe { items.Next(&mut next, None) };
            match next[0].take() {
                Some(item) if got.is_ok() => out.push(item),
                _ => break,
            }
        }
        Ok(out)
    }

    /// See the portable `unpin`. Unpinning is a command of the item inside
    /// Quick access: the folder's own menu only ever offers to pin it.
    pub fn unpin(path: &std::path::Path) -> std::io::Result<()> {
        let _com = Com::init();
        let same = |item: &IShellItem| {
            display_name(item, SIGDN_FILESYSPATH)
                .is_some_and(|p| p.eq_ignore_ascii_case(path.as_os_str()))
        };
        let item = quick_items()?
            .into_iter()
            .find(same)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "not pinned"))?;
        // SAFETY: a plain COM call on a live item; no bind context.
        let menu: IContextMenu = unsafe { item.BindToHandler(None, &BHID_SFUIObject) }?;
        // SAFETY: a menu we create, fill and destroy here; its ids are ours.
        unsafe {
            let popup = CreatePopupMenu()?;
            let filled = menu.QueryContextMenu(popup, 0, 1, 0x7FFF, CMF_NORMAL).ok();
            let info = CMINVOKECOMMANDINFO {
                cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
                lpVerb: windows::core::s!("unpinfromhome"),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let ran = filled.and_then(|()| menu.InvokeCommand(&info));
            let _ = DestroyMenu(popup);
            ran?;
        }
        Ok(())
    }

    /// The folders pinned to Quick access; None if it cannot be read.
    fn pinned() -> Option<Vec<Place>> {
        let mut out = Vec::new();
        for item in quick_items().ok()? {
            let pinned = item
                .cast::<IShellItem2>()
                .ok()
                // SAFETY: a plain COM call with a property key that outlives it.
                .and_then(|item| unsafe { item.GetBool(&PKEY_HOME_IS_PINNED) }.ok())
                .is_some_and(|b| b.as_bool());
            if !pinned {
                continue; // a frequent folder (Windows 10 lists them too)
            }
            let Some(path) = display_name(&item, SIGDN_FILESYSPATH) else {
                continue; // not a folder on disk
            };
            let Some(name) = display_name(&item, SIGDN_NORMALDISPLAY) else {
                continue;
            };
            out.push(Place {
                name: name.to_string_lossy().into_owned(),
                path: PathBuf::from(path),
                pinned: true,
            });
        }
        Some(out)
    }

    /// The user's folders, with the names Windows shows (translated, and
    /// following folders moved elsewhere). Folders that are missing are left out.
    fn known_folders() -> Vec<Place> {
        known(&[
            FOLDERID_Profile,
            FOLDERID_Desktop,
            FOLDERID_Downloads,
            FOLDERID_Documents,
            FOLDERID_Pictures,
            FOLDERID_Music,
            FOLDERID_Videos,
        ])
    }

    fn known(ids: &[GUID]) -> Vec<Place> {
        ids.iter()
            .filter_map(|id| {
                // SAFETY: a valid known-folder id; no token (the current user).
                let item: IShellItem =
                    unsafe { SHGetKnownFolderItem(id, KF_FLAG_DEFAULT, None) }.ok()?;
                let path = PathBuf::from(display_name(&item, SIGDN_FILESYSPATH)?);
                let name = display_name(&item, SIGDN_NORMALDISPLAY)?
                    .to_string_lossy()
                    .into_owned();
                Some(Place {
                    name,
                    path,
                    pinned: false,
                })
            })
            .collect()
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{Drive, DriveKind, Place};
    use std::path::PathBuf;

    pub struct Com;

    impl Com {
        pub fn init() -> Self {
            Self
        }
    }

    pub fn quiet_errors() {}

    pub fn drive_mask() -> u32 {
        1
    }

    pub fn drives(_mask: u32) -> Vec<Drive> {
        vec![Drive {
            root: PathBuf::from("/"),
            letter: '/',
            label: String::new(),
            kind: DriveKind::Fixed,
            space: None,
        }]
    }

    pub fn unpin(_path: &std::path::Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Quick access needs Windows",
        ))
    }

    pub fn quick_access() -> Vec<Place> {
        std::env::var_os("HOME")
            .map(|home| Place {
                name: "Home".into(),
                path: PathBuf::from(home),
                pinned: false,
            })
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(label: &str, kind: DriveKind) -> Drive {
        Drive {
            root: PathBuf::from(r"C:\"),
            letter: 'C',
            label: label.into(),
            kind,
            space: None,
        }
    }

    #[test]
    fn drives_are_named_like_explorer_names_them() {
        assert_eq!(drive("", DriveKind::Fixed).title(), "Local Disk (C:)");
        assert_eq!(drive("Backup", DriveKind::Fixed).title(), "Backup (C:)");
        assert_eq!(drive("", DriveKind::Network).title(), "Network Drive (C:)");
    }

    #[test]
    fn used_share() {
        let half = Space {
            total: 200,
            free: 100,
        };
        assert_eq!(half.used(), 0.5);
        assert_eq!(Space { total: 0, free: 0 }.used(), 0.0);
        // Free over total (seen on some network drives) is empty, not negative.
        assert_eq!(
            Space {
                total: 10,
                free: 20
            }
            .used(),
            0.0
        );
    }

    #[test]
    fn a_hung_call_is_left_behind_and_not_asked_again() {
        static BUSY: AtomicU32 = AtomicU32::new(0);
        let t = std::time::Instant::now();
        let slow = with_timeout(&BUSY, 3, Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(500));
            1
        });
        assert_eq!(slow, None);
        assert!(t.elapsed() < Duration::from_millis(400));
        // Still running: the next read of that drive starts no thread.
        let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let a = Arc::clone(&asked);
        let again = with_timeout(&BUSY, 3, Duration::from_secs(1), move || {
            a.store(true, Ordering::SeqCst);
            2
        });
        assert_eq!(again, None);
        assert!(!asked.load(Ordering::SeqCst));
        // Another drive is asked as usual.
        assert_eq!(
            with_timeout(&BUSY, 4, Duration::from_secs(1), || 3),
            Some(3)
        );
        // Once the hung call ends, its drive is asked again.
        let t = std::time::Instant::now();
        while BUSY.load(Ordering::SeqCst) != 0 {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            with_timeout(&BUSY, 3, Duration::from_secs(1), || 4),
            Some(4)
        );
    }

    #[test]
    fn places_are_found() {
        let (send, woke) = crossbeam_channel::unbounded();
        let mut watch = PlacesWatch::start(move || {
            let _ = send.send(());
        });
        woke.recv_timeout(Duration::from_secs(5))
            .expect("first places");
        let places = watch.get();
        eprintln!("{places:#?}");
        assert!(!places.quick.is_empty(), "the user's folders");
        assert!(places.quick.iter().all(|p| p.path.is_absolute()));
        assert!(!places.drives.is_empty(), "at least the system drive");
        #[cfg(windows)]
        {
            let c = places.drives.iter().find(|d| d.letter == 'C').expect("C:");
            let space = c.space.expect("C:'s space");
            assert!(space.total > space.free && space.free > 0);
        }
    }
}
