//! Drag and drop with Explorer, the desktop and other programs.
//!
//! - **Out:** dragging rows hands the shell's own data object for them to
//!   `SHDoDragDrop`, so any target (Explorer, the desktop, mail, editors)
//!   gets what it would get from Explorer, drag image included. The target
//!   does the copy or move.
//! - **In:** our `IDropTarget` replaces winit's (whose drops carry no effect
//!   and no target folder). It reads the paths (`CF_HDROP`), picks copy or
//!   move the way Explorer does, and sends the operation to the app, which
//!   runs it on the file-operation thread like a paste. Dropping on a folder
//!   row goes into that folder; anywhere else, into the open folder.
//!
//! The drop target runs on the UI thread between frames (OLE calls it from
//! the message loop). It only reads `Zone`, which the app rewrites each
//! frame, and sends `Dropped` over a channel: it never touches app state.
//!
//! The above is Windows. Linux has the same rules and zone, with drags of
//! its own (`dragdrop/linux.rs`).

// Not every rule below has a use on every system.
#![cfg_attr(not(windows), allow(dead_code))]

use crowbar_fs_engine::Op;
use std::path::{Path, PathBuf};

/// What a drop does with the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Copy,
    Move,
}

/// The modifier keys held during the drag.
#[derive(Debug, Clone, Copy, Default)]
pub struct Keys {
    pub ctrl: bool,
    pub shift: bool,
}

/// What the drag source allows.
#[derive(Debug, Clone, Copy)]
pub struct Allowed {
    pub copy: bool,
    pub moving: bool,
}

/// Explorer's rule: Ctrl copies, Shift moves, and with neither, items move
/// within a volume and are copied to another one. Ctrl+Shift (a shortcut in
/// Explorer) is not offered yet. `None`: no drop here.
pub fn choose(keys: Keys, allowed: Allowed, same_volume: bool) -> Option<Kind> {
    let ok = |kind: Kind| match kind {
        Kind::Copy => allowed.copy,
        Kind::Move => allowed.moving,
    };
    match (keys.ctrl, keys.shift) {
        (true, true) => None,
        (true, false) => ok(Kind::Copy).then_some(Kind::Copy),
        (false, true) => ok(Kind::Move).then_some(Kind::Move),
        (false, false) => {
            let order = if same_volume {
                [Kind::Move, Kind::Copy]
            } else {
                [Kind::Copy, Kind::Move]
            };
            order.into_iter().find(|&kind| ok(kind))
        }
    }
}

/// The path without a `\\?\` prefix and in lower case, for comparing.
/// String work only: no disk access.
#[cfg(windows)]
pub fn plain(p: &Path) -> PathBuf {
    let p = crowbar_fs_engine::shell_path(p);
    PathBuf::from(p.as_os_str().to_ascii_lowercase())
}

/// Elsewhere `Photos` and `photos` are two folders: the path as it is.
#[cfg(not(windows))]
pub fn plain(p: &Path) -> &Path {
    p
}

/// The same folder (on Windows ignoring case and a `\\?\` prefix).
pub fn same_path(a: &Path, b: &Path) -> bool {
    plain(a) == plain(b)
}

/// `path` is `folder` or somewhere inside it.
fn is_inside(path: &Path, folder: &Path) -> bool {
    plain(path).starts_with(plain(folder))
}

