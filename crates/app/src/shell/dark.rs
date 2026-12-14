//! Windows' own menus and dialogs in the app's light or dark theme.
//!
//! The right-click menu, its submenus and the shell's dialogs shown from
//! this process (progress, confirmations) draw with the system's theme for
//! classic programs, which is light unless the program asks otherwise.
//! Explorer asks through uxtheme's unnamed exports, which have stayed the
//! same since Windows 10 1903:
//!
//! - ordinal 135, `SetPreferredAppMode(mode)`: 2 forces dark, 3 forces
//!   light, for the whole process;
//! - ordinal 136, `FlushMenuThemes()`: menus pick the change up.
//!
//! On 1809, ordinal 135 is `AllowDarkModeForApp(BOOL)` instead: any mode
//! passed means "allowed", so menus follow Windows' dark setting there.
//! Nothing happens if the exports are missing.

/// Makes this process's menus and shell dialogs dark (or light).
pub fn set(dark: bool) {
    imp::set(dark);
}

#[cfg(windows)]
mod imp {
    use std::sync::OnceLock;
    use windows::core::{w, PCSTR};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    type SetPreferredAppMode = unsafe extern "system" fn(mode: i32) -> i32;
    type FlushMenuThemes = unsafe extern "system" fn();

    const FORCE_DARK: i32 = 2;
    const FORCE_LIGHT: i32 = 3;

    struct Exports {
        set_mode: SetPreferredAppMode,
        flush: FlushMenuThemes,
    }

    fn exports() -> Option<&'static Exports> {
        static EXPORTS: OnceLock<Option<Exports>> = OnceLock::new();
        EXPORTS
            .get_or_init(|| {
                // SAFETY: loads a system DLL from System32 only; the handle is
                // kept for the life of the process (never freed).
                let module = unsafe {
                    LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
                }
                .ok()?;
                // SAFETY: looks up exports by ordinal (a pointer value below
                // 0x10000 is read as an ordinal, not a name).
                let set_mode = unsafe { GetProcAddress(module, PCSTR(135 as *const u8)) }?;
                // SAFETY: as above.
                let flush = unsafe { GetProcAddress(module, PCSTR(136 as *const u8)) }?;
                // SAFETY: these ordinals have had these signatures since 1903
                // (1809's ordinal 135 takes a BOOL, which an i32 matches).
                Some(unsafe {
                    Exports {
                        set_mode: std::mem::transmute::<
                            unsafe extern "system" fn() -> isize,
                            SetPreferredAppMode,
                        >(set_mode),
                        flush: std::mem::transmute::<
                            unsafe extern "system" fn() -> isize,
                            FlushMenuThemes,
                        >(flush),
                    }
                })
            })
            .as_ref()
    }

    pub fn set(dark: bool) {
        if let Some(e) = exports() {
            // SAFETY: plain calls with an integer; no memory is passed.
            unsafe {
                (e.set_mode)(if dark { FORCE_DARK } else { FORCE_LIGHT });
                (e.flush)();
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn set(_dark: bool) {}
}
