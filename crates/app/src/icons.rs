//! File type icons from the shell (the ones Explorer shows), one per type
//! and size, made on a thread of their own and kept for the session.
//!
//! Most icons come from the type alone (`SHGFI_USEFILEATTRIBUTES`): the file
//! is never opened. Types whose files carry their own icon (programs,
//! shortcuts, icon files: [`OWN`]) are asked for per file, on a second
//! thread so a slow file never holds up type icons. Cloud files and files on
//! network drives are never opened: they keep their type's icon, which also
//! stands in while a file's own icon is being made.
//!
//! On Linux they come from the desktop's icon theme
//! ([`crowbar_fs_engine::icon_theme`]), by type alone.

use crate::folder::FolderModel;
use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::Entry;
use egui::{ColorImage, TextureHandle, TextureId, TextureOptions};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Extensions whose files each have an icon of their own, as in Explorer.
const OWN: [&str; 7] = ["exe", "lnk", "ico", "cur", "url", "cpl", "scr"];

/// Per-file icons kept before the oldest finished ones are dropped.
const OWN_CAP: usize = 1024;

/// Icons that come within this long show in one frame, not one each.
const TOGETHER: Duration = Duration::from_millis(30);

/// The shell's icon sizes, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Size {
    S16,
    S32,
    S48,
    S256,
}

impl Size {
    /// The smallest size that is not scaled up much to `px` pixels.
    pub fn for_px(px: f32) -> Size {
        [Size::S16, Size::S32, Size::S48, Size::S256]
            .into_iter()
            .find(|s| s.px() as f32 * 1.25 >= px)
            .unwrap_or(Size::S256)
    }

    pub fn px(self) -> u32 {
        match self {
            Size::S16 => 16,
            Size::S32 => 32,
            Size::S48 => 48,
            Size::S256 => 256,
        }
    }
}

/// What an icon depends on: folder, the lower-case extension ("" for none),
/// or the file itself for the types in [`OWN`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Kind {
    Folder,
    Extension(String),
    Own(PathBuf),
    /// A type that goes by the whole name ("Makefile"): its MIME type.
    #[cfg(not(windows))]
    Named(String),
}

impl Kind {
    /// The type's icon: never depends on the file.
    pub fn of(entry: &Entry) -> Kind {
        if entry.is_dir {
            return Kind::Folder;
        }
        // Display only: the name decides the type, nothing more.
        let leaf = crate::search::shown(entry);
        #[cfg(not(windows))]
        if let Some(mime) = imp::named(leaf) {
            return Kind::Named(mime);
        }
        let ext = Path::new(leaf)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        Kind::Extension(ext)
    }

    /// The file's own icon when its type has one per file and its data is
    /// on this disk; otherwise none.
    fn own(folder: &Path, entry: &Entry) -> Option<Kind> {
        let Kind::Extension(ext) = Kind::of(entry) else {
            return None;
        };
        (!entry.cloud && OWN.contains(&ext.as_str())).then(|| Kind::Own(folder.join(&entry.name)))
    }
}

