//! Who is using a file, on Linux: `/proc` tells what each process holds.
//!
//! For each process: its open files (`fd`), current folder (`cwd`), root
//! (`root`), program (`exe`) and mapped files (`maps`, libraries too).
//!
//! - A file asked about is found by device and inode, so a hard link or a
//!   renamed file is the same file, and a same-named file inside a container
//!   is not.
//! - What is inside a folder asked about is found by path, checked to be
//!   the same file as the one held. Nothing is walked, so there is no cap.
//!   Not found: a file there that is held through a hard link elsewhere.
//! - `maps` gives the filesystem's device, which on btrfs is not the one a
//!   file reports. So a mapped file is matched by inode, then looked up by
//!   its path to compare the device.
//!
//! The kernel lets only root look into other users' programs and into
//! protected ones: [`Found::unseen`] says that some were not looked into.
//!
//! A signal goes through a pidfd, which stays with one process, after its
//! start time is compared: never to a later process with the same id.
#![allow(clippy::disallowed_methods)] // Off the UI thread (see `locks`).

use super::{Found, Locker, LockerKind};
use crate::ControlFlow;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Progress is told once for this many processes.
const STEP: usize = 32;

/// Which file it is, by any name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileId {
    major: u32,
    minor: u32,
    inode: u64,
}

/// The file at `path`, and whether it is a folder. `follow` looks through a
/// link, as needed for the ones in `/proc`.
fn file_id(path: &Path, follow: bool) -> io::Result<(FileId, bool)> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // What the kernel knows already: a network server that does not answer
    // is not asked.
    let mut flags = libc::AT_STATX_DONT_SYNC | libc::AT_NO_AUTOMOUNT;
    if !follow {
        flags |= libc::AT_SYMLINK_NOFOLLOW;
    }
    let mut out = std::mem::MaybeUninit::<libc::statx>::uninit();
    // SAFETY: a NUL-terminated path, and room for the one struct it fills.
    let code = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            flags,
            libc::STATX_TYPE | libc::STATX_INO,
            out.as_mut_ptr(),
        )
    };
    if code != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: filled in, as the call succeeded.
    let s = unsafe { out.assume_init() };
    let id = FileId {
        major: s.stx_dev_major,
        minor: s.stx_dev_minor,
        inode: s.stx_ino,
    };
    let dir = u32::from(s.stx_mode) & libc::S_IFMT == libc::S_IFDIR;
    Ok((id, dir))
}

/// How a process holds something asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    No,
    Folder,
    File,
}

impl Held {
    fn from_dir(dir: bool) -> Held {
        if dir {
            Held::Folder
        } else {
            Held::File
        }
    }
}

/// What is asked about, ready to compare with.
#[derive(Default)]
struct Asked {
    ids: HashSet<FileId>,
    inodes: HashSet<u64>,
    /// Folders, links in their paths resolved as the kernel shows them.
    folders: HashSet<PathBuf>,
    /// Mapped files compared already: the same libraries are everywhere.
    mapped: HashMap<(u64, Vec<u8>), bool>,
}

impl Asked {
    /// An item that is gone is left out: nobody can hold it by that name.
    fn new(paths: &[PathBuf]) -> Asked {
        let mut asked = Asked::default();
        for path in paths {
            let path = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            let Ok((id, dir)) = file_id(&path, true) else {
                continue;
            };
            asked.ids.insert(id);
            asked.inodes.insert(id.inode);
            if dir {
                asked.folders.insert(path);
            }
        }
        asked
    }

    fn below(&self, path: &Path) -> bool {
        !self.folders.is_empty() && path.ancestors().any(|a| self.folders.contains(a))
    }

    /// Whether the `/proc` link `link` leads to something asked about.
    fn link(&self, link: &Path) -> io::Result<Held> {
        let target = fs::read_link(link)?;
        // Sockets, pipes and the like have no path.
        if !target.as_os_str().as_bytes().starts_with(b"/") {
            return Ok(Held::No);
        }
        let (id, dir) = file_id(link, true)?;
        if self.ids.contains(&id) {
            return Ok(Held::from_dir(dir));
        }
        // By path: it must be the very file there now, not a deleted one
        // nor a container's own file with the same path.
        if self.below(&target) && file_id(&target, false).is_ok_and(|(now, _)| now == id) {
            return Ok(Held::from_dir(dir));
        }
        Ok(Held::No)
    }

