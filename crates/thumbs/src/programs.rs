//! Thumbnails made by other programs (Linux): videos, PDFs, documents and
//! whatever else the desktop has a thumbnailer for.
//!
//! - The desktop's thumbnailers first: `thumbnailers/*.thumbnailer` in the
//!   XDG data folders, matched by the file's type (by its name).
//! - Else `ffmpeg` for videos and `pdftoppm` for PDFs, when installed.
//!
//! These programs parse files from anywhere, so they run in a `bwrap`
//! sandbox when it is installed and works: no network, the system read-only,
//! the home folder not there at all, one input file and one output folder.
//! With or without it they run at the lowest priority, at most
//! [`MAX_PROGRAMS`] at once, [`TIMEOUT`] long, with a limit on what they
//! write, and are ended with everything they started.
//!
//! No shell is involved, and a program never sees the file's own name: it
//! gets a plain one with the same extension, so no name can be taken for an
//! option or a command.

use crowbar_fs_engine::apps::{self, MimeDb};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Programs running at once, at most.
pub const MAX_PROGRAMS: usize = 2;
/// How long one thumbnail may take.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// Largest file a program may write (its own temporary files too).
const MAX_WRITE: u64 = 64 << 20;
/// Largest PNG read back, and its longest side.
const MAX_OUTPUT: u64 = 16 << 20;
const MAX_SIDE: u32 = 4096;
/// How far into a video the frame is taken, in seconds: past most fades from
/// black. The nearest key frame before it is used.
const VIDEO_AT: &str = "10";
/// The output's name in its folder, without `.png`.
const OUTPUT: &str = "thumb";

/// Why there is no thumbnail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Fail {
    /// The program ran and made none: it will not next time either.
    #[error("{0} made no thumbnail")]
    Made(String),
    /// Ended after [`TIMEOUT`].
    #[error("making the thumbnail took too long")]
    TimedOut,
    #[error("no longer wanted")]
    Cancelled,
    /// The program could not be run; says nothing about the file.
    #[error("{0}")]
    Run(String),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Fail::Run(e.to_string())
    }
}

/// One `.thumbnailer` file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Thumbnailer {
    /// The `Exec=` line, split.
    exec: Vec<String>,
    types: Vec<String>,
}

/// What makes a file's thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    program: PathBuf,
    kind: ToolKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolKind {
    /// The arguments of its `Exec=` line, field codes not filled in.
    Thumbnailer(Vec<String>),
    Ffmpeg,
    Pdftoppm,
}

impl Tool {
    /// The program and its version, near enough: a file it failed on is
    /// tried again after an update.
    pub fn id(&self) -> String {
        let changed = fs::metadata(&self.program)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        format!("{} {changed}", self.program.display())
    }
}

/// The programs on this computer that make thumbnails.
pub struct Programs {
    types: MimeDb,
    thumbnailers: Vec<Thumbnailer>,
    ffmpeg: Option<PathBuf>,
    pdftoppm: Option<PathBuf>,
    bwrap: Option<PathBuf>,
    /// Whether `bwrap` works here (asked once): some systems do not let
    /// users make namespaces.
    sandbox: OnceLock<bool>,
    timeout: Duration,
}

impl Programs {
    /// Reads the desktop's settings from the disk.
    pub fn load() -> Self {
        Self::from_dirs(&apps::data_dirs())
    }

    fn from_dirs(data: &[PathBuf]) -> Self {
        let types = MimeDb::load(data);
        let thumbnailers = thumbnailers(data, &types);
        Self {
            types,
            thumbnailers,
            ffmpeg: apps::find_program("ffmpeg"),
            pdftoppm: apps::find_program("pdftoppm"),
            bwrap: apps::find_program("bwrap"),
            sandbox: OnceLock::new(),
            timeout: TIMEOUT,
        }
    }