/// Premultiplied RGBA pixels, rows packed.
struct Pixels {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

enum Slot {
    Asked,
    Ready(TextureHandle),
    /// The shell had none: the drawn outline stands in.
    None,
}

/// An icon to make: what for, how big, and whether for light mode (only
/// where that changes the icon: [`BY_MODE`]).
type Key = (Kind, Size, bool);

type Answer = (Key, Option<Pixels>);

/// The per-file icons still waited for by a row on screen. A list scrolled
/// past thousands of programs leaves the rest unmade: each opens its file.
type Wanted = Arc<Mutex<HashSet<Key>>>;

fn lock(wanted: &Wanted) -> MutexGuard<'_, HashSet<Key>> {
    wanted.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Linux themes' one-colour icons are drawn in the mode's text colour;
/// Windows' icons are the same in both.
const BY_MODE: bool = cfg!(not(windows));

pub struct Icons {
    ctx: egui::Context,
    /// Type icons.
    asks: Option<Sender<Key>>,
    /// Per-file icons: these open the file, so they get a thread of their own.
    own_asks: Option<Sender<Key>>,
    answers: Receiver<Answer>,
    known: HashMap<Key, Slot>,
    wanted: Wanted,
    /// Per-file icons asked for and not there yet, and which of them the
    /// last frame showed a row of.
    pending: HashSet<Key>,
    seen: HashSet<Key>,
    /// Per-file entries in `known`, oldest first.
    own_order: Vec<Key>,
    /// Material icons in front of the shell's, when they are on.
    material: Option<crate::material::Material>,
    /// Light mode: the theme has lighter variants of a few icons.
    light: bool,
}

impl Icons {
    /// Starts the icon threads; `ctx` repaints when icons arrive.
    pub fn new(ctx: &egui::Context) -> Self {
        let (send, answers) = crossbeam_channel::unbounded();
        let wanted = Wanted::default();
        let still = Arc::clone(&wanted);
        Self {
            ctx: ctx.clone(),
            asks: spawn("crowbar-icons", send.clone(), ctx.clone(), |_| true),
            own_asks: spawn("crowbar-file-icons", send, ctx.clone(), move |key| {
                lock(&still).remove(key)
            }),
            wanted,
            pending: HashSet::new(),
            seen: HashSet::new(),
            answers,
            known: HashMap::new(),
            own_order: Vec::new(),
            material: Some(crate::material::Material::new(ctx)),
            light: false,
        }
    }

    /// Material icons on or off (the shell's icons alone).
    pub fn set_material(&mut self, on: bool) {
        if on != self.material.is_some() {
            self.material = on.then(|| crate::material::Material::new(&self.ctx));
        }
    }

    pub fn material_on(&self) -> bool {
        self.material.is_some()
    }

    /// The Material icon for a file or folder called `name`, once drawn.
    fn material(
        &mut self,
        name: &std::ffi::OsStr,
        is_dir: bool,
        badge: Option<crowbar_index::Badge>,
        size: Size,
    ) -> Option<TextureId> {
        let material = self.material.as_mut()?;
        // Display only: the name picks the icon. A name that is not Unicode
        // keeps the shell's icon.
        let look = crate::material::look_of(name.to_str()?, is_dir, badge, self.light)?;
        material.get(look, size.px())
    }

    /// Turns finished icons into textures. Call once per frame.
    pub fn poll(&mut self) {
        self.light = self.ctx.theme() == egui::Theme::Light;
        if let Some(material) = &mut self.material {
            material.poll();
        }
        for (key, pixels) in self.answers.try_iter() {
            let slot = match pixels {
                Some(p) => {
                    let image = ColorImage::from_rgba_premultiplied([p.width, p.height], &p.rgba);
                    let name = format!("icon {:?} {}", key.0, key.1.px());
                    Slot::Ready(self.ctx.load_texture(name, image, TextureOptions::LINEAR))
                }
                None => Slot::None,
            };
            // One that was given up while it was being made comes all the same.
            if matches!(key.0, Kind::Own(_)) && !self.pending.remove(&key) {
                if self.known.contains_key(&key) {
                    continue;
                }
                self.own_order.push(key.clone());
            }
            self.known.insert(key, slot);
        }
        self.give_up_unseen();
    }

    /// Gives up the per-file icons whose rows the last frame did not show
    /// any more; they are asked for again when they come back.
    fn give_up_unseen(&mut self) {
        let seen = std::mem::take(&mut self.seen);
        if self.pending.iter().all(|key| seen.contains(key)) {
            return;
        }
        let mut wanted = lock(&self.wanted);
        self.pending.retain(|key| {
            let keep = seen.contains(key);
            if !keep {
                wanted.remove(key);
                self.known.remove(key);
            }
            keep
        });
        drop(wanted);
        let known = &self.known;
        self.own_order.retain(|key| known.contains_key(key));
    }