/// Both paths are on the same drive or share (`C:`, `\\server\share`).
pub fn same_volume(a: &Path, b: &Path) -> bool {
    let (a, b) = (plain(a), plain(b));
    match (a.components().next(), b.components().next()) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// The operation for dropping `paths` into `dest`, or `None` if it would do
/// nothing or is not allowed: into one of the dragged folders (or below
/// one), or a move into the folder the items are already in.
pub fn drop_op(paths: &[PathBuf], dest: &Path, kind: Kind) -> Option<Op> {
    if paths.is_empty() || paths.iter().any(|p| is_inside(dest, p)) {
        return None;
    }
    let dest = dest.to_path_buf();
    match kind {
        // Copying into their own folder makes "name - Copy", as in Explorer.
        Kind::Copy => Some(Op::Copy {
            sources: paths.to_vec(),
            dest,
        }),
        Kind::Move => {
            let sources: Vec<PathBuf> = paths
                .iter()
                .filter(|p| !p.parent().is_some_and(|parent| same_path(parent, &dest)))
                .cloned()
                .collect();
            (!sources.is_empty()).then_some(Op::Move { sources, dest })
        }
    }
}

/// A folder row on screen, as the drop target sees it.
#[derive(Debug, Clone)]
pub struct ZoneRow {
    /// The pane it is in.
    pub pane: u64,
    pub flat: usize,
    /// Where it was drawn, in window points.
    pub rect: egui::Rect,
    pub path: PathBuf,
}

/// What the drop target needs to know about the window, rewritten each frame.
#[derive(Debug, Default)]
pub struct Zone {
    /// The focused pane's folder: where a drop on no pane goes.
    pub folder: PathBuf,
    /// Physical pixels per egui point.
    pub scale: f32,
    /// Each pane drawn last frame: its id, its area (window points) and its
    /// folder, where a drop on it off the folder rows goes.
    pub panes: Vec<(u64, egui::Rect, PathBuf)>,
    /// The folder rows drawn last frame.
    pub rows: Vec<ZoneRow>,
    /// Set by the drop target: the folder row a drop would go into (its
    /// pane, and the row), to highlight it. `None` when no drag is over one.
    pub hover: Option<(u64, usize)>,
    /// The drag over the window, for the label under the pointer.
    #[cfg(target_os = "linux")]
    pub says: Option<linux::Says>,
    /// The frame being drawn. The desktop's thread reads the zone at any
    /// moment, and must not find it half filled.
    #[cfg(target_os = "linux")]
    draft: Option<Box<Zone>>,
}

impl Zone {
    /// Where the frame being drawn is written.
    pub fn drawing(&mut self) -> &mut Zone {
        #[cfg(target_os = "linux")]
        return self.draft.get_or_insert_default();
        #[cfg(not(target_os = "linux"))]
        self
    }

    /// The frame is drawn: drops go by it from now on.
    #[cfg(target_os = "linux")]
    pub fn drawn(&mut self) {
        if let Some(draft) = &mut self.draft {
            std::mem::swap(&mut self.folder, &mut draft.folder);
            std::mem::swap(&mut self.panes, &mut draft.panes);
            std::mem::swap(&mut self.rows, &mut draft.rows);
            self.scale = draft.scale;
        }
    }

    /// Where a drop at `at` (window points) goes, and the folder row it is on.
    pub fn target_at(&self, at: egui::Pos2) -> (PathBuf, Option<(u64, usize)>) {
        if let Some(row) = self.rows.iter().find(|row| row.rect.contains(at)) {
            return (row.path.clone(), Some((row.pane, row.flat)));
        }
        match self.panes.iter().find(|(_, rect, _)| rect.contains(at)) {
            Some((_, _, folder)) => (folder.clone(), None),
            None => (self.folder.clone(), None),
        }
    }
}

/// A drop the app should carry out.
#[derive(Debug)]
pub struct Dropped {
    pub op: Op,
    /// The folder the items go into.
    pub into: PathBuf,
}

#[cfg(windows)]
pub use imp::{drag_out, left_button_down, register, Registration};

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub use linux::{register, Registration};

#[cfg(not(any(windows, target_os = "linux")))]
pub use portable::{drag_out, left_button_down, register, Registration};

#[cfg(not(any(windows, target_os = "linux")))]
mod portable {
    use super::{Dropped, Zone};
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    /// Nothing to undo without a drop target.
    pub struct Registration;

    pub fn register(
        _owner: isize,
        _zone: Arc<Mutex<Zone>>,
        _drops: crossbeam_channel::Sender<Dropped>,
        _ctx: egui::Context,
    ) -> io::Result<Registration> {
        Ok(Registration)
    }

    pub fn drag_out(_owner: isize, _folder: &Path, _names: &[OsString]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "drag and drop needs Windows",
        ))
    }

    pub fn left_button_down() -> bool {
        false
    }
}

