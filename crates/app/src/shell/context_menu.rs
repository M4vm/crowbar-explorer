//! The Windows shell's right-click menu, for the selected items or for the
//! folder's background: the same `IContextMenu` Explorer shows, with "Open
//! with", "Send to", "Properties" and every installed extension.
//!
//! Runs on the UI thread: `TrackPopupMenuEx` is a modal loop that needs the
//! window's thread. Window events that arrive meanwhile are queued by winit
//! and handled after the menu closes, so the window does not repaint while the
//! menu is open. Building the menu loads shell extensions, which can be slow:
//! [`Outcome::build`] says how long it took.
//!
//! Rename, cut, copy and paste come back to the app ([`Choice`]) instead of
//! being run by the shell: rename needs our inline field, and our own cut,
//! copy and paste dim cut items and select what was pasted.
//!
//! Explorer's background menu gets Refresh and Paste from its own view, not
//! from the shell, so ours adds them at the top.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

/// What the menu is for.
#[derive(Debug, Clone, Copy)]
// The portable stub reads none of it.
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Target<'a> {
    /// These names in the folder.
    Items(&'a [OsString]),
    /// The folder itself (right-click on empty space).
    Background,
}

#[derive(Debug, Clone, Copy)]
// The portable stub reads none of it.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Request<'a> {
    /// Our window (an `HWND`).
    pub owner: isize,
    pub folder: &'a Path,
    pub target: Target<'a>,
    /// Where the menu opens, in screen pixels.
    pub at: (i32, i32),
    /// Shift was held: include extended verbs ("Copy as path", ...).
    pub extended: bool,
    /// The clipboard holds files (enables Paste on the background menu).
    pub can_paste: bool,
}

/// What the user picked.
#[derive(Debug, Clone, PartialEq, Eq)]
// The portable stub reads none of it.
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Choice {
    /// The menu was closed without a choice.
    Nothing,
    Rename,
    Copy,
    Cut,
    Paste,
    Refresh,
    /// The shell ran a command; its verb, when the handler names it.
    Ran(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub choice: Choice,
    /// Time to build the menu, from the request to the menu showing.
    pub build: Duration,
}

/// The verbs the app handles itself, by canonical verb name.
#[cfg_attr(not(windows), allow(dead_code))]
fn our_choice(verb: &str) -> Option<Choice> {
    match verb.to_ascii_lowercase().as_str() {
        "rename" => Some(Choice::Rename),
        "copy" => Some(Choice::Copy),
        "cut" => Some(Choice::Cut),
        "paste" => Some(Choice::Paste),
        _ => None,
    }
}

#[cfg(not(windows))]
pub fn show(_request: &Request<'_>) -> std::io::Result<Outcome> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the shell menu needs Windows",
    ))
}

/// The mouse pointer, in screen pixels.
#[cfg(not(windows))]
pub fn cursor_pos() -> (i32, i32) {
    (0, 0)
}

/// A point in the window's client area (physical pixels) in screen pixels.
#[cfg(not(windows))]
pub fn client_to_screen(_owner: isize, x: i32, y: i32) -> (i32, i32) {
    (x, y)
}

#[cfg(windows)]
pub use imp::{client_to_screen, cursor_pos, show, warm_up};

/// Builds and drops a menu for `names` in `folder`, and for its background,
/// on a background thread, so the shell extensions' DLLs are loaded before
/// the first right-click (it takes a second the first time, ~0.1 s after).
#[cfg(not(windows))]
pub fn warm_up(_folder: std::path::PathBuf, _names: Vec<OsString>) {}

#[cfg(windows)]
mod imp {
    use super::{our_choice, Choice, Outcome, Request, Target};
    use crowbar_fs_engine::shell_path;
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::time::Instant;
    use windows::core::{Interface, PCSTR, PCWSTR, PSTR};
    use windows::Win32::Foundation::{
        ERROR_CANCELLED, HWND, LPARAM, LRESULT, POINT, RPC_E_CHANGED_MODE, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
        COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        BHID_SFObject, DefSubclassProc, IContextMenu, IContextMenu2, IContextMenu3, IShellFolder,
        IShellItem, RemoveWindowSubclass, SHCreateItemFromParsingName, SetWindowSubclass,
        CMF_CANRENAME, CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_CONTROL_DOWN, CMIC_MASK_PTINVOKE,
        CMIC_MASK_SHIFT_DOWN, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, GCS_VERBW,
        SEE_MASK_UNICODE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, GetClientRect, GetCursorPos, PostMessageW,
        TrackPopupMenuEx, HMENU, MF_GRAYED, MF_SEPARATOR, MF_STRING, SW_SHOWNORMAL, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WM_MOUSEMOVE,
    };