    /// The icon for `entry` in `folder`, once it is made (asked for the first
    /// time it is wanted): its own icon for the types in [`OWN`], with the
    /// type's icon until then or when it has none.
    pub fn get(&mut self, folder: &FolderModel, entry: &Entry, size: Size) -> Option<TextureId> {
        let leaf = crate::search::shown(entry);
        let badge = entry.is_dir.then(|| folder.badge(&entry.name)).flatten();
        if let Some(id) = self.material(leaf, entry.is_dir, badge, size) {
            return Some(id);
        }
        if let Some(own) = Kind::own(folder.path(), entry) {
            if let Some(id) = self.lookup(own, size) {
                return Some(id);
            }
        }
        self.lookup(Kind::of(entry), size)
    }

    /// The type icon for a file called `name` (from its extension alone).
    pub fn of_name(&mut self, name: &std::ffi::OsStr, size: Size) -> Option<TextureId> {
        if let Some(id) = self.material(name, false, None, size) {
            return Some(id);
        }
        // Display only: the name decides the type, nothing more.
        let ext = Path::new(name)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        self.lookup(Kind::Extension(ext), size)
    }

    /// The icon for the file or folder at `path`, by its name.
    #[cfg(target_os = "linux")]
    pub fn of_item(&mut self, path: &Path, is_dir: bool, size: Size) -> Option<TextureId> {
        let name = path.file_name().unwrap_or(path.as_os_str());
        if !is_dir {
            return self.of_name(name, size);
        }
        self.material(name, true, None, size)
            .or_else(|| self.lookup(Kind::Folder, size))
    }

    fn lookup(&mut self, kind: Kind, size: Size) -> Option<TextureId> {
        let key = (kind, size, BY_MODE && self.light);
        match self.known.get(&key) {
            Some(Slot::Ready(texture)) => Some(texture.id()),
            Some(Slot::Asked) => {
                if matches!(key.0, Kind::Own(_)) {
                    self.seen.insert(key);
                }
                None
            }
            Some(Slot::None) => None,
            None => {
                let own = matches!(key.0, Kind::Own(_));
                let asks = if own { &self.own_asks } else { &self.asks };
                if own {
                    lock(&self.wanted).insert(key.clone());
                    self.pending.insert(key.clone());
                    self.seen.insert(key.clone());
                }
                if let Some(asks) = asks {
                    let _ = asks.send(key.clone());
                }
                if own {
                    self.forget_old_own();
                    self.own_order.push(key.clone());
                }
                self.known.insert(key, Slot::Asked);
                None
            }
        }
    }

    /// Keeps at most [`OWN_CAP`] per-file icons: drops the oldest finished
    /// ones (pending ones stay, so their answer is not asked for twice).
    fn forget_old_own(&mut self) {
        if self.own_order.len() < OWN_CAP {
            return;
        }
        let known = &mut self.known;
        let mut excess = self.own_order.len() + 1 - OWN_CAP / 2;
        self.own_order.retain(|key| {
            if excess == 0 || matches!(known.get(key), Some(Slot::Asked)) {
                return true;
            }
            known.remove(key);
            excess -= 1;
            false
        });
    }
}

/// Starts one icon thread, answering on `send` for the asks that are still
/// `wanted` when their turn comes; None if it cannot start.
fn spawn(
    name: &str,
    send: Sender<Answer>,
    notify: egui::Context,
    wanted: impl Fn(&Key) -> bool + Send + 'static,
) -> Option<Sender<Key>> {
    let (asks, work) = crossbeam_channel::unbounded::<Key>();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _com = imp::Com::init();
            for key in work.iter().filter(wanted) {
                let pixels = imp::icon(&key.0, key.1, key.2);
                if send.send((key, pixels)).is_err() {
                    return;
                }
                notify.request_repaint_after(TOGETHER);
            }
        })
        .ok()
        .map(|_| asks)
}