#[cfg(windows)]
mod imp {
    use super::{choose, drop_op, same_volume, Allowed, Dropped, Keys, Kind, Zone};
    use crate::shell::clipboard::query_files;
    use crate::shell::win::{after_modal_loop, child_ids, hwnd, shell_folder, Com};
    use crossbeam_channel::Sender;
    use std::cell::RefCell;
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use windows::core::{implement, Ref};
    use windows::Win32::Foundation::{GlobalFree, HWND, POINT, POINTL};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::System::Com::{
        CoCreateInstance, IDataObject, CLSCTX_INPROC_SERVER, DVASPECT_CONTENT, FORMATETC,
        STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
    };
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{
        IDropTarget, IDropTarget_Impl, OleInitialize, RegisterDragDrop, ReleaseStgMedium,
        RevokeDragDrop, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE,
        DROPEFFECT_NONE,
    };
    use windows::Win32::System::SystemServices::{MK_CONTROL, MK_SHIFT, MODIFIERKEYS_FLAGS};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        CLSID_DragDropHelper, IDropTargetHelper, SHDoDragDrop, CFSTR_DROPDESCRIPTION,
        DROPDESCRIPTION, DROPIMAGETYPE, DROPIMAGE_COPY, DROPIMAGE_INVALID, DROPIMAGE_MOVE,
        DROPIMAGE_NONE, HDROP,
    };

    /// Our drop target, registered on the window until dropped.
    pub struct Registration {
        hwnd: HWND,
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            // SAFETY: revokes the target `register` put on this window.
            let _ = unsafe { RevokeDragDrop(self.hwnd) };
        }
    }

    /// Puts our drop target on the window. winit's must be off
    /// (`ViewportBuilder::with_drag_and_drop(false)`), or registering fails.
    pub fn register(
        owner: isize,
        zone: Arc<Mutex<Zone>>,
        drops: Sender<Dropped>,
        ctx: egui::Context,
    ) -> io::Result<Registration> {
        let hwnd = hwnd(owner);
        // SAFETY: OLE on the UI thread (drag and drop needs it, not just COM);
        // left initialized for the life of the process.
        unsafe { OleInitialize(None) }?;
        // The drag image under the pointer while over our window. Optional.
        // SAFETY: creates an in-process shell object.
        let helper: Option<IDropTargetHelper> =
            unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }.ok();
        let target: IDropTarget = Target {
            ui: OnUiThread(UiParts {
                hwnd,
                helper,
                paths: RefCell::new(Vec::new()),
                data: RefCell::new(None),
                described: RefCell::new(None),
            }),
            zone,
            drops,
            ctx,
        }
        .into();
        // SAFETY: our window and a live target; OLE keeps a reference.
        unsafe { RegisterDragDrop(hwnd, &target) }?;
        Ok(Registration { hwnd })
    }

    #[implement(IDropTarget)]
    struct Target {
        ui: OnUiThread<UiParts>,
        zone: Arc<Mutex<Zone>>,
        drops: Sender<Dropped>,
        ctx: egui::Context,
    }

    /// The parts of the target that belong to the UI thread.
    struct UiParts {
        hwnd: HWND,
        helper: Option<IDropTargetHelper>,
        /// The paths being dragged over us, read once at DragEnter.
        paths: RefCell<Vec<PathBuf>>,
        /// The drag's data object, for its drop description.
        data: RefCell<Option<IDataObject>>,
        /// The drop description last written, to write only changes.
        described: RefCell<Option<(DROPIMAGETYPE, PathBuf)>>,
    }

    /// Only ever used on the UI thread. `#[implement]` wants a `Send + Sync`
    /// object, but OLE calls a registered drop target only on the thread
    /// that registered it (an STA), so nothing here crosses threads.
    struct OnUiThread<T>(T);

    // SAFETY: see `OnUiThread`: OLE never calls the target from another thread.
    unsafe impl<T> Send for OnUiThread<T> {}
    // SAFETY: as above.
    unsafe impl<T> Sync for OnUiThread<T> {}

    impl Target {
        /// The effect a drop at `pt` would have, and its operation.
        /// Updates the highlighted folder row.
        fn decide(
            &self,
            keys: MODIFIERKEYS_FLAGS,
            pt: &POINTL,
            allowed: DROPEFFECT,
        ) -> (DROPEFFECT, Option<Dropped>) {
            let paths = self.ui.0.paths.borrow();
            let mut p = POINT { x: pt.x, y: pt.y };
            // SAFETY: writes one POINT; our own window.
            let _ = unsafe { ScreenToClient(self.ui.0.hwnd, &mut p) };
            // Only the UI thread locks the zone, never across a drag, so this
            // succeeds; if not, refuse rather than wait.
            let Ok(mut zone) = self.zone.try_lock() else {
                return (DROPEFFECT_NONE, None);
            };
            let scale = if zone.scale > 0.0 { zone.scale } else { 1.0 };
            let at = egui::pos2(p.x as f32 / scale, p.y as f32 / scale);
            let (dest, row) = zone.target_at(at);
            let keys = Keys {
                ctrl: keys.0 & MK_CONTROL.0 != 0,
                shift: keys.0 & MK_SHIFT.0 != 0,
            };
            let allowed = Allowed {
                copy: allowed.0 & DROPEFFECT_COPY.0 != 0,
                moving: allowed.0 & DROPEFFECT_MOVE.0 != 0,
            };
            // No folder (search results' background): nowhere to drop.
            // Nor into an archive: read-only here.
            let into = Some(&dest)
                .filter(|d| !d.as_os_str().is_empty() && !crowbar_fs_engine::archive::is_inside(d))
                // Nor into the Recycle Bin: Del does that.
                .filter(|d| crowbar_fs_engine::recycle_bin::bin_of(d).is_none());
            let dropped = into.and(paths.first()).and_then(|first| {
                let kind = choose(keys, allowed, same_volume(first, &dest))?;
                let op = drop_op(&paths, &dest, kind)?;
                Some((kind, Dropped { op, into: dest }))
            });
            match &dropped {
                Some((Kind::Copy, d)) => self.describe(DROPIMAGE_COPY, "Copy to %1", &d.into),
                Some((Kind::Move, d)) => self.describe(DROPIMAGE_MOVE, "Move to %1", &d.into),
                None => self.describe(DROPIMAGE_NONE, "", Path::new("")),
            }
            let hover = row.filter(|_| dropped.is_some());
            if zone.hover != hover {
                zone.hover = hover;
                self.ctx.request_repaint();
            }
            match dropped {
                Some((Kind::Copy, d)) => (DROPEFFECT_COPY, Some(d)),
                Some((Kind::Move, d)) => (DROPEFFECT_MOVE, Some(d)),
                None => (DROPEFFECT_NONE, None),
            }
        }

        /// Explorer's drop description ("Move to inbox") in the drag's data
        /// object, so the drag image says what a drop here does. Without one
        /// it keeps showing whatever an earlier target last said.
        fn describe(&self, image: DROPIMAGETYPE, message: &str, folder: &Path) {
            let key = Some((image, folder.to_path_buf()));
            if *self.ui.0.described.borrow() == key {
                return;
            }
            if let Some(data) = self.ui.0.data.borrow().as_ref() {
                let name = folder.file_name().unwrap_or(folder.as_os_str());
                set_drop_description(data, image, message, name);
            }
            *self.ui.0.described.borrow_mut() = key;
        }

        /// The drag left us: hand the description back to the next target.
        fn forget_drag(&self) {
            if let Some(data) = self.ui.0.data.borrow_mut().take() {
                set_drop_description(&data, DROPIMAGE_INVALID, "", OsStr::new(""));
            }
            self.ui.0.described.borrow_mut().take();
            self.ui.0.paths.borrow_mut().clear();
            self.clear_hover();
        }

        fn clear_hover(&self) {
            if let Ok(mut zone) = self.zone.try_lock() {
                if zone.hover.take().is_some() {
                    self.ctx.request_repaint();
                }
            }
        }
    }

    impl IDropTarget_Impl for Target_Impl {
        fn DragEnter(
            &self,
            data: Ref<IDataObject>,
            keys: MODIFIERKEYS_FLAGS,
            pt: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            *self.ui.0.paths.borrow_mut() = data.as_ref().map(files_in).unwrap_or_default();
            *self.ui.0.data.borrow_mut() = data.as_ref().cloned();
            self.ui.0.described.borrow_mut().take();
            // SAFETY: OLE passes a valid in/out effect.
            let allowed = unsafe { *effect };
            let (chosen, _) = self.decide(keys, pt, allowed);
            // SAFETY: as above.
            unsafe { *effect = chosen };
            if let (Some(helper), Some(data)) = (&self.ui.0.helper, data.as_ref()) {
                // SAFETY: plain COM call with our window and OLE's data object.
                let _ = unsafe {
                    helper.DragEnter(self.ui.0.hwnd, data, &POINT { x: pt.x, y: pt.y }, chosen)
                };
            }
            Ok(())
        }

        fn DragOver(
            &self,
            keys: MODIFIERKEYS_FLAGS,
            pt: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            // SAFETY: OLE passes a valid in/out effect.
            let allowed = unsafe { *effect };
            let (chosen, _) = self.decide(keys, pt, allowed);
            // SAFETY: as above.
            unsafe { *effect = chosen };
            if let Some(helper) = &self.ui.0.helper {
                // SAFETY: plain COM call.
                let _ = unsafe { helper.DragOver(&POINT { x: pt.x, y: pt.y }, chosen) };
            }
            Ok(())
        }

        fn DragLeave(&self) -> windows::core::Result<()> {
            self.forget_drag();
            if let Some(helper) = &self.ui.0.helper {
                // SAFETY: plain COM call.
                let _ = unsafe { helper.DragLeave() };
            }
            Ok(())
        }

        fn Drop(
            &self,
            data: Ref<IDataObject>,
            keys: MODIFIERKEYS_FLAGS,
            pt: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            // SAFETY: OLE passes a valid in/out effect.
            let allowed = unsafe { *effect };
            let (chosen, dropped) = self.decide(keys, pt, allowed);
            self.forget_drag();
            if let (Some(helper), Some(data)) = (&self.ui.0.helper, data.as_ref()) {
                // SAFETY: plain COM call with OLE's data object.
                let _ = unsafe { helper.Drop(data, &POINT { x: pt.x, y: pt.y }, chosen) };
            }
            if let Some(dropped) = dropped {
                let _ = self.drops.send(dropped);
                self.ctx.request_repaint();
            }
            // A move runs later, on our file-operation thread. Answering
            // "move" would let a source that deletes moved items itself do so
            // before we have them, so a move answers "none" (Explorer's
            // optimized move: the target did the work, the source does nothing).
            let answer = if chosen == DROPEFFECT_MOVE {
                DROPEFFECT_NONE
            } else {
                chosen
            };
            // SAFETY: as above.
            unsafe { *effect = answer };
            Ok(())
        }
    }

    /// Writes a `DROPDESCRIPTION` into the data object. `%1` in `message`
    /// is replaced by `insert`. Failures only lose the label.
    fn set_drop_description(
        data: &IDataObject,
        image: DROPIMAGETYPE,
        message: &str,
        insert: &OsStr,
    ) {
        // NUL-terminated, cut to fit. (The struct is packed: fill locals.)
        let fill = |units: &mut dyn Iterator<Item = u16>| {
            let mut out = [0u16; 260];
            for (dst, src) in out[..259].iter_mut().zip(units) {
                *dst = src;
            }
            out
        };
        let description = DROPDESCRIPTION {
            r#type: image,
            szMessage: fill(&mut message.encode_utf16()),
            szInsert: fill(&mut insert.encode_wide()),
        };
        // SAFETY: a static NUL-terminated name; registering is idempotent.
        let format = unsafe { RegisterClipboardFormatW(CFSTR_DROPDESCRIPTION) };
        let Ok(format) = u16::try_from(format) else {
            return;
        };
        let size = std::mem::size_of::<DROPDESCRIPTION>();
        // SAFETY: allocates and fills a block of exactly `size` bytes, then
        // gives it to the data object (fRelease = TRUE); we free it only if
        // the data object refused it.
        unsafe {
            let Ok(block) = GlobalAlloc(GMEM_MOVEABLE, size) else {
                return;
            };
            let target = GlobalLock(block) as *mut DROPDESCRIPTION;
            if target.is_null() {
                let _ = GlobalFree(Some(block));
                return;
            }
            target.write(description);
            let _ = GlobalUnlock(block);
            let medium = STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: block },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            };
            let format = FORMATETC {
                cfFormat: format,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            if data.SetData(&format, &medium, true).is_err() {
                let _ = GlobalFree(Some(block));
            }
        }
    }

    /// The file paths in a data object, if it carries any (`CF_HDROP`).
    fn files_in(data: &IDataObject) -> Vec<PathBuf> {
        let format = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: asks for an HGLOBAL; on success the medium is ours to release.
        let Ok(mut medium) = (unsafe { data.GetData(&format) }) else {
            return Vec::new();
        };
        // SAFETY: TYMED_HGLOBAL was asked for, so `hGlobal` is the live field.
        let paths = query_files(HDROP(unsafe { medium.u.hGlobal }.0));
        // SAFETY: releases the medium GetData gave us, once.
        unsafe { ReleaseStgMedium(&mut medium) };
        paths
    }

    /// Drags `names` in `folder` out of the window. Returns when the drag
    /// ends; the target does the copy or move. The window gets no input
    /// while it runs (a modal loop, like a menu's).
    pub fn drag_out(owner: isize, folder: &Path, names: &[OsString]) -> io::Result<()> {
        let _com = Com::init()?;
        let window = hwnd(owner);
        let shell = shell_folder(folder)?;
        let ids = child_ids(&shell, window, names);
        if ids.0.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the items are gone",
            ));
        }
        let ptrs: Vec<*const ITEMIDLIST> = ids.0.iter().map(|&p| p as *const _).collect();
        // SAFETY: the ids are children of `shell` and live until the end of
        // this function; the data object copies what it keeps.
        let data: IDataObject = unsafe { shell.GetUIObjectOf(window, &ptrs, None) }?;
        let allowed = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0 | DROPEFFECT_LINK.0);
        // SAFETY: our window and a live data object; the shell supplies the
        // drop source and the drag image.
        let result = unsafe { SHDoDragDrop(Some(window), &data, None, allowed) };
        after_modal_loop(window, true);
        result.map(|_| ()).map_err(io::Error::from)
    }

    /// The left mouse button is down right now (not as of the last message).
    pub fn left_button_down() -> bool {
        // SAFETY: a plain state query.
        let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) };
        state < 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Keys = Keys {
        ctrl: false,
        shift: false,
    };
    const BOTH: Allowed = Allowed {
        copy: true,
        moving: true,
    };

    #[test]
    fn explorer_rules_pick_copy_or_move() {
        assert_eq!(choose(NONE, BOTH, true), Some(Kind::Move));
        assert_eq!(choose(NONE, BOTH, false), Some(Kind::Copy));
        let ctrl = Keys { ctrl: true, ..NONE };
        let shift = Keys {
            shift: true,
            ..NONE
        };
        assert_eq!(choose(ctrl, BOTH, true), Some(Kind::Copy));
        assert_eq!(choose(shift, BOTH, false), Some(Kind::Move));
        assert_eq!(
            choose(
                Keys {
                    ctrl: true,
                    shift: true
                },
                BOTH,
                true
            ),
            None
        );
    }

    #[test]
    fn what_the_source_allows_wins() {
        let copy_only = Allowed {
            copy: true,
            moving: false,
        };
        // Same volume would move, but only copying is allowed.
        assert_eq!(choose(NONE, copy_only, true), Some(Kind::Copy));
        let shift = Keys {
            shift: true,
            ..NONE
        };
        assert_eq!(choose(shift, copy_only, true), None);
    }

    // Windows paths: elsewhere a backslash is not a separator.
    #[cfg(windows)]
    #[test]
    fn volumes_compare_by_drive_or_share() {
        assert!(same_volume(Path::new(r"C:\a\b"), Path::new(r"c:\x")));
        assert!(!same_volume(Path::new(r"C:\a"), Path::new(r"D:\a")));
        assert!(same_volume(Path::new(r"\\?\C:\a"), Path::new(r"C:\b")));
        assert!(same_volume(
            Path::new(r"\\srv\share\a"),
            Path::new(r"\\SRV\Share\b")
        ));
        assert!(!same_volume(
            Path::new(r"\\srv\one\a"),
            Path::new(r"\\srv\two\a")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_cannot_be_dropped_into_itself_or_below() {
        let dragged = vec![PathBuf::from(r"C:\top\photos")];
        assert!(drop_op(&dragged, Path::new(r"C:\top\photos"), Kind::Move).is_none());
        assert!(drop_op(&dragged, Path::new(r"C:\top\Photos\2024"), Kind::Copy).is_none());
        assert!(drop_op(&dragged, Path::new(r"C:\top\photos-old"), Kind::Move).is_some());
    }

    #[cfg(windows)]
    #[test]
    fn moving_into_the_same_folder_does_nothing_but_copying_duplicates() {
        let dragged = vec![PathBuf::from(r"C:\top\a.txt")];
        assert!(drop_op(&dragged, Path::new(r"C:\Top"), Kind::Move).is_none());
        assert!(matches!(
            drop_op(&dragged, Path::new(r"C:\top"), Kind::Copy),
            Some(Op::Copy { .. })
        ));
    }

    #[test]
    fn a_drop_off_the_rows_goes_into_the_open_folder() {
        let zone = Zone {
            folder: PathBuf::from(r"C:\top"),
            scale: 1.0,
            panes: Vec::new(),
            rows: vec![ZoneRow {
                pane: 1,
                flat: 7,
                rect: egui::Rect::from_min_max(egui::pos2(0.0, 40.0), egui::pos2(500.0, 60.0)),
                path: PathBuf::from(r"C:\top\sub"),
            }],
            ..Zone::default()
        };
        assert_eq!(
            zone.target_at(egui::pos2(10.0, 50.0)),
            (PathBuf::from(r"C:\top\sub"), Some((1, 7)))
        );
        assert_eq!(
            zone.target_at(egui::pos2(10.0, 80.0)),
            (PathBuf::from(r"C:\top"), None)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_half_drawn_frame_is_not_seen() {
        let mut zone = Zone::default();
        let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(10.0, 10.0));
        let at = area.center();
        zone.drawing().panes.push((1, area, "/a".into()));
        zone.drawn();
        assert_eq!(zone.target_at(at).0, PathBuf::from("/a"));
        // The next frame has begun, with no pane drawn yet.
        zone.drawing().panes.clear();
        zone.drawing().folder = "/b".into();
        assert_eq!(zone.target_at(at).0, PathBuf::from("/a"));
        zone.drawing().panes.push((1, area, "/b".into()));
        zone.drawn();
        assert_eq!(zone.target_at(at).0, PathBuf::from("/b"));
    }

    #[test]
    fn a_drop_on_a_pane_goes_into_its_folder() {
        let left = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(400.0, 600.0));
        let right = egui::Rect::from_min_max(egui::pos2(400.0, 0.0), egui::pos2(800.0, 600.0));
        let zone = Zone {
            folder: PathBuf::from(r"C:\left"),
            scale: 1.0,
            panes: vec![
                (1, left, PathBuf::from(r"C:\left")),
                (2, right, PathBuf::from(r"D:\right")),
            ],
            rows: vec![ZoneRow {
                pane: 2,
                flat: 3,
                rect: egui::Rect::from_min_max(egui::pos2(400.0, 40.0), egui::pos2(800.0, 60.0)),
                path: PathBuf::from(r"D:\right\sub"),
            }],
            ..Zone::default()
        };
        assert_eq!(
            zone.target_at(egui::pos2(500.0, 50.0)),
            (PathBuf::from(r"D:\right\sub"), Some((2, 3)))
        );
        assert_eq!(
            zone.target_at(egui::pos2(500.0, 300.0)),
            (PathBuf::from(r"D:\right"), None)
        );
        assert_eq!(
            zone.target_at(egui::pos2(100.0, 300.0)),
            (PathBuf::from(r"C:\left"), None)
        );
    }
}