    /// Only the thumbnailers in `data`, no fallbacks, no sandbox (tests).
    #[cfg(test)]
    pub fn bare(data: &[PathBuf], timeout: Duration) -> Self {
        Self {
            ffmpeg: None,
            pdftoppm: None,
            bwrap: None,
            timeout,
            ..Self::from_dirs(data)
        }
    }

    /// What makes the thumbnail of the file at `path`, if anything does.
    pub fn tool_for(&self, path: &Path) -> Option<Tool> {
        let kind = self.types.glob_type(&path.file_name()?.to_string_lossy())?;
        // `.ts` is TypeScript far more often than an MPEG stream.
        if kind == "video/mp2t" && !is_mpeg_stream(path) {
            return None;
        }
        let listed = self
            .thumbnailers
            .iter()
            .filter(|t| t.types.contains(&kind))
            .find_map(|t| {
                Some(Tool {
                    program: apps::find_program(t.exec.first()?)?,
                    kind: ToolKind::Thumbnailer(t.exec[1..].to_vec()),
                })
            });
        listed.or_else(|| {
            let (program, kind) = if is_video(&kind) {
                (self.ffmpeg.clone()?, ToolKind::Ffmpeg)
            } else if kind == "application/pdf" || kind == "application/illustrator" {
                (self.pdftoppm.clone()?, ToolKind::Pdftoppm)
            } else {
                return None;
            };
            Some(Tool { program, kind })
        })
    }

    /// Runs `tool` for the file at `path` (absolute), longest side about
    /// `side`. The picture has straight alpha.
    pub fn make(
        &self,
        tool: &Tool,
        path: &Path,
        side: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<image::RgbaImage, Fail> {
        let until = Instant::now() + self.timeout;
        let work = WorkFolder::new(path)?;
        let sandbox = self.sandbox(until);
        let run = |seek: bool| -> Result<Option<image::RgbaImage>, Fail> {
            let places = match sandbox {
                Some(_) => work.inside(),
                None => work.outside(),
            };
            let args = tool.args(&places, side, seek);
            let mut command = match sandbox {
                Some(bwrap) => sandboxed(bwrap, &tool.program, path, &work, &places),
                None => {
                    let mut c = Command::new(&tool.program);
                    c.current_dir("/").env("TMPDIR", work.out());
                    c
                }
            };
            command.args(args);
            let done = run_limited(command, until, cancelled)?;
            Ok(if done { work.read() } else { None })
        };
        let made = match run(true)? {
            // Nothing that far in (some short clips): the first frame.
            None if tool.kind == ToolKind::Ffmpeg => run(false)?,
            made => made,
        };
        made.ok_or_else(|| {
            let name = tool.program.file_name().unwrap_or_default();
            Fail::Made(name.to_string_lossy().into_owned())
        })
    }

    /// `bwrap`, if it is installed and works.
    fn sandbox(&self, until: Instant) -> Option<&Path> {
        let bwrap = self.bwrap.as_deref()?;
        let works = *self.sandbox.get_or_init(|| {
            let mut probe = Command::new(bwrap);
            probe
                .args(["--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev"])
                .args(["--unshare-all", "--die-with-parent", "--new-session"])
                .args(["--", "true"]);
            run_limited(probe, until, &|| false) == Ok(true)
        });
        works.then_some(bwrap)
    }
}

/// Whether ffmpeg is asked for a type: videos, but not playlists.
fn is_video(kind: &str) -> bool {
    match kind {
        "application/vnd.rn-realmedia" | "application/vnd.ms-asf" | "application/mxf" => true,
        "video/vnd.mpegurl" => false,
        _ => kind.starts_with("video/"),
    }
}

/// Whether a file starts as an MPEG transport stream does: a sync byte every
/// 188 bytes (or every 192, after a 4-byte time code).
fn is_mpeg_stream(path: &Path) -> bool {
    let mut head = Vec::new();
    let read =
        crowbar_fs_engine::open_regular(path).and_then(|f| f.take(200).read_to_end(&mut head));
    let sync = |at: usize| head.get(at) == Some(&0x47);
    read.is_ok() && ((sync(0) && sync(188)) || (sync(4) && sync(196)))
}

/// The thumbnailers installed in `data`; a file in an earlier folder hides
/// later ones of the same name.
fn thumbnailers(data: &[PathBuf], types: &MimeDb) -> Vec<Thumbnailer> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for dir in data {
        let Ok(read) = fs::read_dir(dir.join("thumbnailers")) else {
            continue;
        };
        let mut files: Vec<PathBuf> = read
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "thumbnailer"))
            .collect();
        files.sort();
        for file in files {
            let name = file.file_name().map(OsStr::to_owned);
            if seen.contains(&name) {
                continue;
            }
            seen.push(name);
            let parsed = fs::read_to_string(&file)
                .ok()
                .and_then(|text| parse_thumbnailer(&text));
            if let Some(mut t) = parsed {
                for kind in &mut t.types {
                    *kind = types.canonical(kind);
                }
                out.push(t);
            }
        }
    }
    out
}