    /// Command ids the shell may use: `FIRST..=LAST`. 0 means "no choice".
    const FIRST: u32 = 1;
    const LAST: u32 = 0x7FFF;
    /// Our own background items, above the shell's range.
    const ID_REFRESH: u32 = 0x8001;
    const ID_PASTE: u32 = 0x8002;
    /// Our subclass id while the menu is open.
    const SUBCLASS_ID: usize = 0x00C0_FFEE;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    fn hwnd(owner: isize) -> HWND {
        HWND(owner as *mut _)
    }

    /// COM on this thread for as long as it lives. winit has normally
    /// initialized OLE here already; then this only adds a reference.
    struct Com(bool);

    impl Com {
        fn init() -> io::Result<Self> {
            // SAFETY: no pointers; balanced in Drop when it succeeded.
            let hr =
                unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
            if hr == RPC_E_CHANGED_MODE {
                // A multithreaded apartment: menus still work, nothing to undo.
                return Ok(Self(false));
            }
            hr.ok()?;
            Ok(Self(true))
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances the successful CoInitializeEx above.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// Child item ids, freed on drop.
    struct Pidls(Vec<*mut ITEMIDLIST>);

    impl Drop for Pidls {
        fn drop(&mut self) {
            for &pidl in &self.0 {
                // SAFETY: each was allocated by ParseDisplayName for us.
                unsafe { CoTaskMemFree(Some(pidl as *const _)) };
            }
        }
    }

    /// The menu handle, destroyed on drop.
    struct Popup(HMENU);

    impl Drop for Popup {
        fn drop(&mut self) {
            // SAFETY: a menu we created and own.
            let _ = unsafe { DestroyMenu(self.0) };
        }
    }

    /// The handlers that draw "Open with" and "Send to" (owner-drawn
    /// submenus, filled when they open).
    struct Handlers {
        v2: Option<IContextMenu2>,
        v3: Option<IContextMenu3>,
    }

    /// Forwards the menu's owner-draw messages to the handlers while installed.
    struct Subclass<'a> {
        hwnd: HWND,
        _handlers: &'a Handlers,
    }

    impl<'a> Subclass<'a> {
        fn install(hwnd: HWND, handlers: &'a Handlers) -> Self {
            // SAFETY: `handlers` outlives the subclass (removed in Drop, and
            // `self` borrows it); the procedure only reads it.
            unsafe {
                let _ = SetWindowSubclass(
                    hwnd,
                    Some(forward_menu_messages),
                    SUBCLASS_ID,
                    handlers as *const Handlers as usize,
                );
            }
            Self {
                hwnd,
                _handlers: handlers,
            }
        }
    }

    impl Drop for Subclass<'_> {
        fn drop(&mut self) {
            // SAFETY: removes the subclass installed in `install`.
            let _ = unsafe {
                RemoveWindowSubclass(self.hwnd, Some(forward_menu_messages), SUBCLASS_ID)
            };
        }
    }