    /// Whether the mapped file `inode`, shown as `path`, is asked about.
    fn mapping(&mut self, inode: u64, path: &[u8]) -> bool {
        let key = (inode, path.to_vec());
        if let Some(&known) = self.mapped.get(&key) {
            return known;
        }
        let is = |path: &Path| {
            (self.inodes.contains(&inode) || self.below(path))
                && file_id(path, false).is_ok_and(|(id, _)| {
                    id.inode == inode && (self.ids.contains(&id) || self.below(path))
                })
        };
        // A line break in a name is written as \012.
        let found = is(Path::new(OsStr::from_bytes(path)))
            || unescaped(path).is_some_and(|p| is(Path::new(&p)));
        self.mapped.insert(key, found);
        found
    }
}

/// `path` with `\012` turned back into line breaks, if it has any.
fn unescaped(path: &[u8]) -> Option<OsString> {
    const BREAK: &[u8] = b"\\012";
    let mut out = Vec::with_capacity(path.len());
    let mut rest = path;
    while let Some(i) = rest.windows(BREAK.len()).position(|w| w == BREAK) {
        out.extend_from_slice(&rest[..i]);
        out.push(b'\n');
        rest = &rest[i + BREAK.len()..];
    }
    if rest.len() == path.len() {
        return None;
    }
    out.extend_from_slice(rest);
    Some(OsString::from_vec(out))
}

/// The inode and path in a line of `maps`; `None` when it maps no file.
fn mapped_file(line: &[u8]) -> Option<(u64, &[u8])> {
    // "7f1c-7f1d r-xp 00001000 00:21 1234      /usr/lib/libc.so.6"
    let mut rest = line;
    let mut inode = 0;
    for field in 0..5 {
        let end = rest.iter().position(|&b| b == b' ')?;
        if field == 4 {
            inode = std::str::from_utf8(&rest[..end]).ok()?.parse().ok()?;
        }
        rest = &rest[end + 1..];
    }
    let path = rest.trim_ascii_start();
    (inode != 0 && path.starts_with(b"/")).then_some((inode, path))
}

/// The parts of `/proc/PID/stat` used here.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stat {
    /// The first 15 bytes of the program's name.
    comm: String,
    /// Ended, but not yet collected by its parent: it holds nothing.
    ended: bool,
    /// Runs in a terminal.
    tty: bool,
    kernel: bool,
    /// Clock ticks from the computer's start to the process's.
    started: u64,
}

/// `PF_KTHREAD`: a part of the kernel.
const KERNEL_THREAD: u64 = 0x0020_0000;

fn parse_stat(text: &[u8]) -> Option<Stat> {
    // "12 (name) S 1 ...": the name may hold spaces and brackets itself.
    let open = text.iter().position(|&b| b == b'(')?;
    let close = text.iter().rposition(|&b| b == b')')?;
    let comm = String::from_utf8_lossy(text.get(open + 1..close)?).into_owned();
    let rest = std::str::from_utf8(text.get(close + 1..)?).ok()?;
    let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
    Some(Stat {
        comm,
        ended: matches!(*fields.first()?, "Z" | "X"),
        tty: *fields.get(4)? != "0",
        kernel: fields.get(6)?.parse::<u64>().ok()? & KERNEL_THREAD != 0,
        started: fields.get(19)?.parse().ok()?,
    })
}

fn stat_of(pid: u32) -> io::Result<Stat> {
    let text = fs::read(format!("/proc/{pid}/stat"))?;
    parse_stat(&text).ok_or_else(|| io::Error::other("cannot read what the process is"))
}

fn denied(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied
}

/// How process `pid` holds something asked about; an error when it cannot
/// be looked into.
fn held_by(pid: u32, asked: &mut Asked) -> io::Result<Held> {
    let us = pid == std::process::id();
    // This app's own folders do not count: they do not stop a delete.
    let counts = |held: Held| held == Held::File || (held == Held::Folder && !us);
    let proc = PathBuf::from(format!("/proc/{pid}"));
    for name in ["cwd", "root", "exe"] {
        match asked.link(&proc.join(name)) {
            Ok(held) if counts(held) => return Ok(held),
            Err(e) if denied(&e) => return Err(e),
            _ => {}
        }
    }
    for fd in fs::read_dir(proc.join("fd"))?.filter_map(Result::ok) {
        // One closed meanwhile is passed over.
        match asked.link(&fd.path()) {
            Ok(held) if counts(held) => return Ok(held),
            _ => {}
        }
    }
    let maps = fs::read(proc.join("maps"))?;
    let mut last = None;
    for line in maps.split(|&b| b == b'\n') {
        let file = mapped_file(line);
        // A file's parts are mapped one after the other.
        if file.is_none() || file == last {
            continue;
        }
        last = file;
        if file.is_some_and(|(inode, path)| asked.mapping(inode, path)) {
            return Ok(Held::File);
        }
    }
    Ok(Held::No)
}

