//! File type icons from the shell (the ones Explorer shows), one per type
//! and size, made on a thread of their own and kept for the session.
//!
//! Icons come from the type alone (`SHGFI_USEFILEATTRIBUTES`): the file is
//! never opened, so this is safe for cloud files and network drives. Files
//! with their own icon (programs, shortcuts) get their type's icon.

use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::Entry;
use egui::{ColorImage, TextureHandle, TextureId, TextureOptions};
use std::collections::HashMap;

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

/// What an icon depends on: folder, or the lower-case extension ("" for none).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Kind {
    Folder,
    Extension(String),
}

impl Kind {
    pub fn of(entry: &Entry) -> Kind {
        if entry.is_dir {
            return Kind::Folder;
        }
        // Display only: the name decides the type, nothing more.
        let leaf = crate::search::leaf(&entry.name);
        let ext = std::path::Path::new(leaf)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        Kind::Extension(ext)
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

pub struct Icons {
    ctx: egui::Context,
    asks: Option<Sender<(Kind, Size)>>,
    answers: Receiver<(Kind, Size, Option<Pixels>)>,
    known: HashMap<(Kind, Size), Slot>,
}

impl Icons {
    /// Starts the icon thread; `ctx` repaints when icons arrive.
    pub fn new(ctx: &egui::Context) -> Self {
        let (asks, work) = crossbeam_channel::unbounded::<(Kind, Size)>();
        let (send, answers) = crossbeam_channel::unbounded();
        let notify = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("crowbar-icons".into())
            .spawn(move || {
                let _com = imp::Com::init();
                for (kind, size) in work {
                    let pixels = imp::icon(&kind, size);
                    if send.send((kind, size, pixels)).is_err() {
                        return;
                    }
                    notify.request_repaint();
                }
            });
        Self {
            ctx: ctx.clone(),
            asks: spawned.ok().map(|_| asks),
            answers,
            known: HashMap::new(),
        }
    }

    /// Turns finished icons into textures. Call once per frame.
    pub fn poll(&mut self) {
        for (kind, size, pixels) in self.answers.try_iter() {
            let slot = match pixels {
                Some(p) => {
                    let image = ColorImage::from_rgba_premultiplied([p.width, p.height], &p.rgba);
                    let name = format!("icon {kind:?} {}", size.px());
                    Slot::Ready(self.ctx.load_texture(name, image, TextureOptions::LINEAR))
                }
                None => Slot::None,
            };
            self.known.insert((kind, size), slot);
        }
    }

    /// The icon for `entry`'s type, once it is made (asked for the first time
    /// it is wanted).
    pub fn get(&mut self, entry: &Entry, size: Size) -> Option<TextureId> {
        let key = (Kind::of(entry), size);
        match self.known.get(&key) {
            Some(Slot::Ready(texture)) => Some(texture.id()),
            Some(Slot::Asked | Slot::None) => None,
            None => {
                if let Some(asks) = &self.asks {
                    let _ = asks.send(key.clone());
                }
                self.known.insert(key, Slot::Asked);
                None
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::{Kind, Pixels, Size};
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
    use windows::Win32::UI::Shell::{
        SHGetFileInfoW, SHGetImageList, SHFILEINFOW, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES,
        SHIL_EXTRALARGE, SHIL_JUMBO, SHIL_LARGE, SHIL_SMALL,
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

    pub fn icon(kind: &Kind, size: Size) -> Option<Pixels> {
        let index = system_index(kind)?;
        let pixels = from_list(index, size)?;
        // Types without a 256 px icon come as a small one in the corner of
        // the jumbo square: the 48 px one looks better.
        if size == Size::S256 && in_corner(&pixels, 48) {
            return from_list(index, Size::S48);
        }
        Some(pixels)
    }

    /// The type's place in the shell's icon lists, from its name alone.
    fn system_index(kind: &Kind) -> Option<i32> {
        let (name, attrs) = match kind {
            Kind::Folder => ("folder".to_owned(), FILE_ATTRIBUTE_DIRECTORY),
            Kind::Extension(e) if e.is_empty() => ("file".to_owned(), FILE_ATTRIBUTE_NORMAL),
            Kind::Extension(e) => (format!("file.{e}"), FILE_ATTRIBUTE_NORMAL),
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

    fn from_list(index: i32, size: Size) -> Option<Pixels> {
        let list = match size {
            Size::S16 => SHIL_SMALL,
            Size::S32 => SHIL_LARGE,
            Size::S48 => SHIL_EXTRALARGE,
            Size::S256 => SHIL_JUMBO,
        };
        // SAFETY: plain COM calls; the icon is ours and destroyed below.
        let icon = unsafe {
            let list: IImageList = SHGetImageList(list as i32).ok()?;
            list.GetIcon(index, ILD_TRANSPARENT.0).ok()?
        };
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
                let p = icon(&kind, Size::S32).unwrap_or_else(|| panic!("{kind:?}"));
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
            let big = icon(&Kind::Folder, Size::S256).unwrap();
            assert!(big.width == 256 || big.width == 48, "{}", big.width);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{Kind, Pixels, Size};

    pub struct Com;

    impl Com {
        pub fn init() -> Self {
            Self
        }
    }

    pub fn icon(_kind: &Kind, _size: Size) -> Option<Pixels> {
        None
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
    fn sizes_for_pixels() {
        assert_eq!(Size::for_px(16.0), Size::S16);
        assert_eq!(Size::for_px(20.0), Size::S16);
        assert_eq!(Size::for_px(24.0), Size::S32);
        assert_eq!(Size::for_px(48.0), Size::S48);
        assert_eq!(Size::for_px(96.0), Size::S256);
    }
}
