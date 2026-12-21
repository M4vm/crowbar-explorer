//! Where the window is, kept between runs: Windows' own placement (the
//! restored size and place, and whether it was maximized), read and set with
//! `GetWindowPlacement` / `SetWindowPlacement`. Windows moves a window put
//! on a monitor that is no longer there back onto the screen.
//!
//! Elsewhere the size (in points) and whether it was maximized are kept, and
//! the desktop places the window: Wayland tells programs nothing about where
//! their windows are.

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

/// Where the window is now; none if it cannot be had. `previous` is what was
/// kept last: a maximized window says nothing about its restored size.
pub fn now(hwnd: isize, ctx: &egui::Context, previous: Option<Placement>) -> Option<Placement> {
    #[cfg(windows)]
    {
        let _ = (ctx, previous);
        imp::get(hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        ctx.input(|i| {
            let v = i.viewport();
            let full = v.maximized == Some(true) || v.fullscreen == Some(true);
            let size = v.inner_rect.map(|r| r.size());
            after(previous, size, full, v.minimized == Some(true))
        })
    }
}

/// Puts the hidden window where `placement` says, leaving it hidden (eframe
/// shows it after its first frame). Maximizing is left to the caller,
/// through egui, which does it without a flash.
pub fn set(hwnd: isize, ctx: &egui::Context, placement: &Placement) {
    if !placement.is_sane() {
        return;
    }
    #[cfg(windows)]
    {
        let _ = ctx;
        imp::set(hwnd, placement);
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        let size = egui::vec2(
            (placement.right - placement.left) as f32,
            (placement.bottom - placement.top) as f32,
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
    }
}

/// What to keep for a window of `size` points: its size while it is neither
/// maximized nor minimized, else the size it had before.
#[cfg_attr(windows, allow(dead_code))]
fn after(
    previous: Option<Placement>,
    size: Option<egui::Vec2>,
    maximized: bool,
    minimized: bool,
) -> Option<Placement> {
    if minimized {
        return previous;
    }
    let of = |size: egui::Vec2| Placement {
        left: 0,
        top: 0,
        right: size.x.round() as i32,
        bottom: size.y.round() as i32,
        maximized: false,
    };
    if maximized {
        let restored = previous.unwrap_or_else(|| of(egui::vec2(1100.0, 720.0)));
        return Some(Placement {
            maximized: true,
            ..restored
        });
    }
    size.map(of).filter(Placement::is_sane).or(previous)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_maximized_window_keeps_the_size_it_goes_back_to() {
        let small = after(None, Some(egui::vec2(900.0, 600.0)), false, false).unwrap();
        assert_eq!((small.right, small.bottom), (900, 600));
        let big = after(Some(small), Some(egui::vec2(1920.0, 1080.0)), true, false).unwrap();
        assert_eq!((big.right, big.bottom, big.maximized), (900, 600, true));
        // Back to normal, or minimized, or not known yet.
        let back = after(Some(big), Some(egui::vec2(900.0, 600.0)), false, false);
        assert_eq!(back, Some(small));
        assert_eq!(after(Some(small), None, false, true), Some(small));
        assert_eq!(after(Some(small), None, false, false), Some(small));
        assert_eq!(after(None, None, false, false), None);
    }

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