/// The processes there are now.
fn processes() -> io::Result<Vec<u32>> {
    let mut pids: Vec<u32> = fs::read_dir("/proc")?
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    pids.sort_unstable();
    Ok(pids)
}

pub fn who_uses(
    paths: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize) -> ControlFlow<()>,
) -> io::Result<Found> {
    let stopped = || io::Error::new(io::ErrorKind::Interrupted, "stopped");
    let pids = processes()?;
    let total = pids.len();
    if progress(0, total).is_break() {
        return Err(stopped());
    }
    let mut asked = Asked::new(paths);
    let mut holding = Vec::new();
    // A /proc set to hide other users' processes does not list the first.
    let mut unseen = !pids.contains(&1);
    for (i, &pid) in pids.iter().enumerate() {
        if i > 0 && i % STEP == 0 && progress(i, total).is_break() {
            return Err(stopped());
        }
        // One that ended meanwhile holds nothing.
        let Ok(stat) = stat_of(pid) else { continue };
        if stat.kernel || stat.ended {
            continue;
        }
        match held_by(pid, &mut asked) {
            Ok(Held::No) => {}
            Ok(_) => holding.push((pid, stat)),
            Err(e) => unseen |= denied(&e),
        }
    }
    let mut lockers: Vec<Locker> = Vec::new();
    if !holding.is_empty() {
        let names = crate::apps::Names::load();
        lockers.extend(holding.iter().map(|(pid, stat)| locker(*pid, stat, &names)));
    }
    super::sort(&mut lockers);
    let _ = progress(total, total);
    Ok(Found {
        lockers,
        checked: paths.len(),
        unseen,
        ..Found::default()
    })
}

/// The programs a desktop session cannot go on without: ending one logs
/// the user out, unsaved work and all.
const SESSION: [&str; 34] = [
    "Hyprland",
    "Xorg",
    "Xwayland",
    "cinnamon",
    "cinnamon-session",
    "cosmic-comp",
    "cosmic-session",
    "dbus-broker",
    "dbus-broker-launch",
    "dbus-daemon",
    "gdm-session-worker",
    "gdm-wayland-session",
    "gdm-x-session",
    "gnome-session-binary",
    "gnome-session-init-worker",
    "gnome-session-service",
    "gnome-shell",
    "i3",
    "ksmserver",
    "kwin_wayland",
    "kwin_wayland_wrapper",
    "kwin_x11",
    "labwc",
    "lxqt-session",
    "mate-session",
    "niri",
    "plasma_session",
    "river",
    "startplasma-wayland",
    "startplasma-x11",
    "sway",
    "systemd",
    "wayfire",
    "xfce4-session",
];

/// Programs that run others' scripts: the script's name says more.
fn runs_scripts(program: &str) -> bool {
    ["python", "perl", "ruby", "gjs", "bash", "dash", "sh"]
        .iter()
        .any(|p| {
            program
                .strip_prefix(p)
                .is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        })
}

/// The last part of a process's control group: the name systemd runs it by.
fn unit_of(pid: u32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("0::"))?;
    Some(path.rsplit('/').next()?.to_owned())
}

/// "cups" for "cups.service"; none for a program the desktop started.
fn service_of(unit: &str) -> Option<&str> {
    let name = unit.strip_suffix(".service")?;
    let desktop = ["app-", "dbus-", "user@"];
    (!desktop.iter().any(|d| name.starts_with(d))).then_some(name)
}

/// "org.gimp.GIMP" for "app-flatpak-org.gimp.GIMP-4312.scope".
fn flatpak_of(unit: &str) -> Option<&str> {
    let rest = unit.strip_prefix("app-flatpak-")?;
    rest.strip_suffix(".scope")?.rsplit_once('-').map(|p| p.0)
}

