//! The app icon on the window: a crowbar in front of a folder.
//!
//! eframe gets the 256 px PNG on every platform. On Windows the window then
//! switches to the icon built into `crowbar.exe` (build.rs), which holds a
//! drawing per size, so the 16-24 px title bar and taskbar sizes use the
//! simplified version made for them instead of a shrunk 256 px picture.
//! Sources and how the files were made: `assets/README.md`.

use std::sync::Arc;

/// The 256 px icon for `ViewportBuilder::with_icon`, if it decodes.
pub fn icon_data() -> Option<Arc<egui::IconData>> {
    eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon-256.png"))
        .ok()
        .map(Arc::new)
}

#[cfg(windows)]
pub use imp::use_exe_icon;

/// The portable build has no exe icon; the PNG from `icon_data` stays.
#[cfg(not(windows))]
pub fn use_exe_icon(_hwnd: isize) {}

#[cfg(windows)]
mod imp {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows::Win32::UI::WindowsAndMessaging::{
        LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, SM_CXICON,
        SM_CXSMICON, WM_SETICON,
    };

    /// Must match `ICON_ID` in `build.rs`.
    const ICON_ID: u16 = 1;

    /// Gives the window the exe's icon at the small (title bar) and big
    /// (Alt+Tab, taskbar) sizes for its DPI. Does nothing if the exe has none.
    /// The icons live as long as the window, so they are never destroyed.
    pub fn use_exe_icon(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        let hwnd = HWND(hwnd as *mut _);
        // SAFETY: plain queries about our own window and module.
        let (dpi, module) = unsafe { (GetDpiForWindow(hwnd), GetModuleHandleW(PCWSTR::null())) };
        let Ok(module) = module else {
            return;
        };
        for (which, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
            // SAFETY: a metric query, then loading an icon resource of our own
            // exe by id (MAKEINTRESOURCE); a missing resource fails.
            let icon = unsafe {
                let size = GetSystemMetricsForDpi(metric, dpi);
                LoadImageW(
                    Some(module.into()),
                    PCWSTR(ICON_ID as usize as *const u16),
                    IMAGE_ICON,
                    size,
                    size,
                    LR_DEFAULTCOLOR,
                )
            };
            if let Ok(icon) = icon {
                // SAFETY: hands our window an icon handle we keep alive.
                unsafe {
                    SendMessageW(
                        hwnd,
                        WM_SETICON,
                        Some(WPARAM(which as usize)),
                        Some(LPARAM(icon.0 as isize)),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_icon_png_decodes_at_256_px() {
        let icon = super::icon_data().expect("icon decodes");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }
}
