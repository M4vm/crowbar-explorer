//! New versions: once a day, GitHub is asked for the newest release.
//!
//! One HTTPS request to `api.github.com`, on its own thread, saying only
//! which version asks (the User-Agent GitHub requires). Windows sends it
//! with WinHTTP (its proxy settings included); elsewhere `curl`, or `wget`,
//! runs it. No answer, no network, no program: nothing shows, nothing
//! waits. When a newer version is out, the status bar says so until the
//! user opens it or waves it away (that version is then not mentioned
//! again). The command palette turns the check off ("Updates: ...").

use crossbeam_channel::Receiver;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The repository the releases are published in.
pub const REPOSITORY: &str = "M4vm/crowbar-explorer";
/// How often GitHub is asked, at most.
pub const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// A request may take this long.
const TIMEOUT: Duration = Duration::from_secs(15);
/// Answers longer than this are not read (a release is a few KB).
const MAX_ANSWER: usize = 1 << 20;

/// A version, major.minor.patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    /// This build's version.
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version(0, 0, 0))
    }

    /// `1.7.0` or `v1.7.0`; a missing patch is 0. Pre-releases
    /// (`1.7.0-beta`) are not taken.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
        let mut parts = text.split('.');
        let mut number = |required: bool| match parts.next() {
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => p.parse().ok(),
            None if !required => Some(0),
            _ => None,
        };
        let v = Version(number(true)?, number(true)?, number(false)?);
        parts.next().is_none().then_some(v)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The release page of `version`.
pub fn page(version: Version) -> String {
    format!("https://github.com/{REPOSITORY}/releases/tag/v{version}")
}

/// Seconds since 1970, now.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether a check last made at `last` (seconds since 1970, 0: never) is
/// due again at `now`. A clock that went back counts as due.
pub fn due(last: u64, now: u64) -> bool {
    last == 0 || now < last || now - last >= EVERY.as_secs()
}

/// What the status bar offers: `latest`, if it is newer than this build
/// and not waved away.
pub fn offer(latest: Option<Version>, dismissed: Option<Version>) -> Option<Version> {
    latest.filter(|v| *v > Version::current() && Some(*v) != dismissed)
}