fn locker(pid: u32, stat: &Stat, names: &crate::apps::Names) -> Locker {
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| {
        // A program updated while it runs: its file is gone, not its name.
        match p.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            Some(kept) => PathBuf::from(OsStr::from_bytes(kept)),
            None => p,
        }
    });
    let program = exe
        .as_deref()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        // A script's own name, or that of a program kept as "2.1.353".
        .filter(|p| !runs_scripts(p) && p.chars().any(char::is_alphabetic))
        .unwrap_or_else(|| stat.comm.clone());
    let unit = unit_of(pid).unwrap_or_default();
    let shown = flatpak_of(&unit)
        .and_then(|id| names.of_id(id))
        .or_else(|| names.of_program(&program));
    let service = service_of(&unit).map(str::to_owned);
    let critical =
        pid == 1 || SESSION.contains(&program.as_str()) || SESSION.contains(&stat.comm.as_str());
    let kind = if critical {
        LockerKind::Critical
    } else if service.is_some() {
        LockerKind::Service
    } else if stat.tty {
        LockerKind::Console
    } else if shown.is_some() {
        LockerKind::Window
    } else {
        LockerKind::Other
    };
    Locker {
        pid,
        started: stat.started,
        name: shown.map_or(program, str::to_owned),
        service,
        kind,
        // Wayland tells no program about another's windows.
        windowed: false,
        exe,
    }
}

/// The very process `locker` names, open to be signalled.
struct Process(OwnedFd);

impl Process {
    /// Refused for what must never be signalled, and when the id is another
    /// process's by now.
    fn open(locker: &Locker) -> io::Result<Process> {
        let gone = || io::Error::new(io::ErrorKind::NotFound, "it has closed already");
        if locker.is_us() {
            return Err(io::Error::other("that is this window"));
        }
        if locker.pid <= 1 || locker.kind == LockerKind::Critical {
            return Err(io::Error::other("the system needs it to keep running"));
        }
        let pid = libc::pid_t::try_from(locker.pid).map_err(|_| gone())?;
        // SAFETY: two plain numbers; a new descriptor or -1 comes back.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        let fd = i32::try_from(fd).unwrap_or(-1);
        if fd < 0 {
            let e = io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::ESRCH) => gone(),
                _ => e,
            });
        }
        // SAFETY: a descriptor just made, which nothing else owns.
        let process = Process(unsafe { OwnedFd::from_raw_fd(fd) });
        // Compared after opening: if it is the one meant, so is `process`.
        let stat = stat_of(locker.pid).map_err(|_| gone())?;
        if stat.kernel {
            return Err(io::Error::other("it is part of the kernel"));
        }
        if stat.started != locker.started || stat.ended {
            return Err(gone());
        }
        Ok(process)
    }

    fn signal(&self, signal: i32) -> io::Result<()> {
        let info = std::ptr::null::<libc::siginfo_t>();
        // SAFETY: a live pidfd, and no details to pass (a null `info`).
        let code = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                info,
                0,
            )
        };
        if code != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether it ended within `wait`.
    fn ended(&self, wait: Duration) -> bool {
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one live pollfd, as the count says.
        unsafe { libc::poll(&mut poll, 1, wait) == 1 }
    }
}

pub fn show(_locker: &Locker) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Linux lets no program bring another's window forward",
    ))
}

/// SIGTERM: the program quits in its own way, or takes no notice.
pub fn close(locker: &Locker) -> io::Result<usize> {
    Process::open(locker)?.signal(libc::SIGTERM)?;
    Ok(1)
}