/// The `[Thumbnailer Entry]` group, if its program is installed.
fn parse_thumbnailer(text: &str) -> Option<Thumbnailer> {
    let mut in_group = false;
    let (mut try_exec, mut exec, mut types) = (None, None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_group = line == "[Thumbnailer Entry]";
        } else if let Some((key, value)) = line.split_once('=').filter(|_| in_group) {
            let value = value.trim();
            match key.trim() {
                "TryExec" => try_exec = Some(apps::unescape(value)),
                "Exec" => exec = Some(apps::unescape(value)),
                "MimeType" => types = Some(value),
                _ => {}
            }
        }
    }
    if let Some(program) = try_exec {
        apps::find_program(&program)?;
    }
    let exec = apps::split_exec(&exec?)?;
    apps::find_program(exec.first()?)?;
    let types = types?
        .split(';')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect();
    Some(Thumbnailer { exec, types })
}

/// The paths a program is given, all absolute.
struct Places {
    input: PathBuf,
    /// The output's folder.
    out: PathBuf,
}

impl Places {
    fn output(&self) -> PathBuf {
        self.out.join(OUTPUT).with_extension("png")
    }
}

impl Tool {
    /// The program's arguments. `seek`: a video's frame from a little way
    /// in, not the first.
    fn args(&self, places: &Places, side: u32, seek: bool) -> Vec<OsString> {
        match &self.kind {
            ToolKind::Thumbnailer(exec) => exec.iter().map(|a| fill(a, places, side)).collect(),
            ToolKind::Ffmpeg => {
                let mut args: Vec<OsString> =
                    ["-nostdin", "-hide_banner", "-loglevel", "quiet", "-y"]
                        .map(OsString::from)
                        .to_vec();
                args.extend(["-threads", "1", "-protocol_whitelist", "file"].map(OsString::from));
                if seek {
                    // The key frame before that point, as it comes: one
                    // frame decoded, whatever the video's length.
                    args.extend(["-noaccurate_seek", "-ss", VIDEO_AT].map(OsString::from));
                }
                let mut input = OsString::from("file:");
                input.push(&places.input);
                args.extend(["-i".into(), input]);
                // Shrunk to fit, with square pixels. A key frame before the
                // point has a negative time, and would be dropped: hence
                // `setpts`.
                let k = format!("min(1,{side}/max(iw*sar,ih))");
                let scale = format!(
                    "setpts=0,scale=w='max(1,trunc(iw*sar*{k}))':h='max(1,trunc(ih*{k}))',setsar=1,format=rgb24"
                );
                args.extend(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf"].map(OsString::from));
                args.push(scale.into());
                args.extend(
                    [
                        "-frames:v",
                        "1",
                        "-c:v",
                        "png",
                        "-f",
                        "image2",
                        "-update",
                        "1",
                    ]
                    .map(OsString::from),
                );
                let mut output = OsString::from("file:");
                output.push(places.output());
                args.push(output);
                args
            }
            ToolKind::Pdftoppm => {
                let mut args: Vec<OsString> = ["-q", "-png", "-singlefile", "-f", "1", "-l", "1"]
                    .map(OsString::from)
                    .to_vec();
                args.extend(["-scale-to".into(), side.to_string().into()]);
                // It adds ".png" itself.
                args.extend([
                    places.input.clone().into_os_string(),
                    places.out.join(OUTPUT).into_os_string(),
                ]);
                args
            }
        }
    }
}

/// One `Exec=` argument with its field codes filled in: `%i` the input file,
/// `%u` its URI, `%o` the output file, `%s` the size, `%%` a percent sign.
fn fill(arg: &str, places: &Places, side: u32) -> OsString {
    let mut out = OsString::new();
    let mut chars = arg.chars();
    while let Some(c) = chars.next() {
        let code = if c == '%' { chars.next() } else { None };
        match (c, code) {
            ('%', Some('i')) => out.push(&places.input),
            ('%', Some('u')) => match crate::freedesktop::file_uri(&places.input) {
                Some(uri) => out.push(uri),
                None => out.push(&places.input),
            },
            ('%', Some('o')) => out.push(places.output()),
            ('%', Some('s')) => out.push(side.to_string()),
            ('%', Some('%') | None) => out.push("%"),
            // Not a code of the specification: left out.
            ('%', Some(_)) => {}
            (c, _) => out.push(c.encode_utf8(&mut [0; 4])),
        }
    }
    out
}

/// A private folder for one run, removed when dropped.
struct WorkFolder {
    root: PathBuf,
    /// `input.<extension>`.
    input: String,
}

impl WorkFolder {
    fn new(path: &Path) -> io::Result<Self> {
        static RUNS: AtomicU64 = AtomicU64::new(0);
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let root = base.join(format!("crowbar-thumb-{}-{n}", std::process::id()));
        // Not recursive: fails if someone else made it first.
        let make = |p: &Path| fs::DirBuilder::new().mode(0o700).create(p);
        make(&root)?;
        // The extension helps programs tell the format; nothing odd in it.
        let extension: String = path
            .extension()
            .and_then(OsStr::to_str)
            .filter(|e| e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let folder = Self {
            root,
            input: format!("input{extension}"),
        };
        make(&folder.out())?;
        // For programs outside the sandbox.
        std::os::unix::fs::symlink(path, folder.root.join(&folder.input))?;
        Ok(folder)
    }

    /// Where the program writes.
    fn out(&self) -> PathBuf {
        self.root.join("out")
    }

    /// The paths without a sandbox.
    fn outside(&self) -> Places {
        Places {
            input: self.root.join(&self.input),
            out: self.out(),
        }
    }

    /// The paths in the sandbox.
    fn inside(&self) -> Places {
        Places {
            input: Path::new("/crowbar").join(&self.input),
            out: PathBuf::from("/tmp"),
        }
    }

    /// The picture the program wrote.
    fn read(&self) -> Option<image::RgbaImage> {
        let file = self.outside().output();
        // Not followed: only a real file the program wrote.
        let meta = fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() || meta.len() > MAX_OUTPUT {
            return None;
        }
        let bytes = fs::read(&file).ok()?;
        let mut reader =
            image::ImageReader::with_format(io::Cursor::new(bytes), image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_SIDE);
        limits.max_image_height = Some(MAX_SIDE);
        reader.limits(limits);
        Some(reader.decode().ok()?.into_rgba8())
    }
}

impl Drop for WorkFolder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// `bwrap` set up as GNOME does for its thumbnailers: the system's programs
/// and fonts read-only, the input file read-only, the output folder as
/// `/tmp`, nothing else. The program and its arguments come after.
fn sandboxed(
    bwrap: &Path,
    program: &Path,
    path: &Path,
    work: &WorkFolder,
    places: &Places,
) -> Command {
    let mut c = Command::new(bwrap);
    c.current_dir("/").env_clear();
    c.args(["--unshare-all", "--die-with-parent", "--new-session"]);
    c.args(["--ro-bind", "/usr", "/usr"]);
    for dir in ["/bin", "/sbin", "/lib", "/lib64", "/lib32"] {
        // Links into /usr on most systems, real folders on some.
        match fs::read_link(dir) {
            Ok(to) => c.arg("--symlink").arg(to).arg(dir),
            Err(_) => c.args(["--ro-bind-try", dir, dir]),
        };
    }
    for shared in [
        "/etc/ld.so.cache",
        "/etc/alternatives",
        "/etc/fonts",
        "/var/cache/fontconfig",
        "/opt",
        "/nix/store",
        "/run/current-system",
        "/gnu/store",
    ] {
        c.args(["--ro-bind-try", shared, shared]);
    }
    c.args(["--proc", "/proc", "--dev", "/dev"]);
    c.arg("--bind").arg(work.out()).arg("/tmp");
    // A thumbnailer the user installed at home.
    if !program.starts_with("/usr") {
        c.arg("--ro-bind-try").arg(program).arg(program);
    }
    c.arg("--ro-bind").arg(path).arg(&places.input);
    c.args(["--remount-ro", "/", "--chdir", "/tmp"]);
    for (key, value) in [
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
        ("HOME", "/tmp"),
        ("TMPDIR", "/tmp"),
        ("LANG", "C.UTF-8"),
        ("GIO_USE_VFS", "local"),
    ] {
        c.env(key, value);
    }
    c.arg("--").arg(program);
    c
}

/// Runs `command` to its end, or ends it and everything it started when
/// `until` passes or `cancelled` turns true. True when it succeeded.
fn run_limited(
    mut command: Command,
    until: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, Fail> {
    if cancelled() {
        return Err(Fail::Cancelled);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    // SAFETY: `limit_self` only makes system calls that are safe between
    // fork and exec: no allocation, no locks.
    unsafe { command.pre_exec(limit_self) };
    let mut group = Group {
        child: command.spawn()?,
        reaped: false,
    };
    loop {
        if group.has_ended()? {
            return Ok(group.end()?.success());
        }
        if cancelled() {
            return Err(Fail::Cancelled);
        }
        if Instant::now() >= until {
            return Err(Fail::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// In the new process, before the program starts: lowest priority, limits
/// on file size, processor time and core dumps, ended with this app.
fn limit_self() -> io::Result<()> {
    let limit = |max: u64| libc::rlimit {
        rlim_cur: max,
        rlim_max: max,
    };
    let (size, time, none) = (limit(MAX_WRITE), limit(TIMEOUT.as_secs() * 2), limit(0));
    // SAFETY: the pointers are to locals alive across the calls; the other
    // arguments are plain numbers. A limit that cannot be set (a stricter
    // one is there already) is no reason not to run.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        libc::setrlimit(libc::RLIMIT_FSIZE, &size);
        libc::setrlimit(libc::RLIMIT_CPU, &time);
        libc::setrlimit(libc::RLIMIT_CORE, &none);
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    }
    Ok(())
}

/// A program and the process group it leads: killed and reaped when dropped.
struct Group {
    child: Child,
    reaped: bool,
}

impl Group {
    /// Whether the program itself has ended. It is not reaped yet, so its
    /// number cannot be given to another process.
    fn has_ended(&self) -> io::Result<bool> {
        // SAFETY: all zeroes is a valid siginfo_t; waitid fills it in.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // SAFETY: `info` is alive across the call; the child is ours and
        // not reaped.
        let r = unsafe { libc::waitid(libc::P_PID, self.child.id(), &mut info, flags) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: waitid succeeded: the field is set, or zero as before.
        Ok(unsafe { info.si_pid() } != 0)
    }

    /// Kills whatever is left of the group and reaps the program. One that
    /// has ended by itself keeps its own exit status.
    fn end(&mut self) -> io::Result<ExitStatus> {
        if !self.reaped {
            // SAFETY: plain numbers. The group's leader is not reaped, so
            // its number is still this group's.
            unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
            self.reaped = true;
        }
        self.child.wait()
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

/// Writes a program for a test. A copy made by another process: were this
/// one to write it, a test forking at that moment would hold it open, and
/// running it would fail as "text file busy".
#[cfg(test)]
pub fn write_script(program: &Path, text: &str) {
    let draft = program.with_extension("draft");
    fs::write(&draft, text).unwrap();
    let mut install = Command::new("install");
    install.args(["-m", "755"]).arg(&draft).arg(program);
    assert!(install.status().unwrap().success());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-prog-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A data folder where `*.fake` files are made by a script. `$1` is the
    /// input, `$2` the output, `$3` the size.
    fn fake(dir: &Path, script: &str) -> PathBuf {
        let data = dir.join("data");
        fs::create_dir_all(data.join("mime")).unwrap();
        fs::create_dir_all(data.join("thumbnailers")).unwrap();
        fs::write(data.join("mime/globs2"), "50:application/x-fake:*.fake\n").unwrap();
        let program = dir.join("fake-thumbnailer");
        crate::programs::write_script(&program, &format!("#!/bin/sh\n{script}\n"));
        let p = program.display();
        fs::write(
            data.join("thumbnailers/fake.thumbnailer"),
            format!("[Thumbnailer Entry]\nTryExec={p}\nExec={p} %i %o %s\nMimeType=application/x-fake;\n"),
        )
        .unwrap();
        data
    }

    fn sample_png(path: &Path) {
        image::RgbaImage::from_pixel(300, 150, image::Rgba([10, 20, 30, 255]))
            .save(path)
            .unwrap();
    }

    fn never() -> bool {
        false
    }

    #[test]
    fn thumbnailer_files_are_read() {
        let t = parse_thumbnailer(
            "[Other]\nExec=no\n[Thumbnailer Entry]\nTryExec=sh\n\
             Exec=sh \"a b\" -i %i --size=%s\nMimeType=a/b;c/d;\n",
        )
        .unwrap();
        assert_eq!(t.exec, ["sh", "a b", "-i", "%i", "--size=%s"]);
        assert_eq!(t.types, ["a/b", "c/d"]);
        // Not installed.
        let gone = "[Thumbnailer Entry]\nTryExec=no-such-program-x\nExec=sh %i\nMimeType=a/b;\n";
        assert_eq!(parse_thumbnailer(gone), None);
    }

    #[test]
    fn field_codes_are_filled() {
        let places = Places {
            input: "/w/input.x y".into(),
            out: "/w/out".into(),
        };
        let f = |a: &str| fill(a, &places, 256);
        assert_eq!(f("%i"), "/w/input.x y");
        assert_eq!(f("--u=%u"), "--u=file:///w/input.x%20y");
        assert_eq!(f("%o"), "/w/out/thumb.png");
        assert_eq!(f("%sx%s"), "256x256");
        assert_eq!(f("100%%%z%"), "100%%");
    }

    #[test]
    fn a_program_gets_a_plain_name_and_its_picture_is_read() {
        let dir = scratch("plain");
        // Fails unless its arguments are what they should be.
        let data = fake(
            &dir,
            r#"case "$1" in */input.fake) ;; *) exit 3;; esac
[ "$3" = 256 ] || exit 4
cat "$1" > "$2""#,
        );
        let programs = Programs::bare(&[data], TIMEOUT);
        let file = dir.join("-o $(touch hacked) `x`; \"q\".fake");
        sample_png(&dir.join("sample.png"));
        fs::rename(dir.join("sample.png"), &file).unwrap();
        let tool = programs.tool_for(&file).unwrap();
        let image = programs.make(&tool, &file, 256, &never).unwrap();
        assert_eq!(image.dimensions(), (300, 150));
        assert_eq!(programs.tool_for(&dir.join("x.unknown")), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn slow_programs_are_ended_with_their_children() {
        let dir = scratch("slow");
        // The child would write a file after a second.
        let data = fake(
            &dir,
            r#"(sleep 1; echo x > "$(readlink "$1")".late) & sleep 30"#,
        );
        let file = dir.join("a.fake");
        fs::write(&file, "x").unwrap();
        let programs = Programs::bare(&[data], Duration::from_millis(200));
        let tool = programs.tool_for(&file).unwrap();
        let start = Instant::now();
        assert_eq!(
            programs.make(&tool, &file, 256, &never),
            Err(Fail::TimedOut)
        );
        assert_eq!(
            programs.make(&tool, &file, 256, &|| start.elapsed().as_millis() > 300),
            Err(Fail::Cancelled)
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1300));
        assert!(!dir.join("a.fake.late").exists(), "the child lived on");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn links_oversized_and_missing_output_are_no_thumbnail() {
        let dir = scratch("output");
        let file = dir.join("a.fake");
        sample_png(&dir.join("real.png"));
        fs::write(&file, "x").unwrap();
        for script in [
            format!("ln -s {}/real.png \"$2\"", dir.display()),
            format!("cp {}/real.png \"$2\"; exit 1", dir.display()),
            "head -c 70000000 /dev/zero > \"$2\"".to_owned(),
            "exit 0".to_owned(),
        ] {
            let programs = Programs::bare(&[fake(&dir, &script)], TIMEOUT);
            let tool = programs.tool_for(&file).unwrap();
            let made = programs.make(&tool, &file, 256, &never);
            assert!(matches!(made, Err(Fail::Made(_))), "{script}: {made:?}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn typescript_is_not_a_video() {
        let dir = scratch("ts");
        let file = dir.join("main.ts");
        fs::write(&file, "export const x = 1;\n".repeat(30)).unwrap();
        assert!(!is_mpeg_stream(&file));
        let mut stream = vec![0u8; 400];
        (stream[0], stream[188]) = (0x47, 0x47);
        fs::write(&file, stream).unwrap();
        assert!(is_mpeg_stream(&file));
        let _ = fs::remove_dir_all(dir);
    }

    /// In the sandbox: the output is made, and the home folder, the rest of
    /// the disk and the network are out of reach.
    #[test]
    fn the_sandbox_hides_everything_else() {
        let dir = scratch("sandbox");
        fs::write(dir.join("secret"), "s").unwrap();
        let data = fake(
            &dir,
            &format!(
                r#"[ -e {0}/secret ] && exit 3
[ -d "$HOME/.config" ] && exit 4
echo x > "$1" && exit 5
echo x > /usr/x && exit 6
echo x > /x && exit 7
[ "$(grep -c : /proc/net/dev)" -le 1 ] || exit 8
cat "$1" > "$2""#,
                dir.display()
            ),
        );
        let mut programs = Programs::bare(&[data], TIMEOUT);
        programs.bwrap = apps::find_program("bwrap");
        if programs.sandbox(Instant::now() + TIMEOUT).is_none() {
            eprintln!("skipped: no working bwrap here");
            let _ = fs::remove_dir_all(dir);
            return;
        }
        let file = dir.join("a b.fake");
        sample_png(&dir.join("sample.png"));
        fs::rename(dir.join("sample.png"), &file).unwrap();
        let tool = programs.tool_for(&file).unwrap();
        let image = programs.make(&tool, &file, 256, &never).unwrap();
        assert_eq!(image.dimensions(), (300, 150));
        let _ = fs::remove_dir_all(dir);
    }
}
