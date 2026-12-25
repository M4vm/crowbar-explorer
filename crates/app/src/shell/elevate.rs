//! Running a program as administrator (the UAC prompt): installing the index
//! helper, and restarting Crowbar elevated. On Linux, a window of its own
//! as root ([`root`]).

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

/// A second Crowbar as root, for folders the user may not read.
///
/// `pkexec` asks for the password (we never see it) and starts the program
/// with a clean environment, root's home folder among it. What the new
/// window needs to reach the user's screen is handed over as arguments
/// ([`FLAG`](root::FLAG)), and only the names in `HANDED` are taken.
#[cfg(target_os = "linux")]
pub mod root {
    use crossbeam_channel::Receiver;
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    /// `--root-env NAME=VALUE`: one variable for the root window.
    pub const FLAG: &str = "--root-env";

    /// The variables handed over: the display, and the desktop's name (for
    /// its icon theme).
    const HANDED: [&str; 5] = [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XAUTHORITY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
    ];

    /// The variables to hand over, from ours (`var`).
    fn handed(var: impl Fn(&str) -> Option<OsString>) -> Vec<(&'static str, OsString)> {
        let var = |name: &str| var(name).filter(|v| !v.is_empty());
        HANDED
            .into_iter()
            .filter_map(|name| {
                let value = match name {
                    // Usually a name in the user's runtime folder, which
                    // root does not look in: the whole path instead.
                    "WAYLAND_DISPLAY" => {
                        let path = PathBuf::from(var(name)?);
                        if path.is_absolute() {
                            path.into()
                        } else {
                            PathBuf::from(var("XDG_RUNTIME_DIR")?).join(path).into()
                        }
                    }
                    // Without it, X programs look in their own home folder.
                    "XAUTHORITY" => var(name).or_else(|| {
                        var("DISPLAY")?;
                        Some(PathBuf::from(var("HOME")?).join(".Xauthority").into())
                    })?,
                    _ => var(name)?,
                };
                Some((name, value))
            })
            .collect()
    }

    /// A `NAME=VALUE` argument, if the name is one we hand over.
    pub fn parse(arg: &OsStr) -> Option<(&'static str, OsString)> {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = arg.as_bytes();
        let at = bytes.iter().position(|&b| b == b'=')?;
        let name = HANDED.into_iter().find(|n| n.as_bytes() == &bytes[..at])?;
        Some((name, OsString::from_vec(bytes[at + 1..].to_vec())))
    }

    fn command(exe: &Path, folder: &Path) -> Command {
        let mut command = Command::new("pkexec");
        command.arg(exe);
        for (name, value) in handed(|name| std::env::var_os(name)) {
            let mut pair = OsString::from(name);
            pair.push("=");
            pair.push(value);
            command.arg(FLAG).arg(pair);
        }
        command.arg(folder);
        command
    }

    /// A root window that is open, or waiting for the password.
    pub struct Window {
        pub folder: PathBuf,
        ended: Receiver<Option<String>>,
    }

    impl Window {
        /// Asks for the password and opens `folder` as root. `notify` wakes
        /// the UI when the window has closed or could not open.
        pub fn open(
            folder: PathBuf,
            notify: impl Fn() + Send + 'static,
        ) -> std::io::Result<Window> {
            let (send, ended) = crossbeam_channel::bounded(1);
            let path = folder.clone();
            std::thread::Builder::new()
                .name("crowbar-root".into())
                .spawn(move || {
                    // No pipes: the root window may outlive this one.
                    let status = crate::shell::program::path_for_root().and_then(|exe| {
                        command(&exe, &path)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .map_err(no_pkexec)
                    });
                    let _ = send.send(match status {
                        Ok(status) => problem(status.code()),
                        Err(e) => Some(format!("Cannot open as root: {e}")),
                    });
                    notify();
                })?;
            Ok(Window { folder, ended })
        }

        /// Once it has ended: what went wrong, if anything did.
        pub fn poll(&self) -> Option<Option<String>> {
            match self.ended.try_recv() {
                Ok(end) => Some(end),
                Err(crossbeam_channel::TryRecvError::Empty) => None,
                Err(crossbeam_channel::TryRecvError::Disconnected) => Some(None),
            }
        }
    }

    /// pkexec could not be started.
    fn no_pkexec(e: std::io::Error) -> std::io::Error {
        match e.kind() {
            std::io::ErrorKind::NotFound => {
                std::io::Error::new(e.kind(), "pkexec (polkit) is not installed")
            }
            _ => e,
        }
    }

    /// What to say for pkexec's exit code (Crowbar's own, once it ran).
    fn problem(code: Option<i32>) -> Option<String> {
        match code {
            // 126: the password prompt was closed.
            Some(0 | 126) => None,
            Some(127) => Some(
                "Cannot open as root: not authorized, or this desktop has no password prompt"
                    .into(),
            ),
            _ => Some("The root window ended with an error: this desktop may not allow one".into()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn from(vars: &'static [(&str, &str)]) -> Vec<(&'static str, OsString)> {
            handed(|name| {
                let found = vars.iter().find(|(n, _)| *n == name);
                found.map(|(_, v)| OsString::from(v))
            })
        }

        #[test]
        fn the_display_is_handed_over_and_nothing_else() {
            let got = from(&[
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("DISPLAY", ":0"),
                ("HOME", "/home/me"),
                ("LD_PRELOAD", "x.so"),
            ]);
            let want = [
                ("WAYLAND_DISPLAY", "/run/user/1000/wayland-1"),
                ("DISPLAY", ":0"),
                ("XAUTHORITY", "/home/me/.Xauthority"),
            ]
            .map(|(n, v)| (n, OsString::from(v)));
            assert_eq!(got, want);
            assert!(from(&[("HOME", "/home/me")]).is_empty());
        }

        #[test]
        fn only_known_names_are_taken() {
            assert_eq!(
                parse(OsStr::new("DISPLAY=:0=x")),
                Some(("DISPLAY", OsString::from(":0=x")))
            );
            assert_eq!(parse(OsStr::new("LD_PRELOAD=x.so")), None);
            assert_eq!(parse(OsStr::new("DISPLAY")), None);
        }

        #[test]
        fn a_closed_prompt_is_not_an_error() {
            assert_eq!(problem(Some(0)), None);
            assert_eq!(problem(Some(126)), None);
            assert!(problem(Some(127)).is_some());
            assert!(problem(None).is_some());
        }
    }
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