#[cfg(windows)]
mod imp {
    use super::{Kind, Pixels, Size};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
    use windows::Win32::UI::Shell::{
        SHGetFileInfoW, SHGetImageList, SHFILEINFOW, SHGFI_ICON, SHGFI_OVERLAYINDEX,
        SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHIL_EXTRALARGE, SHIL_JUMBO, SHIL_LARGE,
        SHIL_SMALL,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

    /// COM (single-threaded, as the shell's image lists want) for the icon
    /// thread; undone on drop.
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
                // SAFETY: balances the successful CoInitializeEx in `init`.
                unsafe { CoUninitialize() };
            }
        }
    }

    pub fn icon(kind: &Kind, size: Size, _light: bool) -> Option<Pixels> {
        // The shell's icon lists are shared by the process. Made from two
        // threads at once, a list can come out without the first icons; a
        // file's icon is also only added to lists that already exist. So all
        // four are made once, before any icon is asked for.
        static LISTS: std::sync::Once = std::sync::Once::new();
        LISTS.call_once(|| {
            let _ = system_index(&Kind::Folder);
            for size in [Size::S16, Size::S32, Size::S48, Size::S256] {
                // SAFETY: a plain COM call.
                let _ = unsafe { SHGetImageList::<IImageList>(list_of(size) as i32) };
            }
        });
        let pixels = draw(kind, size)?;
        // Types without a 256 px icon come as a small one in the corner of
        // the jumbo square: the 48 px one looks better.
        if size == Size::S256 && in_corner(&pixels, 48) {
            return draw(kind, Size::S48);
        }
        Some(pixels)
    }

    fn list_of(size: Size) -> u32 {
        match size {
            Size::S16 => SHIL_SMALL,
            Size::S32 => SHIL_LARGE,
            Size::S48 => SHIL_EXTRALARGE,
            Size::S256 => SHIL_JUMBO,
        }
    }

    fn draw(kind: &Kind, size: Size) -> Option<Pixels> {
        let (index, overlay) = match kind {
            Kind::Own(path) => file_index(path)?,
            _ => (system_index(kind)?, 0),
        };
        // SAFETY: a plain COM call.
        let list: IImageList = unsafe { SHGetImageList(list_of(size) as i32) }.ok()?;
        from_list(&list, index, overlay)
    }

    /// A file's own icon (and overlay, such as a shortcut's arrow) in the
    /// shell's icon lists. This reads the file, so never for files on network
    /// drives, or with paths the shell cannot take (over `MAX_PATH`).
    fn file_index(path: &Path) -> Option<(i32, u32)> {
        if crowbar_thumbs::is_remote_root(&crowbar_thumbs::root_of(path)) {
            return None;
        }
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        // The shell does not take `\\?\` paths; short ones work without it.
        const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        if wide.starts_with(&VERBATIM) {
            wide.drain(..4);
        }
        if wide.len() >= 260
            || wide.contains(&0)
            || wide.starts_with(&[b'U' as u16, b'N' as u16, b'C' as u16])
        {
            return None;
        }
        wide.push(0);
        let mut info = SHFILEINFOW::default();
        // SAFETY: a NUL-terminated path and an info struct of the size given;
        // the icon SHGFI_ICON makes is ours and destroyed below.
        let ok = unsafe {
            SHGetFileInfoW(
                PCWSTR(wide.as_ptr()),
                FILE_ATTRIBUTE_NORMAL,
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_ICON | SHGFI_OVERLAYINDEX,
            )
        };
        if !info.hIcon.is_invalid() {
            // SAFETY: made by SHGetFileInfoW for us, not used after this.
            let _ = unsafe { DestroyIcon(info.hIcon) };
        }
        // The low 24 bits are the icon, the top 8 its overlay.
        (ok != 0).then_some((info.iIcon & 0x00FF_FFFF, (info.iIcon as u32) >> 24))
    }

    /// The type's place in the shell's icon lists, from its name alone.
    fn system_index(kind: &Kind) -> Option<i32> {
        let (name, attrs) = match kind {
            Kind::Folder => ("folder".to_owned(), FILE_ATTRIBUTE_DIRECTORY),
            Kind::Extension(e) if e.is_empty() => ("file".to_owned(), FILE_ATTRIBUTE_NORMAL),
            Kind::Extension(e) => (format!("file.{e}"), FILE_ATTRIBUTE_NORMAL),
            Kind::Own(_) => return None,
        };
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut info = SHFILEINFOW::default();
        // SAFETY: a NUL-terminated name and an info struct of the size given.
        // USEFILEATTRIBUTES: the name is not looked up on any disk.
        let ok = unsafe {
            SHGetFileInfoW(
                PCWSTR(wide.as_ptr()),
                attrs,
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
            )
        };
        (ok != 0).then_some(info.iIcon)
    }

    /// Icon `index` from `list`, with overlay image `overlay` (0 for none)
    /// drawn on it.
    fn from_list(list: &IImageList, index: i32, overlay: u32) -> Option<Pixels> {
        // SAFETY: a plain COM call; the icon is ours and destroyed below.
        // INDEXTOOVERLAYMASK: the overlay goes in bits 8-11.
        let icon = unsafe { list.GetIcon(index, ILD_TRANSPARENT.0 | (overlay & 0xF) << 8) }.ok()?;
        let pixels = pixels(icon);
        // SAFETY: the icon came from GetIcon and is not used after this.
        let _ = unsafe { DestroyIcon(icon) };
        pixels
    }

    /// The icon's pixels, premultiplied, with alpha from its mask for old
    /// icons that have none.
    fn pixels(icon: HICON) -> Option<Pixels> {
        let mut info = ICONINFO::default();
        // SAFETY: fills `info`; its two bitmaps are ours and deleted below.
        unsafe { GetIconInfo(icon, &mut info) }.ok()?;
        let color = bits(info.hbmColor);
        let mask = bits(info.hbmMask);
        // SAFETY: the bitmaps from GetIconInfo, not used after this.
        unsafe {
            let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
            let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        }
        let (width, height, mut bgra) = color?;
        if bgra.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
            // No alpha: the mask says which pixels show (black = shown).
            let (mw, mh, m) = mask?;
            if (mw, mh) != (width, height) {
                return None;
            }
            for (p, q) in bgra
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(m.as_chunks::<4>().0)
            {
                p[3] = if q[0] == 0 { 255 } else { 0 };
            }
        }
        for p in bgra.as_chunks_mut::<4>().0 {
            let a = p[3] as u32;
            // BGRA to premultiplied RGBA.
            *p = [
                (p[2] as u32 * a / 255) as u8,
                (p[1] as u32 * a / 255) as u8,
                (p[0] as u32 * a / 255) as u8,
                p[3],
            ];
        }
        Some(Pixels {
            width,
            height,
            rgba: bgra,
        })
    }

    /// A bitmap as 32-bit BGRA rows, top first.
    fn bits(bitmap: HBITMAP) -> Option<(usize, usize, Vec<u8>)> {
        if bitmap.is_invalid() {
            return None;
        }
        let mut info = BITMAP::default();
        // SAFETY: a BITMAP description into a struct of that size.
        let got = unsafe {
            GetObjectW(
                HGDIOBJ(bitmap.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut info as *mut BITMAP as *mut _),
            )
        };
        let (w, h) = (info.bmWidth, info.bmHeight.abs());
        if got == 0 || !(1..=1024).contains(&w) || !(1..=1024).contains(&h) {
            return None;
        }
        let mut header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut out = vec![0u8; w as usize * h as usize * 4];
        // SAFETY: a memory DC for the call; the buffer holds h rows of w
        // 32-bit pixels, as the header asks for.
        let rows = unsafe {
            let dc = CreateCompatibleDC(None);
            let rows = GetDIBits(
                dc,
                bitmap,
                0,
                h as u32,
                Some(out.as_mut_ptr() as *mut _),
                &mut header,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(dc);
            rows
        };
        (rows == h).then_some((w as usize, h as usize, out))
    }

    /// Whether everything visible is inside the top-left `n` x `n` square.
    fn in_corner(p: &Pixels, n: usize) -> bool {
        p.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .all(|(i, px)| px[3] == 0 || (i % p.width < n && i / p.width < n))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn folders_and_common_types_have_icons() {
            let _com = Com::init();
            for kind in [
                Kind::Folder,
                Kind::Extension("txt".into()),
                Kind::Extension(String::new()),
            ] {
                let p = icon(&kind, Size::S32, false).unwrap_or_else(|| panic!("{kind:?}"));
                assert_eq!((p.width, p.height), (32, 32), "{kind:?}");
                assert!(
                    p.rgba.as_chunks::<4>().0.iter().any(|q| q[3] == 255),
                    "{kind:?}"
                );
                // Premultiplied: no channel above alpha.
                assert!(p
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|q| q[0] <= q[3] && q[1] <= q[3] && q[2] <= q[3]));
            }
            let big = icon(&Kind::Folder, Size::S256, false).unwrap();
            assert!(big.width == 256 || big.width == 48, "{}", big.width);
        }

        #[test]
        fn programs_have_their_own_icons() {
            let _com = Com::init();
            let Some(windows) = std::env::var_os("SystemRoot") else {
                return;
            };
            let program = std::path::Path::new(&windows).join("explorer.exe");
            let own = icon(&Kind::Own(program), Size::S32, false).expect("explorer.exe");
            let generic = icon(&Kind::Extension("exe".into()), Size::S32, false).expect("exe");
            assert_eq!((own.width, own.height), (32, 32));
            assert_ne!(own.rgba, generic.rgba, "explorer.exe drew the generic icon");
            // Missing files and network paths have none (the type icon stays).
            let gone = std::path::Path::new(&windows).join("no-such-program-crowbar.exe");
            assert!(icon(&Kind::Own(gone), Size::S32, false).is_none());
            assert!(file_index(std::path::Path::new(r"\\server\share\a.exe")).is_none());
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{Kind, Pixels, Size};
    use crowbar_fs_engine::icon_theme::{IconTheme, NamedTypes, Picture};
    use resvg::{tiny_skia, usvg};
    use std::sync::OnceLock;

    /// Set by the icon threads with the first icon; until then a file goes
    /// by its extension.
    static NAMED: OnceLock<NamedTypes> = OnceLock::new();

    /// The type of a file whose whole name says it. Memory only.
    pub fn named(leaf: &std::ffi::OsStr) -> Option<String> {
        let name = leaf.to_str()?.to_lowercase();
        NAMED.get()?.of(&name).map(str::to_owned)
    }

    pub struct Com;

    impl Com {
        pub fn init() -> Self {
            Self
        }
    }

    /// The desktop theme's icon. Reads the disk: for the icon threads.
    pub fn icon(kind: &Kind, size: Size, light: bool) -> Option<Pixels> {
        static THEME: OnceLock<IconTheme> = OnceLock::new();
        let theme = || {
            let theme = THEME.get_or_init(IconTheme::load);
            NAMED.get_or_init(|| theme.named_types());
            theme
        };
        // Breeze's 16 px icons are thin one-colour marks, some hard to see on
        // a dark list: the 32 px design, drawn small, keeps its colours.
        let design = size.px().max(32);
        let picture = match kind {
            Kind::Folder => theme().folder(design),
            Kind::Extension(ext) => theme().extension(ext, design),
            Kind::Named(mime) => theme().mime(mime, design),
            // Programs for Windows carry icons only Windows reads.
            Kind::Own(_) => None,
        }?;
        match picture {
            Picture::Svg(data) => svg(&data, size.px(), light),
            Picture::Png(data) => png(&data),
        }
    }

    /// Draws an SVG centred in a square of `px`.
    pub(super) fn svg(data: &[u8], px: u32, light: bool) -> Option<Pixels> {
        // KDE's themes leave their text colour to the program: a dark
        // theme's white outlines would vanish on a light window.
        let text = if light { "#232629" } else { "#fcfcfc" };
        let options = usvg::Options {
            style_sheet: Some(format!(".ColorScheme-Text {{ color: {text} !important; }}")),
            ..Default::default()
        };
        let tree = usvg::Tree::from_data(data, &options, &usvg::Resolvers::default()).ok()?;
        let mut pixmap = tiny_skia::Pixmap::new(px, px)?;
        let (w, h) = (tree.size().width(), tree.size().height());
        let full = px as f32;
        let scale = full / w.max(h);
        let transform = tiny_skia::Transform::from_scale(scale, scale)
            .post_translate((full - w * scale) / 2.0, (full - h * scale) / 2.0);
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        Some(Pixels {
            width: px as usize,
            height: px as usize,
            rgba: pixmap.take(),
        })
    }

    fn png(data: &[u8]) -> Option<Pixels> {
        let image = eframe::icon_data::from_png_bytes(data).ok()?;
        let (width, height) = (image.width as usize, image.height as usize);
        // Icons are small and square; anything else is not one.
        if width != height || !(1..=1024).contains(&width) {
            return None;
        }
        let mut rgba = image.rgba;
        for p in rgba.as_chunks_mut::<4>().0 {
            let a = p[3] as u32;
            for c in &mut p[..3] {
                *c = (*c as u32 * a / 255) as u8;
            }
        }
        Some(Pixels {
            width,
            height,
            rgba,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const FOLDER: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
            <style type="text/css">.ColorScheme-Text { color: #fcfcfc; }</style>
            <path style="fill:currentColor" class="ColorScheme-Text" d="M0 0H16V16H0Z"/></svg>"#;

        #[test]
        fn one_colour_icons_follow_the_mode() {
            let at = |light| svg(FOLDER.as_bytes(), 16, light).unwrap().rgba[..4].to_vec();
            assert_eq!(at(true), [0x23, 0x26, 0x29, 255]);
            assert_eq!(at(false), [0xfc, 0xfc, 0xfc, 255]);
        }

        /// Shows what this desktop's theme gives:
        /// `cargo test --release -p crowbar-app theme_icons -- --ignored --nocapture`
        #[test]
        #[ignore]
        fn theme_icons() {
            let kinds = [
                "", "pdf", "txt", "rs", "png", "mp3", "mp4", "zip", "gz", "json", "exe", "sh",
                "docx", "xlsx", "iso", "desktop", "svg", "html", "py", "toml", "zzqq",
            ]
            .map(|e| Kind::Extension(e.into()));
            for kind in [Kind::Folder].iter().chain(&kinds) {
                for size in [Size::S16, Size::S32, Size::S48, Size::S256] {
                    let start = std::time::Instant::now();
                    let made = icon(kind, size, false);
                    let ms = start.elapsed().as_secs_f64() * 1e3;
                    let p = made.unwrap_or_else(|| panic!("{kind:?} {size:?}: none"));
                    // The part of the square its visible pixels span.
                    let seen: Vec<usize> = (0..p.width * p.height)
                        .filter(|i| p.rgba[i * 4 + 3] > 0)
                        .collect();
                    let rows = seen.last().unwrap() / p.width - seen[0] / p.width + 1;
                    let tall = rows * 100 / p.height;
                    println!(
                        "{kind:?} {size:?}: {} px, {tall}% tall, {ms:.2} ms",
                        p.width
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn entry(name: &str, is_dir: bool) -> Entry {
        Entry {
            name: OsString::from(name),
            is_dir,
            size: 0,
            modified: None,
            hidden: false,
            link: false,
            cloud: false,
            shown: None,
        }
    }

    #[test]
    fn kinds_come_from_the_name_alone() {
        assert_eq!(
            Kind::of(&entry("a.JPG", false)),
            Kind::Extension("jpg".into())
        );
        assert_eq!(
            Kind::of(&entry("README", false)),
            Kind::Extension(String::new())
        );
        assert_eq!(
            Kind::of(&entry("x.tar.gz", false)),
            Kind::Extension("gz".into())
        );
        assert_eq!(Kind::of(&entry("photos.jpg", true)), Kind::Folder);
        // Search results carry full paths: the leaf decides.
        assert_eq!(
            Kind::of(&entry(r"C:\some.dir\notes.txt", false)),
            Kind::Extension("txt".into())
        );
    }

    #[test]
    #[cfg(windows)] // Windows paths.
    fn only_some_local_types_use_the_file() {
        let folder = Path::new(r"C:\Apps");
        assert_eq!(
            Kind::own(folder, &entry("Tool.EXE", false)),
            Some(Kind::Own(PathBuf::from(r"C:\Apps\Tool.EXE")))
        );
        assert!(Kind::own(folder, &entry("a.lnk", false)).is_some());
        assert_eq!(Kind::own(folder, &entry("a.txt", false)), None);
        assert_eq!(Kind::own(folder, &entry("bin.exe", true)), None);
        let mut cloud = entry("setup.exe", false);
        cloud.cloud = true;
        assert_eq!(
            Kind::own(folder, &cloud),
            None,
            "cloud files are never opened"
        );
    }

    #[test]
    fn icons_of_rows_scrolled_past_are_not_made() {
        let ctx = egui::Context::default();
        let mut icons = Icons::new(&ctx);
        // Its thread is played: it is at the first one all the while.
        let (asks, work) = crossbeam_channel::unbounded();
        icons.own_asks = Some(asks);
        let of = |i: usize| Kind::Own(PathBuf::from(format!("{i}.exe")));
        // 100 frames of 20 rows, each showing the next 20.
        for first in (0..2000).step_by(20) {
            icons.poll();
            for i in first..first + 20 {
                assert!(icons.lookup(of(i), Size::S16).is_none());
            }
        }
        // The next frame shows the last rows still.
        icons.poll();
        for i in 1980..2000 {
            icons.lookup(of(i), Size::S16);
        }
        icons.poll();
        let mut made: Vec<Key> = work
            .try_iter()
            .filter(|key| lock(&icons.wanted).remove(key))
            .collect();
        made.sort_by_key(|key| format!("{:?}", key.0));
        assert_eq!(made.len(), 20, "of 2000 scrolled past");
        assert!(made.iter().all(|key| icons.pending.contains(key)));
        assert_eq!((icons.known.len(), icons.own_order.len()), (20, 20));
        // Back at the top: asked for again.
        icons.lookup(of(0), Size::S16);
        assert_eq!(work.try_iter().count(), 1);
        // One given up while it was made is kept, and counts once.
        let (send, answers) = crossbeam_channel::unbounded();
        icons.answers = answers;
        icons.lookup(of(0), Size::S16);
        icons.poll(); // The last rows are given up, not this one.
        icons.poll(); // Now this one is, too.
        assert_eq!(icons.known.len(), 0);
        send.send(((of(0), Size::S16, false), None)).unwrap();
        icons.poll();
        assert_eq!((icons.known.len(), icons.own_order.len()), (1, 1));
        icons.lookup(of(0), Size::S16);
        assert_eq!(work.try_iter().count(), 0, "it is known");
    }

    #[test]
    fn sizes_for_pixels() {
        assert_eq!(Size::for_px(16.0), Size::S16);
        assert_eq!(Size::for_px(20.0), Size::S16);
        assert_eq!(Size::for_px(24.0), Size::S32);
        assert_eq!(Size::for_px(48.0), Size::S48);
        assert_eq!(Size::for_px(96.0), Size::S256);
    }
}