/// SIGKILL, and a short wait for it to be gone.
pub fn end(locker: &Locker) -> io::Result<()> {
    let process = Process::open(locker)?;
    process.signal(libc::SIGKILL)?;
    // Gone before the next check, so that check does not still list it.
    if !process.ended(Duration::from_secs(2)) {
        return Err(io::Error::other("it is still ending"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{close, end, who_uses, who_uses_with};
    use super::*;
    use std::process::{Child, Command, Stdio};

    /// A new folder with `a.txt` and `sub/b.txt`, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let name = format!("crowbar-locks-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("sub")).unwrap();
            fs::write(dir.join("a.txt"), b"a").unwrap();
            fs::write(dir.join("sub").join("b.txt"), b"b").unwrap();
            Scratch(dir)
        }

        fn at(&self, inside: &str) -> PathBuf {
            self.0.join(inside)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A child of this test, ended when dropped.
    struct Kill(Child);

    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// `sleep` holding `file` open as its input.
    fn holder(file: &Path) -> Kill {
        let child = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::from(fs::File::open(file).unwrap()))
            .spawn()
            .unwrap();
        Kill(child)
    }

    fn find(path: &Path, pid: u32) -> Option<Locker> {
        let found = who_uses(&[path.to_path_buf()]).unwrap();
        found.lockers.into_iter().find(|l| l.pid == pid)
    }

    #[test]
    fn finds_a_file_by_any_of_its_names() {
        let dir = Scratch::new("names");
        let file = dir.at("a.txt");
        let child = holder(&file);
        let pid = child.0.id();
        let l = find(&file, pid).expect("held");
        assert!(l.started > 0 && l.can_end() && l.can_close(), "{l:?}");
        assert!(!l.windowed);
        // The folder it is in, but not the one beside it.
        assert!(find(&dir.0, pid).is_some());
        assert!(find(&dir.at("sub"), pid).is_none());
        // A hard link, and a link: the same file.
        fs::hard_link(&file, dir.at("sub/hard")).unwrap();
        std::os::unix::fs::symlink(&file, dir.at("soft")).unwrap();
        assert!(find(&dir.at("sub/hard"), pid).is_some());
        assert!(find(&dir.at("soft"), pid).is_some());
        // Renamed since it was opened.
        fs::rename(&file, dir.at("new.txt")).unwrap();
        assert!(find(&dir.at("new.txt"), pid).is_some());
        // Another file under the old name is not the one held.
        fs::write(&file, b"other").unwrap();
        assert!(find(&file, pid).is_none());
        // Gone, though still held: nothing in the folder is in use.
        fs::remove_file(dir.at("new.txt")).unwrap();
        fs::remove_file(dir.at("sub/hard")).unwrap();
        assert!(find(&dir.0, pid).is_none());
        assert!(find(&dir.at("new.txt"), pid).is_none());
    }

    #[test]
    fn finds_odd_names() {
        let dir = Scratch::new("odd");
        for name in [&b"b\xff\xfe d"[..], b"line\nbreak", b"x (deleted)"] {
            let file = dir.0.join(OsStr::from_bytes(name));
            fs::write(&file, b"x").unwrap();
            let child = holder(&file);
            assert!(find(&file, child.0.id()).is_some(), "{file:?}");
            assert!(find(&dir.0, child.0.id()).is_some(), "{file:?}");
        }
    }

    #[test]
    fn finds_a_current_folder() {
        let dir = Scratch::new("cwd");
        let child = Command::new("sleep")
            .arg("60")
            .current_dir(dir.at("sub"))
            .spawn();
        let child = Kill(child.unwrap());
        assert!(find(&dir.at("sub"), child.0.id()).is_some());
        assert!(find(&dir.0, child.0.id()).is_some());
        assert!(find(&dir.at("a.txt"), child.0.id()).is_none());
    }

    /// Mapped and then closed: only `maps` tells. Tried on the folder the
    /// tests run in too, which may be on btrfs.
    #[test]
    fn finds_mapped_files() {
        let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let dir = Scratch::new("maps");
        let one = dir.at("line\nbreak");
        fs::write(&one, b"mapped").unwrap();
        for (file, folder) in [
            (one, dir.0.clone()),
            (here.join("Cargo.toml"), here.join("../fs-engine")),
        ] {
            let open = fs::File::open(&file).unwrap();
            // SAFETY: a new private mapping of a live file, never read.
            let map = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    1,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    open.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(map, libc::MAP_FAILED);
            drop(open);
            let us = std::process::id();
            assert!(find(&file, us).is_some(), "{file:?}");
            assert!(find(&folder, us).is_some(), "{folder:?}");
            // SAFETY: the mapping made above, used by nothing.
            unsafe { libc::munmap(map, 1) };
        }
    }

    #[test]
    fn our_own_files_count_and_our_folders_do_not() {
        let dir = Scratch::new("own");
        let us = std::process::id();
        let folder = fs::File::open(dir.at("sub")).unwrap();
        assert!(find(&dir.at("sub"), us).is_none());
        let file = fs::File::open(dir.at("a.txt")).unwrap();
        let l = find(&dir.at("a.txt"), us).expect("held");
        assert!(!l.can_end() && !l.can_close());
        assert!(close(&l).is_err() && end(&l).is_err());
        drop((folder, file));
        assert!(find(&dir.at("a.txt"), us).is_none());
    }

    #[test]
    fn close_asks_and_end_ends() {
        use std::os::unix::process::ExitStatusExt;
        let dir = Scratch::new("close");
        let file = dir.at("a.txt");
        let mut child = holder(&file);
        let l = find(&file, child.0.id()).expect("held");
        // The id names another process now: neither is done.
        let mut other = l.clone();
        other.started += 1;
        for refused in [close(&other).map(|_| ()), end(&other)] {
            assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::NotFound);
        }
        assert!(child.0.try_wait().unwrap().is_none());
        assert_eq!(close(&l).unwrap(), 1);
        assert_eq!(child.0.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert!(close(&l).is_err(), "gone");
        assert!(find(&file, l.pid).is_none());

        let mut child = holder(&file);
        let l = find(&file, child.0.id()).expect("held");
        end(&l).unwrap();
        // Ended but not collected: it holds nothing.
        assert!(find(&file, l.pid).is_none());
        assert!(end(&l).is_err());
        assert_eq!(child.0.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn the_first_process_is_never_signalled() {
        let mut l = Locker {
            pid: 1,
            started: stat_of(1).unwrap().started,
            name: "init".into(),
            service: None,
            kind: LockerKind::Other,
            windowed: false,
            exe: None,
        };
        // Only opened, so nothing is sent if the check were missing.
        assert!(Process::open(&l).is_err());
        l.pid = 0;
        assert!(Process::open(&l).is_err());
        l.pid = u32::MAX - 1;
        assert!(Process::open(&l).is_err());
    }

    #[test]
    fn says_when_programs_could_not_be_looked_into() {
        let dir = Scratch::new("unseen");
        let found = who_uses(&[dir.at("a.txt")]).unwrap();
        assert!(found.lockers.is_empty(), "{found:?}");
        assert_eq!(found.checked, 1);
        let first = fs::read_dir("/proc/1/fd").is_err();
        assert!(found.unseen || !first, "{found:?}");
        // One that is not there is used by nobody.
        assert!(who_uses(&[dir.at("no")]).unwrap().lockers.is_empty());
    }

    #[test]
    fn progress_is_told_and_a_stop_is_heard() {
        let dir = Scratch::new("progress");
        let mut seen = Vec::new();
        who_uses_with(std::slice::from_ref(&dir.0), &mut |done, total| {
            seen.push((done, total));
            ControlFlow::Continue(())
        })
        .unwrap();
        let total = seen[0].1;
        assert_eq!(seen.first(), Some(&(0, total)));
        assert_eq!(seen.last(), Some(&(total, total)));
        let stopped = who_uses_with(std::slice::from_ref(&dir.0), &mut |_, _| {
            ControlFlow::Break(())
        });
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn stat_lines_are_read() {
        let line = |flags: u64| {
            format!(
                "42 (a) b (c) S 1 42 42 34816 42 {flags} 0 0 0 0 0 0 0 0 20 0 1 0 98765 1 2 3\n"
            )
        };
        let s = parse_stat(line(4_194_304).as_bytes()).unwrap();
        assert_eq!(s.comm, "a) b (c");
        assert_eq!((s.started, s.tty), (98_765, true));
        assert!(!s.kernel && !s.ended);
        assert!(parse_stat(line(0x0020_8040).as_bytes()).unwrap().kernel);
        for bad in [&b""[..], b"42", b"42 (a", b"42 )a(", b"42 (a) S 1"] {
            assert_eq!(parse_stat(bad), None);
        }
    }

    #[test]
    fn maps_lines_are_read() {
        let file = b"7f1c-7f1d r-xp 00001000 00:21 1234       /usr/lib/a b.so";
        assert_eq!(mapped_file(file), Some((1234, &b"/usr/lib/a b.so"[..])));
        for none in [
            &b"7f1c-7f1d rw-p 00000000 00:00 0 "[..],
            b"7f1c-7f1d rw-p 00000000 00:00 0      [heap]",
            b"7f1c-7f1d rw-p 00000000 00:00 0      [anon:/x]",
            b"",
        ] {
            assert_eq!(mapped_file(none), None);
        }
        assert_eq!(unescaped(b"/a\\012b\\012"), Some("/a\nb\n".into()));
        assert_eq!(unescaped(b"/a\\01"), None);
    }

    #[test]
    fn units_say_what_a_program_is() {
        assert_eq!(service_of("cups.service"), Some("cups"));
        assert_eq!(service_of("app-org.gnome.Ptyxis@1.service"), None);
        assert_eq!(service_of("app-gnome-x-12.scope"), None);
        let flatpak = "app-flatpak-org.gimp.GIMP-4312.scope";
        assert_eq!(flatpak_of(flatpak), Some("org.gimp.GIMP"));
        assert_eq!(flatpak_of("app-gnome-org.gimp.GIMP-4312.scope"), None);
        assert!(runs_scripts("python3.14") && runs_scripts("sh"));
        assert!(!runs_scripts("shotwell") && !runs_scripts("node"));
    }
}