    unsafe extern "system" fn forward_menu_messages(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        data: usize,
    ) -> LRESULT {
        if matches!(
            msg,
            WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR
        ) {
            // SAFETY: `data` is the `Handlers` that `Subclass` keeps borrowed
            // while this procedure is installed.
            let handlers = unsafe { &*(data as *const Handlers) };
            if let Some(menu) = &handlers.v3 {
                let mut result = LRESULT(0);
                // SAFETY: forwards the message as received.
                if unsafe {
                    menu.HandleMenuMsg2(msg, wparam, lparam, Some(&mut result as *mut LRESULT))
                }
                .is_ok()
                {
                    return result;
                }
            } else if let Some(menu) = &handlers.v2 {
                // SAFETY: as above.
                if msg != WM_MENUCHAR && unsafe { menu.HandleMenuMsg(msg, wparam, lparam) }.is_ok()
                {
                    // Owner-draw messages answer TRUE when handled.
                    return LRESULT(isize::from(msg != WM_INITMENUPOPUP));
                }
            }
        }
        // SAFETY: passes everything else on to the window's own procedure.
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    /// The folder as a shell folder.
    fn shell_folder(path: &std::path::Path) -> io::Result<IShellFolder> {
        let path = wide(shell_path(path).as_os_str());
        // SAFETY: a NUL-terminated path that outlives the call.
        let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None) }?;
        // SAFETY: a plain COM call on a live item.
        Ok(unsafe { item.BindToHandler(None, &BHID_SFObject) }?)
    }

    /// Item ids for `names` in `folder`. Names that no longer exist are left out.
    fn child_ids(folder: &IShellFolder, owner: HWND, names: &[std::ffi::OsString]) -> Pidls {
        let mut pidls = Pidls(Vec::with_capacity(names.len()));
        for name in names {
            let name = wide(name);
            let mut pidl = std::ptr::null_mut();
            // SAFETY: a NUL-terminated name; on success `pidl` is ours to free.
            let parsed = unsafe {
                folder.ParseDisplayName(
                    owner,
                    None,
                    PCWSTR(name.as_ptr()),
                    None,
                    &mut pidl,
                    std::ptr::null_mut(),
                )
            };
            if parsed.is_ok() && !pidl.is_null() {
                pidls.0.push(pidl);
            }
        }
        pidls
    }

    /// The canonical verb of command `offset` ("rename", "properties"...), if
    /// its handler gives one.
    fn verb(menu: &IContextMenu, offset: u32) -> Option<String> {
        let mut buf = [0u16; 256];
        // SAFETY: GCS_VERBW writes at most `buf.len()` UTF-16 units into `buf`.
        unsafe {
            menu.GetCommandString(
                offset as usize,
                GCS_VERBW,
                None,
                PSTR(buf.as_mut_ptr().cast()),
                buf.len() as u32,
            )
        }
        .ok()?;
        let len = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
        (len > 0).then(|| String::from_utf16_lossy(&buf[..len]))
    }

    fn key_down(key: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) -> bool {
        // SAFETY: no pointers.
        let state = unsafe { GetKeyState(i32::from(key.0)) };
        state < 0
    }

    /// Runs command `offset` the way Explorer does.
    fn invoke(menu: &IContextMenu, offset: u32, request: &Request<'_>) -> io::Result<()> {
        let directory = wide(shell_path(request.folder).as_os_str());
        let mut mask = SEE_MASK_UNICODE | CMIC_MASK_PTINVOKE;
        // Shift+Delete deletes permanently, as in Explorer.
        if key_down(VK_SHIFT) {
            mask |= CMIC_MASK_SHIFT_DOWN;
        }
        if key_down(VK_CONTROL) {
            mask |= CMIC_MASK_CONTROL_DOWN;
        }
        let info = CMINVOKECOMMANDINFOEX {
            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
            fMask: mask,
            hwnd: hwnd(request.owner),
            // A command offset passed as MAKEINTRESOURCE.
            lpVerb: PCSTR(offset as usize as *const u8),
            lpVerbW: PCWSTR(offset as usize as *const u16),
            lpDirectoryW: PCWSTR(directory.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ptInvoke: POINT {
                x: request.at.0,
                y: request.at.1,
            },
            ..Default::default()
        };
        // SAFETY: `info` and `directory` outlive the call; the EX struct starts
        // with the plain one, and cbSize says which it is.
        let result = unsafe {
            menu.InvokeCommand(&info as *const CMINVOKECOMMANDINFOEX as *const CMINVOKECOMMANDINFO)
        };
        match result {
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Ok(()),
            other => Ok(other?),
        }
    }

    /// See the portable `warm_up` above. Errors are ignored: it only saves time.
    pub fn warm_up(folder: std::path::PathBuf, names: Vec<std::ffi::OsString>) {
        let _ = std::thread::Builder::new()
            .name("crowbar-menu-warmup".into())
            .spawn(move || {
                let Ok(_com) = Com::init() else {
                    return;
                };
                let Ok(shell) = shell_folder(&folder) else {
                    return;
                };
                let owner = HWND::default();
                let ids = child_ids(&shell, owner, &names);
                // SAFETY: as in `show`: children of `shell`, alive until dropped.
                let menus: Vec<IContextMenu> = ids
                    .0
                    .iter()
                    .filter_map(|&id| {
                        unsafe { shell.GetUIObjectOf(owner, &[id as *const _], None) }.ok()
                    })
                    .chain(unsafe { shell.CreateViewObject(owner) }.ok())
                    .collect();
                for menu in menus {
                    // SAFETY: a menu we own, filled and destroyed here.
                    if let Ok(popup) = unsafe { CreatePopupMenu() }.map(Popup) {
                        let _ =
                            unsafe { menu.QueryContextMenu(popup.0, 0, FIRST, LAST, CMF_NORMAL) };
                    }
                }
            });
    }

    /// Shows the menu at `request.at` and runs or returns what was picked.
    pub fn show(request: &Request<'_>) -> io::Result<Outcome> {
        let start = Instant::now();
        let _com = Com::init()?;
        let owner = hwnd(request.owner);
        let folder = shell_folder(request.folder)?;
        let mut flags = CMF_NORMAL;
        let menu: IContextMenu = match request.target {
            Target::Items(names) => {
                let ids = child_ids(&folder, owner, names);
                if ids.0.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "the items are gone",
                    ));
                }
                let ptrs: Vec<*const ITEMIDLIST> = ids.0.iter().map(|&p| p as *const _).collect();
                flags |= CMF_CANRENAME;
                // SAFETY: the ids are children of `folder` and live until the end
                // of this block; the handler copies what it keeps.
                unsafe { folder.GetUIObjectOf(owner, &ptrs, None) }?
            }
            // SAFETY: a plain COM call on a live folder.
            Target::Background => unsafe { folder.CreateViewObject(owner) }?,
        };
        if request.extended {
            flags |= CMF_EXTENDEDVERBS;
        }
        // SAFETY: creates a menu we own (destroyed by `Popup`).
        let popup = Popup(unsafe { CreatePopupMenu() }?);
        let mut ours = 0;
        if matches!(request.target, Target::Background) {
            let paste = if request.can_paste {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            // SAFETY: static NUL-terminated labels, appended to our own menu.
            unsafe {
                AppendMenuW(
                    popup.0,
                    MF_STRING,
                    ID_REFRESH as usize,
                    windows::core::w!("Refresh"),
                )?;
                AppendMenuW(
                    popup.0,
                    paste,
                    ID_PASTE as usize,
                    windows::core::w!("&Paste"),
                )?;
                AppendMenuW(popup.0, MF_SEPARATOR, 0, PCWSTR::null())?;
            }
            ours = 3;
        }
        // SAFETY: fills our menu, after our items, with ids in FIRST..=LAST.
        unsafe { menu.QueryContextMenu(popup.0, ours, FIRST, LAST, flags) }.ok()?;
        let build = start.elapsed();
        let handlers = Handlers {
            v2: menu.cast().ok(),
            v3: menu.cast().ok(),
        };
        let picked = {
            let _subclass = Subclass::install(owner, &handlers);
            // SAFETY: our menu and window; TPM_RETURNCMD returns the id (0 if none).
            unsafe {
                TrackPopupMenuEx(
                    popup.0,
                    (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                    request.at.0,
                    request.at.1,
                    owner,
                    None,
                )
            }
            .0
        };
        tell_window_where_the_pointer_is(owner);
        let choice = match u32::try_from(picked) {
            Ok(id) if (FIRST..=LAST).contains(&id) => {
                let offset = id - FIRST;
                let name = verb(&menu, offset);
                match name.as_deref().and_then(our_choice) {
                    Some(ours) => ours,
                    None => {
                        invoke(&menu, offset, request)?;
                        Choice::Ran(name)
                    }
                }
            }
            Ok(ID_REFRESH) => Choice::Refresh,
            Ok(ID_PASTE) => Choice::Paste,
            _ => Choice::Nothing,
        };
        Ok(Outcome { choice, build })
    }

    /// While the menu is open the window hears that the pointer left it, and
    /// egui then ignores clicks until the mouse moves. A mouse-move message
    /// with where the pointer is now (if over the window) puts that right, so
    /// a click without moving first still works.
    fn tell_window_where_the_pointer_is(owner: HWND) {
        let (x, y) = cursor_pos();
        let mut p = POINT { x, y };
        let mut client = windows::Win32::Foundation::RECT::default();
        // SAFETY: each call writes one struct of ours; a bad window fails.
        let inside = unsafe {
            ScreenToClient(owner, &mut p).as_bool() && GetClientRect(owner, &mut client).is_ok()
        } && (0..client.right).contains(&p.x)
            && (0..client.bottom).contains(&p.y);
        if !inside {
            return;
        }
        // winit drops a move to the position it already has, so move one
        // pixel aside first, then back.
        let aside = if p.x > 0 { p.x - 1 } else { p.x + 1 };
        for x in [aside, p.x] {
            // Client coordinates as WM_MOUSEMOVE packs them: x low, y high.
            let packed = (x & 0xFFFF) as u32 | ((p.y & 0xFFFF) as u32) << 16;
            // SAFETY: posts a plain message to our own window.
            let _ = unsafe {
                PostMessageW(
                    Some(owner),
                    WM_MOUSEMOVE,
                    WPARAM(0),
                    LPARAM(packed as isize),
                )
            };
        }
    }

    pub fn cursor_pos() -> (i32, i32) {
        let mut p = POINT::default();
        // SAFETY: writes one POINT.
        let _ = unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }

    pub fn client_to_screen(owner: isize, x: i32, y: i32) -> (i32, i32) {
        let mut p = POINT { x, y };
        // SAFETY: writes one POINT; a bad window leaves it unchanged.
        let _ = unsafe { ClientToScreen(hwnd(owner), &mut p) };
        (p.x, p.y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_verbs_are_matched_without_case() {
        assert_eq!(our_choice("rename"), Some(Choice::Rename));
        assert_eq!(our_choice("Copy"), Some(Choice::Copy));
        assert_eq!(our_choice("CUT"), Some(Choice::Cut));
        assert_eq!(our_choice("paste"), Some(Choice::Paste));
        assert_eq!(
            our_choice("delete"),
            None,
            "the shell deletes (Shift = permanent)"
        );
        assert_eq!(our_choice("properties"), None);
    }
}
