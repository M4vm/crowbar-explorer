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
    /// Folders are among the items: "Open in new tab" heads the menu.
    pub new_tab: bool,
    /// The view is split: "Copy to other pane" and "Move to other pane".
    pub other_pane: bool,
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
    /// "Who's using it?", the app's own item.
    WhoUses,
    /// "Open in new tab", the app's own item.
    OpenInNewTab,
    /// "Copy to other pane" (false) or "Move to other pane" (true).
    ToOtherPane {
        moving: bool,
    },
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
pub use crate::shell::win::{client_to_screen, cursor_pos};
#[cfg(windows)]
pub use imp::{run_verb, show, warm_up};

/// Runs the menu's command named `verb` ("properties",
/// "Windows.ModernShare") for `request.target` without showing the menu.
#[cfg(not(windows))]
pub fn run_verb(_request: &Request<'_>, _verb: &str) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the shell menu needs Windows",
    ))
}

/// Builds and drops a menu for `names` in `folder`, and for its background,
/// on a background thread, so the shell extensions' DLLs are loaded before
/// the first right-click (it takes a second the first time, ~0.1 s after).
#[cfg(not(windows))]
pub fn warm_up(_folder: std::path::PathBuf, _names: Vec<OsString>) {}

#[cfg(windows)]
mod imp {
    use super::{our_choice, Choice, Outcome, Request, Target};
    use crate::shell::win::{after_modal_loop, child_ids, hwnd, shell_folder, wide, Com};
    use crowbar_fs_engine::shell_path;
    use std::io;
    use std::time::Instant;
    use windows::core::{Interface, PCSTR, PCWSTR, PSTR};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        DefSubclassProc, IContextMenu, IContextMenu2, IContextMenu3, IShellFolder,
        RemoveWindowSubclass, SetWindowSubclass, CMF_CANRENAME, CMF_EXTENDEDVERBS, CMF_NORMAL,
        CMIC_MASK_CONTROL_DOWN, CMIC_MASK_PTINVOKE, CMIC_MASK_SHIFT_DOWN, CMINVOKECOMMANDINFO,
        CMINVOKECOMMANDINFOEX, GCS_VERBW, SEE_MASK_UNICODE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, TrackPopupMenuEx, HMENU, MF_GRAYED,
        MF_SEPARATOR, MF_STRING, SW_SHOWNORMAL, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_DRAWITEM,
        WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
    };

    /// Command ids the shell may use: `FIRST..=LAST`. 0 means "no choice".
    const FIRST: u32 = 1;
    const LAST: u32 = 0x7FFF;
    /// Our own background items, above the shell's range.
    const ID_REFRESH: u32 = 0x8001;
    const ID_PASTE: u32 = 0x8002;
    const ID_WHO_USES: u32 = 0x8003;
    const ID_NEW_TAB: u32 = 0x8004;
    const ID_COPY_OTHER: u32 = 0x8005;
    const ID_MOVE_OTHER: u32 = 0x8006;
    /// Our subclass id while the menu is open.
    const SUBCLASS_ID: usize = 0x00C0_FFEE;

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

    /// The shell's menu handler for `target` in `folder`.
    fn handler(folder: &IShellFolder, owner: HWND, target: Target<'_>) -> io::Result<IContextMenu> {
        Ok(match target {
            Target::Items(names) => {
                let ids = child_ids(folder, owner, names);
                if ids.0.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "the items are gone",
                    ));
                }
                let ptrs: Vec<*const ITEMIDLIST> = ids.0.iter().map(|&p| p as *const _).collect();
                // SAFETY: the ids are children of `folder` and live until the end
                // of this block; the handler copies what it keeps.
                unsafe { folder.GetUIObjectOf(owner, &ptrs, None) }?
            }
            // SAFETY: a plain COM call on a live folder.
            Target::Background => unsafe { folder.CreateViewObject(owner) }?,
        })
    }

    /// The verbs of every command in `menu`, filled with `used` ids.
    fn verbs_of(menu: &IContextMenu, used: u32) -> Vec<(u32, String)> {
        (0..used)
            .filter_map(|offset| verb(menu, offset).map(|v| (offset, v)))
            .collect()
    }

    /// Fills `popup` with `menu`'s commands; how many ids they use.
    fn fill(menu: &IContextMenu, popup: &Popup, flags: u32) -> io::Result<u32> {
        // SAFETY: fills our own menu with ids in FIRST..=LAST.
        let hr = unsafe { menu.QueryContextMenu(popup.0, 0, FIRST, LAST, flags) };
        hr.ok()?;
        // A success code's low word is the number of ids used.
        Ok((hr.0 as u32) & 0xFFFF)
    }

    /// See the portable `run_verb` above.
    pub fn run_verb(request: &Request<'_>, wanted: &str) -> io::Result<()> {
        let _com = Com::init()?;
        let owner = hwnd(request.owner);
        let folder = shell_folder(request.folder)?;
        let menu = handler(&folder, owner, request.target)?;
        // SAFETY: creates a menu we own (destroyed by `Popup`).
        let popup = Popup(unsafe { CreatePopupMenu() }?);
        let used = fill(&menu, &popup, CMF_NORMAL)?;
        let offset = verbs_of(&menu, used)
            .into_iter()
            .find(|(_, v)| v.eq_ignore_ascii_case(wanted))
            .map(|(offset, _)| offset)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no {wanted} here")))?;
        invoke(&menu, offset, request)
    }

    /// The verbs the menu for `names` in `folder` offers (for tests).
    #[cfg(test)]
    pub fn verbs(
        folder: &std::path::Path,
        names: &[std::ffi::OsString],
    ) -> io::Result<Vec<String>> {
        let _com = Com::init()?;
        let owner = HWND::default();
        let shell = shell_folder(folder)?;
        let menu = handler(&shell, owner, Target::Items(names))?;
        // SAFETY: creates a menu we own (destroyed by `Popup`).
        let popup = Popup(unsafe { CreatePopupMenu() }?);
        let used = fill(&menu, &popup, CMF_NORMAL)?;
        Ok(verbs_of(&menu, used).into_iter().map(|(_, v)| v).collect())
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
        if matches!(request.target, Target::Items(_)) && request.new_tab {
            // SAFETY: a static NUL-terminated label, appended to our own menu.
            unsafe {
                AppendMenuW(
                    popup.0,
                    MF_STRING,
                    ID_NEW_TAB as usize,
                    windows::core::w!("Open in new &tab"),
                )?;
                AppendMenuW(popup.0, MF_SEPARATOR, 0, PCWSTR::null())?;
            }
            ours = 2;
        }
        // SAFETY: fills our menu, after our items, with ids in FIRST..=LAST.
        unsafe { menu.QueryContextMenu(popup.0, ours, FIRST, LAST, flags) }.ok()?;
        if matches!(request.target, Target::Items(_)) {
            // SAFETY: a static NUL-terminated label, appended to our own menu.
            unsafe {
                AppendMenuW(popup.0, MF_SEPARATOR, 0, PCWSTR::null())?;
                AppendMenuW(
                    popup.0,
                    MF_STRING,
                    ID_WHO_USES as usize,
                    windows::core::w!("Who's using it?"),
                )?;
                if request.other_pane {
                    AppendMenuW(
                        popup.0,
                        MF_STRING,
                        ID_COPY_OTHER as usize,
                        windows::core::w!("Copy to other pane\tShift+F5"),
                    )?;
                    AppendMenuW(
                        popup.0,
                        MF_STRING,
                        ID_MOVE_OTHER as usize,
                        windows::core::w!("Move to other pane\tShift+F6"),
                    )?;
                }
            }
        }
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
        after_modal_loop(owner, false);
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
            Ok(ID_WHO_USES) => Choice::WhoUses,
            Ok(ID_NEW_TAB) => Choice::OpenInNewTab,
            Ok(ID_COPY_OTHER) => Choice::ToOtherPane { moving: false },
            Ok(ID_MOVE_OTHER) => Choice::ToOtherPane { moving: true },
            _ => Choice::Nothing,
        };
        Ok(Outcome { choice, build })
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

    /// Properties and Share are found by verb, as the command bar runs them.
    #[cfg(windows)]
    #[test]
    fn files_offer_properties_and_share() {
        let windir = std::path::PathBuf::from(std::env::var_os("WINDIR").expect("WINDIR"));
        let verbs = imp::verbs(&windir, &[OsString::from("notepad.exe")]).expect("menu");
        eprintln!("{verbs:?}");
        let has = |v: &str| verbs.iter().any(|x| x.eq_ignore_ascii_case(v));
        assert!(has("properties"), "{verbs:?}");
        assert!(has("Windows.ModernShare"), "{verbs:?}");
    }
}