/// The `tag_name` of a GitHub release (JSON), as a version.
pub fn parse_release(json: &str) -> Option<Version> {
    let at = json.find("\"tag_name\"")? + "\"tag_name\"".len();
    let rest = json[at..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    Version::parse(&rest[..rest.find('"')?])
}

/// The app's side: what is known, kept in the settings, and the check
/// under way.
#[derive(Default)]
pub struct Updates {
    /// Checking is on (the default).
    pub enabled: bool,
    /// When GitHub last answered, seconds since 1970 (0: never).
    pub checked: u64,
    /// The newest version GitHub named.
    pub latest: Option<Version>,
    /// The version the user waved away.
    pub dismissed: Option<Version>,
    check: Option<Check>,
    /// Asked for from the palette: the answer is said, even "newest".
    asked: bool,
}

impl Updates {
    pub fn new() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// Starts a check if checking is on and the last answer is a day old.
    pub fn start_if_due(&mut self, ctx: &egui::Context) {
        if self.enabled && self.check.is_none() && due(self.checked, now_secs()) {
            self.start(ctx);
        }
    }

    /// Checks now, and says the answer (palette).
    pub fn check_now(&mut self, ctx: &egui::Context) {
        self.asked = true;
        if self.check.is_none() {
            self.start(ctx);
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let ctx = ctx.clone();
        self.check = Some(Check::start(move || ctx.request_repaint()));
    }

    /// Takes the answer once it is in. For a check asked for, what to tell
    /// the user: `Ok` a notice, `Err` an error.
    pub fn poll(&mut self) -> Option<Result<String, String>> {
        let answer = self.check.as_ref()?.poll()?;
        self.check = None;
        let asked = std::mem::take(&mut self.asked);
        match answer {
            Ok(version) => {
                self.checked = now_secs();
                self.latest = Some(version);
                if version > Version::current() {
                    // Asked again: offered again, even if waved away.
                    if asked {
                        self.dismissed = None;
                    }
                    asked.then(|| Ok(format!("Crowbar Explorer {version} is out")))
                } else {
                    asked.then(|| {
                        Ok(format!(
                            "Crowbar Explorer {} is the newest version",
                            Version::current()
                        ))
                    })
                }
            }
            Err(e) => asked.then(|| Err(format!("Cannot check for updates: {e}"))),
        }
    }

    /// The version to offer in the status bar.
    pub fn offer(&self) -> Option<Version> {
        offer(self.latest, self.dismissed)
    }
}

/// A check under way.
pub struct Check {
    answer: Receiver<Result<Version, String>>,
}

impl Check {
    /// Asks GitHub on a new thread; `notify` runs when the answer is in.
    pub fn start(notify: impl Fn() + Send + 'static) -> Self {
        let (tx, answer) = crossbeam_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("updates".into())
            .spawn(move || {
                let url = format!("https://api.github.com/repos/{REPOSITORY}/releases/latest");
                let result = fetch(&url).and_then(|json| {
                    parse_release(&json).ok_or_else(|| "no version in GitHub's answer".to_owned())
                });
                let _ = tx.send(result);
                notify();
            });
        if let Err(e) = spawned {
            let (tx, answer) = crossbeam_channel::bounded(1);
            let _ = tx.send(Err(e.to_string()));
            return Self { answer };
        }
        Self { answer }
    }

    /// The answer, once it is in.
    pub fn poll(&self) -> Option<Result<Version, String>> {
        self.answer.try_recv().ok()
    }
}

fn user_agent() -> String {
    format!("Crowbar-Explorer/{}", Version::current())
}

/// GET `url` (https only), the body as text.
#[cfg(windows)]
fn fetch(url: &str) -> Result<String, String> {
    win::get(url)
}

/// GET `url` through `curl`, or `wget` when there is no curl.
#[cfg(not(windows))]
fn fetch(url: &str) -> Result<String, String> {
    use std::process::{Command, Stdio};
    let secs = TIMEOUT.as_secs().to_string();
    let agent = user_agent();
    let curl = Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "--max-time", &secs])
        .args([
            "-H",
            "Accept: application/vnd.github+json",
            "-A",
            &agent,
            url,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let output = match curl {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Command::new("wget")
            .args([
                "-q",
                "-O",
                "-",
                &format!("--timeout={secs}"),
                "-U",
                &agent,
                url,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output(),
        other => other,
    }
    .map_err(|e| format!("cannot run curl or wget: {e}"))?;
    if !output.status.success() {
        return Err(format!("the request failed ({})", output.status));
    }
    if output.stdout.len() > MAX_ANSWER {
        return Err("the answer is too long".into());
    }
    String::from_utf8(output.stdout).map_err(|_| "the answer is not text".into())
}

/// Opens `url` in the default browser, on a thread.
pub fn open_in_browser(url: String) {
    let _ = std::thread::Builder::new()
        .name("open-link".into())
        .spawn(move || {
            #[cfg(windows)]
            win::open(&url);
            #[cfg(not(windows))]
            {
                use std::process::{Command, Stdio};
                if let Ok(mut child) = Command::new("xdg-open")
                    .arg(&url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let _ = child.wait();
                }
            }
        });
}

#[cfg(windows)]
mod win {
    use super::{user_agent, MAX_ANSWER, TIMEOUT};
    use std::ffi::c_void;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Networking::WinHttp::*;

    /// A WinHTTP handle, closed when dropped.
    struct Handle(*mut c_void);

    impl Handle {
        fn new(raw: *mut c_void, what: &str) -> Result<Self, String> {
            if raw.is_null() {
                Err(format!("{what}: {}", windows::core::Error::from_thread()))
            } else {
                Ok(Self(raw))
            }
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: a handle WinHTTP gave us, closed once.
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }

    pub fn get(url: &str) -> Result<String, String> {
        let rest = url.strip_prefix("https://").ok_or("only https addresses")?;
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let path = if path.is_empty() { "/" } else { path };
        let ms = TIMEOUT.as_millis() as i32;
        // SAFETY: WinHTTP calls on handles owned here (closed in reverse
        // order by drop), with strings and buffers alive across each call.
        unsafe {
            let session = Handle::new(
                WinHttpOpen(
                    &HSTRING::from(user_agent()),
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    0,
                ),
                "open",
            )?;
            WinHttpSetTimeouts(session.0, ms, ms, ms, ms).map_err(|e| e.to_string())?;
            let connection = Handle::new(
                WinHttpConnect(
                    session.0,
                    &HSTRING::from(host),
                    INTERNET_DEFAULT_HTTPS_PORT,
                    0,
                ),
                "connect",
            )?;
            let request = Handle::new(
                WinHttpOpenRequest(
                    connection.0,
                    &HSTRING::from("GET"),
                    &HSTRING::from(path),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    std::ptr::null(),
                    WINHTTP_FLAG_SECURE,
                ),
                "request",
            )?;
            let headers: Vec<u16> = "Accept: application/vnd.github+json\r\n"
                .encode_utf16()
                .collect();
            WinHttpSendRequest(request.0, Some(&headers), None, 0, 0, 0)
                .map_err(|e| format!("send: {e}"))?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut())
                .map_err(|e| format!("receive: {e}"))?;
            let mut status = 0u32;
            let mut len = size_of::<u32>() as u32;
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut len,
                std::ptr::null_mut(),
            )
            .map_err(|e| format!("status: {e}"))?;
            if status != 200 {
                return Err(format!("GitHub answered {status}"));
            }
            let mut body = Vec::new();
            let mut block = vec![0u8; 16 * 1024];
            loop {
                let mut read = 0u32;
                WinHttpReadData(
                    request.0,
                    block.as_mut_ptr() as *mut c_void,
                    block.len() as u32,
                    &mut read,
                )
                .map_err(|e| format!("read: {e}"))?;
                if read == 0 {
                    break;
                }
                body.extend_from_slice(&block[..read as usize]);
                if body.len() > MAX_ANSWER {
                    return Err("the answer is too long".into());
                }
            }
            String::from_utf8(body).map_err(|_| "the answer is not text".into())
        }
    }

    pub fn open(url: &str) {
        use windows::Win32::System::Com::{
            CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        // SAFETY: COM for this thread (ShellExecute may use it), then one
        // call with strings alive across it.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            ShellExecuteW(
                None,
                &HSTRING::from("open"),
                &HSTRING::from(url),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_order() {
        assert_eq!(Version::parse("v1.7.0"), Some(Version(1, 7, 0)));
        assert_eq!(Version::parse("1.10.2"), Some(Version(1, 10, 2)));
        assert_eq!(Version::parse("2.0"), Some(Version(2, 0, 0)));
        assert_eq!(Version::parse("1.7.0-beta"), None);
        assert_eq!(Version::parse("1.7.0.1"), None);
        assert_eq!(Version::parse("latest"), None);
        assert_eq!(Version::parse(""), None);
        assert!(Version(1, 10, 0) > Version(1, 9, 9));
        assert_eq!(Version(1, 7, 0).to_string(), "1.7.0");
        assert_eq!(
            page(Version(1, 7, 0)),
            "https://github.com/M4vm/crowbar-explorer/releases/tag/v1.7.0"
        );
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn the_tag_is_read_from_githubs_answer() {
        let json = r#"{"url":"https://api.github.com/x","html_url":"https://github.com/x",
            "id":1,"author":{"login":"M4vm","html_url":"https://github.com/M4vm"},
            "tag_name" : "v1.7.0","name":"Crowbar Explorer 1.7.0","draft":false}"#;
        assert_eq!(parse_release(json), Some(Version(1, 7, 0)));
        assert_eq!(parse_release(r#"{"message":"Not Found"}"#), None);
        assert_eq!(parse_release(r#"{"tag_name":"nightly"}"#), None);
        assert_eq!(parse_release(r#"{"tag_name":"v1.7.0"#), None);
    }

    #[test]
    fn checks_once_a_day() {
        let day = EVERY.as_secs();
        assert!(due(0, 1_000));
        assert!(!due(1_000, 1_000 + day - 1));
        assert!(due(1_000, 1_000 + day));
        assert!(due(1_000, 999), "the clock went back");
    }

    #[test]
    fn only_newer_versions_not_waved_away_are_offered() {
        let now = Version::current();
        let next = Version(now.0, now.1 + 1, 0);
        assert_eq!(offer(Some(next), None), Some(next));
        assert_eq!(offer(Some(next), Some(next)), None);
        // Waved away an older one: the next is offered.
        assert_eq!(offer(Some(next), Some(now)), Some(next));
        assert_eq!(offer(Some(now), None), None);
        assert_eq!(offer(None, None), None);
    }
}
