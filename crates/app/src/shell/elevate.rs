//! Running a program as administrator (the UAC prompt): installing the index
//! helper, and restarting Crowbar elevated.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

/// The helper program, next to ours.
pub fn helper_exe() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let name = if cfg!(windows) {
        "crowbar-helper.exe"
    } else {
        "crowbar-helper"
    };
    Ok(exe.with_file_name(name))
}

/// One command-line argument, quoted the way `CommandLineToArgvW` reads it
/// back: backslashes before a quote (or the closing quote) are doubled.
pub fn quote(arg: &OsStr) -> OsString {
    let wide: Vec<u16> = arg.encode_wide_portable();
    let needs = wide.is_empty()
        || wide
            .iter()
            .any(|&c| c == u16::from(b' ') || c == u16::from(b'\t') || c == u16::from(b'"'));
    if !needs {
        return arg.to_owned();
    }
    let mut out: Vec<u16> = vec![u16::from(b'"')];
    let mut slashes = 0usize;
    for &c in &wide {
        if c == u16::from(b'\\') {
            slashes += 1;
            continue;
        }
        let double = c == u16::from(b'"');
        let n = if double { slashes * 2 + 1 } else { slashes };
        out.extend(std::iter::repeat_n(u16::from(b'\\'), n));
        slashes = 0;
        out.push(c);
    }
    out.extend(std::iter::repeat_n(u16::from(b'\\'), slashes * 2));
    out.push(u16::from(b'"'));
    from_wide_portable(&out)
}

/// Starts `exe` with `args` as administrator; Windows shows the UAC prompt.
/// With `wait`, blocks until the program ends and returns its exit code, so
/// call it off the UI thread then. Declining the prompt is
/// `ErrorKind::Interrupted`.
pub fn run_as_admin(exe: &Path, args: &[&OsStr], wait: bool) -> io::Result<Option<u32>> {
    let mut line = OsString::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            line.push(" ");
        }
        line.push(quote(arg));
    }
    imp::run(exe, &line, wait)
}

trait EncodeWide {
    fn encode_wide_portable(&self) -> Vec<u16>;
}

impl EncodeWide for OsStr {
    #[cfg(windows)]
    fn encode_wide_portable(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().collect()
    }
    #[cfg(not(windows))]
    fn encode_wide_portable(&self) -> Vec<u16> {
        self.to_string_lossy().encode_utf16().collect()
    }
}

#[cfg(windows)]
fn from_wide_portable(wide: &[u16]) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    OsString::from_wide(wide)
}

#[cfg(not(windows))]
fn from_wide_portable(wide: &[u16]) -> OsString {
    String::from_utf16_lossy(wide).into()
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    pub fn run(exe: &Path, line: &OsStr, wait: bool) -> io::Result<Option<u32>> {
        let (file, params) = (wide(exe.as_os_str()), wide(line));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC
                | if wait {
                    SEE_MASK_NOCLOSEPROCESS
                } else {
                    Default::default()
                },
            lpVerb: w!("runas"),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        // SAFETY: the struct and the strings it points to live across the call.
        if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "the admin prompt was declined",
                ));
            }
            return Err(e.into());
        }
        if !wait || info.hProcess.is_invalid() {
            return Ok(None);
        }
        // SAFETY: a process handle ShellExecuteExW opened for us; closed below.
        let code = unsafe {
            WaitForSingleObject(info.hProcess, INFINITE);
            let mut code = 0u32;
            let got = GetExitCodeProcess(info.hProcess, &mut code);
            let _ = CloseHandle(info.hProcess);
            got.map(|()| code)
        }?;
        Ok(Some(code))
    }
}

#[cfg(not(windows))]
mod imp {
    use std::ffi::OsStr;
    use std::io;
    use std::path::Path;

    pub fn run(_exe: &Path, _line: &OsStr, _wait: bool) -> io::Result<Option<u32>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "needs Windows"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_for_the_command_line() {
        let q = |s: &str| quote(OsStr::new(s)).into_string().unwrap();
        assert_eq!(q("install"), "install");
        assert_eq!(q(r"C:\Program Files\x"), r#""C:\Program Files\x""#);
        // A trailing backslash would escape the closing quote.
        assert_eq!(q(r"C:\My Files\"), r#""C:\My Files\\""#);
        assert_eq!(q(r#"a "b""#), r#""a \"b\"""#);
        assert_eq!(q(""), r#""""#);
        assert_eq!(q(r"C:\"), r"C:\");
    }
}
