//! Windows' own thumbnail providers (`IShellItemImageFactory`), the ones
//! Explorer uses: PDFs, Office documents, fonts, and whatever apps install.
//!
//! Providers are third-party code that can be slow or hang, and many need a
//! single-threaded apartment. So they run on a few STA threads of their own,
//! and the caller waits [`TIMEOUT`] at most once the job has started. A
//! provider that times out has its file type skipped for a while
//! ([`crate::timed`]), and the thread stuck in it is replaced. With
//! [`crate::timed::MAX_STUCK`] stuck threads the shell is not asked.
//!
//! Cloud-only files are asked with `SIIGBF_INCACHEONLY`: only what Windows'
//! own thumbnail cache already has, never a download.

use crate::timed::{Apartment, Timed};
use crate::{Error, Image};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// How long a provider may take once it has started.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// STA threads serving providers.
pub const THREADS: usize = 4;

/// The shell as a thumbnail source.
pub struct Shell {
    sta: Arc<Timed>,
}

impl Default for Shell {
    fn default() -> Self {
        Self {
            sta: Timed::new("thumbs-shell", THREADS, TIMEOUT, Apartment::Single),
        }
    }
}

impl Shell {
    /// The provider's thumbnail for `path`, fitting `edge` x `edge`. With
    /// `cached_only`, only what Windows' thumbnail cache already holds.
    pub fn thumbnail(&self, path: &Path, edge: u32, cached_only: bool) -> Result<Image, Error> {
        let kind = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let path = path.to_path_buf();
        self.sta
            .run(&kind, move || imp::image(&path, edge, cached_only))?
    }
}

mod imp {
    use crate::{Error, Image};
    use std::path::Path;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_INCACHEONLY,
        SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
    };

    pub fn image(path: &Path, edge: u32, cached_only: bool) -> Result<Image, Error> {
        use std::os::windows::ffi::OsStrExt;
        // The shell parses ordinary paths; it does not take the \\?\ form.
        let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: a NUL-terminated path alive across the call.
        let item: IShellItemImageFactory =
            unsafe { SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None) }
                .map_err(|e| crate::wic::fail("shell item", e))?;
        let mut flags = SIIGBF_RESIZETOFIT | SIIGBF_THUMBNAILONLY;
        if cached_only {
            flags |= SIIGBF_INCACHEONLY;
        }
        let side = edge.min(i32::MAX as u32) as i32;
        // SAFETY: plain COM call; the bitmap it returns is ours to delete.
        // A failure is "no thumbnail for this file" (no provider, or not
        // in the cache): the app shows the type's icon instead.
        let bitmap = unsafe { item.GetImage(SIZE { cx: side, cy: side }, flags) }.map_err(|e| {
            if cached_only {
                Error::Cloud
            } else if crate::is_unreadable(e.code().0) {
                Error::Unreadable(e.message())
            } else {
                Error::Unsupported
            }
        })?;
        let image = pixels(bitmap);
        // SAFETY: the bitmap came from GetImage and is not used after this.
        let _ = unsafe { DeleteObject(HGDIOBJ(bitmap.0)) };
        image
    }

    /// The bitmap's pixels as premultiplied RGBA, top row first.
    fn pixels(bitmap: HBITMAP) -> Result<Image, Error> {
        let mut info = BITMAP::default();
        // SAFETY: asks for a BITMAP description into a struct of that size.
        let got = unsafe {
            GetObjectW(
                HGDIOBJ(bitmap.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut info as *mut BITMAP as *mut _),
            )
        };
        let (w, h) = (info.bmWidth, info.bmHeight.abs());
        if got == 0 || w <= 0 || h <= 0 || w > 4096 || h > 4096 {
            return Err(Error::Decode("the shell returned no usable bitmap".into()));
        }
        let mut header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top row first
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        // SAFETY: a memory DC for the call; the buffer holds h rows of
        // w 32-bit pixels, as the header asks for.
        let rows = unsafe {
            let dc = CreateCompatibleDC(None);
            let rows = GetDIBits(
                dc,
                bitmap,
                0,
                h as u32,
                Some(bgra.as_mut_ptr() as *mut _),
                &mut header,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(dc);
            rows
        };
        if rows != h {
            return Err(Error::Decode("could not read the shell's bitmap".into()));
        }
        // Old providers leave alpha at zero for opaque pictures.
        let px = bgra.as_chunks_mut::<4>().0;
        if px.iter().all(|p| p[3] == 0) {
            px.iter_mut().for_each(|p| p[3] = 255);
        }
        // Shell bitmaps are premultiplied (made for AlphaBlend); BGRA to RGBA.
        px.iter_mut().for_each(|p| p.swap(0, 2));
        Ok(Image {
            width: w as u32,
            height: h as u32,
            rgba: bgra,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-shell-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn pictures_through_the_shell() {
        let dir = scratch("png");
        let path = dir.join("p.png");
        // A 300 x 150 opaque PNG, written through WIC.
        let px: Vec<u8> = (0..150 * 300).flat_map(|_| [0u8, 0, 255, 255]).collect();
        crate::wic::tests::write_png(&path, 300, 150, &px);
        let img = Shell::default().thumbnail(&path, 96, false).unwrap();
        assert!(img.width <= 96 && img.height <= 96, "{img:?}");
        assert_eq!(img.width, 96, "{img:?}");
        let mid = ((img.height / 2 * img.width + img.width / 2) * 4) as usize;
        let p = &img.rgba[mid..mid + 4];
        assert!(p[0] > 200 && p[2] < 60 && p[3] == 255, "{p:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn types_without_a_provider_have_no_thumbnail() {
        let dir = scratch("txt");
        let path = dir.join("notes.txt");
        std::fs::write(&path, b"hello").unwrap();
        let shell = Shell::default();
        assert_eq!(shell.thumbnail(&path, 96, false), Err(Error::Unsupported));
        // Cache-only never reads it: at most an answer from Windows' cache.
        assert!(shell.thumbnail(&path, 96, true).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
