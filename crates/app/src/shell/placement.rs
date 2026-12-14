//! Where the window is, kept between runs: Windows' own placement (the
//! restored size and place, and whether it was maximized), read and set with
//! `GetWindowPlacement` / `SetWindowPlacement`. Windows moves a window put
//! on a monitor that is no longer there back onto the screen.
//!
//! Elsewhere nothing is kept: the window opens at its default size.

/// The window's restored rectangle, in physical pixels of the work area,
/// and whether it was maximized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub maximized: bool,
}

impl Placement {
    /// Too small or inside out: not used.
    pub fn is_sane(&self) -> bool {
        self.right - self.left >= 200 && self.bottom - self.top >= 150
    }
}

/// Where the window `hwnd` is now; none if it cannot be had.
pub fn get(hwnd: isize) -> Option<Placement> {
    imp::get(hwnd)
}

/// Puts the hidden window `hwnd` where `placement` says, leaving it hidden
/// (eframe shows it after its first frame). Maximizing is left to the
/// caller, through egui, which does it without a flash.
pub fn set(hwnd: isize, placement: &Placement) {
    if placement.is_sane() {
        imp::set(hwnd, placement);
    }
}

#[cfg(windows)]
mod imp {
    use super::Placement;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowPlacement, SetWindowPlacement, SW_HIDE, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED,
        WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
    };

    pub fn get(hwnd: isize) -> Option<Placement> {
        if hwnd == 0 {
            return None;
        }
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: `hwnd` is our own window, alive while the app runs; `wp`
        // is a valid, initialized struct with its length set.
        unsafe { GetWindowPlacement(HWND(hwnd as *mut _), &mut wp) }.ok()?;
        let show = wp.showCmd as i32;
        let maximized = show == SW_SHOWMAXIMIZED.0
            || (show == SW_SHOWMINIMIZED.0 && wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0);
        let r = wp.rcNormalPosition;
        Some(Placement {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
            maximized,
        })
    }

    pub fn set(hwnd: isize, p: &Placement) {
        if hwnd == 0 {
            return;
        }
        let wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            showCmd: SW_HIDE.0 as u32,
            rcNormalPosition: RECT {
                left: p.left,
                top: p.top,
                right: p.right,
                bottom: p.bottom,
            },
            ..Default::default()
        };
        // SAFETY: as in `get`; `wp` is read only for the call.
        let _ = unsafe { SetWindowPlacement(HWND(hwnd as *mut _), &wp) };
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Placement;

    pub fn get(_hwnd: isize) -> Option<Placement> {
        None
    }

    pub fn set(_hwnd: isize, _p: &Placement) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_or_inside_out_places_are_not_used() {
        let p = |right, bottom| Placement {
            left: 100,
            top: 100,
            right,
            bottom,
            maximized: false,
        };
        assert!(p(1200, 820).is_sane());
        assert!(!p(150, 820).is_sane());
        assert!(!p(1200, 120).is_sane());
        assert!(!p(50, 50).is_sane());
    }
}
