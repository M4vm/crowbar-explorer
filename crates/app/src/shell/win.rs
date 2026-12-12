//! Pieces the shell modules share: COM on the UI thread, shell folders and
//! item ids, and putting the window's pointer state right after a modal
//! Windows loop (a menu or a drag) has swallowed its mouse messages.

use crowbar_fs_engine::shell_path;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RPC_E_CHANGED_MODE, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_SFObject, IShellFolder, IShellItem, SHCreateItemFromParsingName, SHGetDesktopFolder,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetCursorPos, PostMessageW, WM_LBUTTONUP, WM_MOUSEMOVE,
};

pub(super) fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

pub(super) fn hwnd(owner: isize) -> HWND {
    HWND(owner as *mut _)
}

/// COM on this thread for as long as it lives. winit has normally
/// initialized OLE here already; then this only adds a reference.
pub(super) struct Com(bool);

impl Com {
    pub(super) fn init() -> io::Result<Self> {
        // SAFETY: no pointers; balanced in Drop when it succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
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
pub(super) struct Pidls(pub(super) Vec<*mut ITEMIDLIST>);

impl Drop for Pidls {
    fn drop(&mut self) {
        for &pidl in &self.0 {
            // SAFETY: each was allocated by ParseDisplayName for us.
            unsafe { CoTaskMemFree(Some(pidl as *const _)) };
        }
    }
}

/// The folder as a shell folder.
///
/// An empty path is the desktop, the root of the shell's namespace: its
/// children include every full path, for items from different folders
/// (search results).
pub(super) fn shell_folder(path: &std::path::Path) -> io::Result<IShellFolder> {
    if path.as_os_str().is_empty() {
        // SAFETY: no arguments; returns an owned interface.
        return Ok(unsafe { SHGetDesktopFolder() }?);
    }
    let path = wide(shell_path(path).as_os_str());
    // SAFETY: a NUL-terminated path that outlives the call.
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None) }?;
    // SAFETY: a plain COM call on a live item.
    Ok(unsafe { item.BindToHandler(None, &BHID_SFObject) }?)
}

/// Item ids for `names` in `folder`. Names that no longer exist are left out.
pub(super) fn child_ids(folder: &IShellFolder, owner: HWND, names: &[std::ffi::OsString]) -> Pidls {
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

/// A modal loop (menu, drag) takes the window's mouse messages. Afterwards
/// the window believes the pointer left it, so egui ignores clicks until the
/// mouse moves: a mouse move to where the pointer is now (if over the window)
/// puts that right. After a drag, which also swallows the left button's
/// release, `left_up` sends that release too, so winit lets go of the mouse
/// capture it took at the press (or later clicks outside would come to us).
pub(super) fn after_modal_loop(owner: HWND, left_up: bool) {
    let (x, y) = cursor_pos();
    let mut p = POINT { x, y };
    let mut client = windows::Win32::Foundation::RECT::default();
    // SAFETY: each call writes one struct of ours; a bad window fails.
    let mapped = unsafe { ScreenToClient(owner, &mut p).as_bool() };
    let inside = mapped
        // SAFETY: as above.
        && unsafe { GetClientRect(owner, &mut client) }.is_ok()
        && (0..client.right).contains(&p.x)
        && (0..client.bottom).contains(&p.y);
    // Client coordinates as mouse messages pack them: x low, y high.
    let packed = |x: i32| LPARAM(((x & 0xFFFF) as u32 | ((p.y & 0xFFFF) as u32) << 16) as isize);
    let post = |msg: u32, at: LPARAM| {
        // SAFETY: posts a plain message to our own window.
        let _ = unsafe { PostMessageW(Some(owner), msg, WPARAM(0), at) };
    };
    if inside {
        // winit drops a move to the position it already has, so move one
        // pixel aside first, then back.
        let aside = if p.x > 0 { p.x - 1 } else { p.x + 1 };
        post(WM_MOUSEMOVE, packed(aside));
        post(WM_MOUSEMOVE, packed(p.x));
    }
    if left_up && mapped {
        post(WM_LBUTTONUP, packed(p.x));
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
