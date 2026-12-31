//! Crowbar as the desktop's file manager on Linux ("Open folders in
//! Crowbar"). Two things make a program that, and the switch sets both:
//!
//! - The default program for `inode/directory`, which opens folders.
//! - `org.freedesktop.FileManager1` on the session bus, which browsers and
//!   others call for "Show in folder". The bus starts the program named in a
//!   service file when it is called. Dolphin and GNOME Files bring such files
//!   in `/usr/share`, and which of several there wins is not defined, so the
//!   packages bring none: the switch writes one in the user's own data
//!   folder, which comes before those.
//!
//! The service (`crowbar --file-manager`) opens no window itself. It starts
//! `crowbar --select <file>` for each call, which hands the folder to the
//! open window or becomes one (one_window.rs). It then stays, waiting, until
//! the session ends: the bus may stop everything a service started once the
//! service ends, and the window is among that.
//!
//! The files are the only record, as the registry is on Windows
//! (explorer_default.rs). All of this blocks: never on the UI thread.
#![allow(clippy::disallowed_methods)] // Off the UI thread (above).

use crate::explorer_default::Status;
use crate::explorer_switch::{stale, Read};
use crossbeam_channel::{unbounded, Sender};
use crowbar_fs_engine::{apps, uri};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::Duration;
use zbus::blocking::{connection, fdo::DBusProxy, Connection};
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::names::BusName;

/// Starts the service. For the bus: not in `--help`.
pub const FLAG: &str = "--file-manager";
const NAME: &str = "org.freedesktop.FileManager1";
const PATH: &str = "/org/freedesktop/FileManager1";
/// Our own calls, beside the desktop's.
const OURS: &str = "io.github.M4vm.CrowbarExplorer";
const FOLDERS: &str = "inode/directory";
const DESKTOP_ID: &str = "crowbar-explorer.desktop";
/// The most folders one call opens.
const MOST: usize = 16;

/// What the service is to do.
#[derive(Debug, PartialEq)]
enum Ask {
    /// Start Crowbar once with each of these, and the caller's leave to come
    /// to the front.
    Open(Vec<Vec<OsString>>, String),
    /// Switched off: let another program have the name.
    LetGo,
    /// The session is over.
    Closed,
}

struct FileManager(Sender<Ask>);

#[zbus::interface(name = "org.freedesktop.FileManager1")]
impl FileManager {
    fn show_items(&self, uris: Vec<String>, startup_id: String) {
        let _ = self.0.send(Ask::Open(showing(&uris), startup_id));
    }

    fn show_folders(&self, uris: Vec<String>, startup_id: String) {
        let _ = self.0.send(Ask::Open(opening(&uris), startup_id));
    }

    /// The items are shown; their properties are a key away.
    fn show_item_properties(&self, uris: Vec<String>, startup_id: String) {
        self.show_items(uris, startup_id);
    }
}

struct Switch(Sender<Ask>);

#[zbus::interface(name = "io.github.M4vm.CrowbarExplorer")]
impl Switch {
    fn let_go(&self) {
        let _ = self.0.send(Ask::LetGo);
    }
}

/// The arguments that show `uris` selected, once for each folder they are in.
fn showing(uris: &[String]) -> Vec<Vec<OsString>> {
    let mut folders: Vec<(PathBuf, Vec<OsString>)> = Vec::new();
    for path in uris.iter().filter_map(|u| uri::path_of(u)) {
        let (folder, args) = match (path.parent(), path.file_name()) {
            (Some(folder), Some(_)) => (folder.to_path_buf(), vec!["--select".into()]),
            // The root is in no folder: it is opened.
            _ => (path.clone(), Vec::new()),
        };
        let place = folders.iter().position(|(f, _)| *f == folder);
        let place = place.unwrap_or_else(|| {
            folders.push((folder, args));
            folders.len() - 1
        });
        let args = &mut folders[place].1;
        if !args.iter().any(|a| a == path.as_os_str()) {
            args.push(path.into());
        }
    }
    folders.truncate(MOST);
    folders.into_iter().map(|(_, args)| args).collect()
}

/// The arguments that open the folders `uris`.
fn opening(uris: &[String]) -> Vec<Vec<OsString>> {
    let mut all: Vec<Vec<OsString>> = Vec::new();
    for path in uris.iter().filter_map(|u| uri::path_of(u)) {
        let args = vec![path.into_os_string()];
        if !all.contains(&args) {
            all.push(args);
        }
    }
    all.truncate(MOST);
    all
}

/// The service: answers until the session ends or it is switched off.
pub fn serve() -> anyhow::Result<()> {
    let (send, asks) = unbounded();
    let conn = connection::Builder::session()?
        .serve_at(PATH, FileManager(send.clone()))?
        .serve_at(PATH, Switch(send.clone()))?
        .build()?;
    // After the calls are there to be answered.
    let flags = RequestNameFlags::DoNotQueue.into();
    if conn.request_name_with_flags(NAME, flags)? != RequestNameReply::PrimaryOwner {
        anyhow::bail!("another file manager is running");
    }
    let watched = conn.clone();
    std::thread::Builder::new()
        .name("crowbar-bus-watch".into())
        .spawn(move || {
            watched.closed();
            let _ = send.send(Ask::Closed);
        })?;
    let mut windows: Vec<JoinHandle<()>> = Vec::new();
    for ask in asks {
        match ask {
            Ask::Open(starts, token) => {
                windows.retain(|w| !w.is_finished());
                for args in starts {
                    match open(&args, &token) {
                        Ok(window) => windows.push(window),
                        Err(e) => eprintln!("cannot open a window: {e}"),
                    }
                }
            }
            Ask::LetGo => {
                conn.release_name(NAME)?;
                break;
            }
            Ask::Closed => return Ok(()),
        }
    }
    // They may end with us (above).
    for window in windows {
        let _ = window.join();
    }
    Ok(())
}

/// Starts Crowbar with `args`; the thread ends when it does.
fn open(args: &[OsString], token: &str) -> io::Result<JoinHandle<()>> {
    let mut command = Command::new(crate::shell::program::path()?);
    command.args(args).stdin(Stdio::null());
    if !token.is_empty() {
        command.env("XDG_ACTIVATION_TOKEN", token);
    }
    let mut child = command.spawn()?;
    // Waited for, so that none is left behind as a zombie.
    std::thread::Builder::new()
        .name("crowbar-window-wait".into())
        .spawn(move || drop(child.wait()))
}

/// The user's own service file for the name.
fn service_file() -> io::Result<PathBuf> {
    let data = apps::data_dirs().into_iter().next();
    let data = data.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no data folder"))?;
    Ok(data.join("dbus-1/services").join(format!("{NAME}.service")))
}

/// What `file` says; none if it is not there.
fn read_file(file: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The service file that starts `exe`.
fn service_text(exe: &Path) -> io::Result<String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._+@:-".contains(c);
    let exe = match exe.to_str() {
        Some(exe) if exe.chars().all(plain) => exe.to_owned(),
        // The bus reads the line as a shell does, after its own escapes.
        Some(exe) if !exe.contains(['\'', '\\']) && !exe.chars().any(char::is_control) => {
            format!("'{exe}'")
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the desktop cannot start {}", exe.display()),
            ))
        }
    };
    Ok(format!("[D-BUS Service]\nName={NAME}\nExec={exe} {FLAG}\n"))
}

/// Whom a service file starts.
#[derive(Debug, PartialEq)]
enum Starts {
    /// A Crowbar, at this path.
    Crowbar(OsString),
    Other(OsString),
}

fn starts(text: &str) -> Starts {
    let exec = text.lines().find_map(|l| l.trim().strip_prefix("Exec="));
    let exec = exec.unwrap_or_default().trim();
    match exec.strip_suffix(FLAG).map(str::trim_end) {
        Some(exe) => Starts::Crowbar(exe.trim_matches('\'').into()),
        None => Starts::Other(exec.into()),
    }
}

/// Where things stand for the program at `exe`: what the service file
/// starts, and the default program for folders.
fn status(service: Option<&Starts>, default: Option<&str>, exe: &OsStr) -> Status {
    match service {
        Some(Starts::Crowbar(at)) if at != exe => Status::Elsewhere(at.clone()),
        Some(Starts::Crowbar(_)) if default == Some(DESKTOP_ID) => Status::On,
        // Another program was made the default since.
        Some(Starts::Crowbar(_)) => Status::Partial,
        _ => Status::Off,
    }
}

/// Reads where things stand, for the switch.
pub fn read() -> io::Result<Read> {
    let service = read_file(&service_file()?)?.map(|t| starts(&t));
    let default = apps::default_for(FOLDERS);
    let exe = crate::shell::program::path()?;
    let status = status(service.as_ref(), default.as_deref(), exe.as_os_str());
    Ok(Read {
        stale: stale(&status, |p| p.is_file()),
        status,
        taken_by: match service {
            Some(Starts::Other(other)) => Some(other),
            _ => None,
        },
        later: false,
    })
}

/// Turns it on for this program, or off, and reads where things stand then.
pub fn turn(on: bool) -> io::Result<Read> {
    let file = service_file()?;
    if on {
        let mut places = apps::data_dirs().into_iter();
        if !places.any(|d| d.join("applications").join(DESKTOP_ID).is_file()) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Crowbar is not in the applications menu: install it first",
            ));
        }
        let text = service_text(&crate::shell::program::path()?)?;
        write_whole(&file, &text)?;
        apps::set_default(FOLDERS, DESKTOP_ID)?;
    } else {
        if matches!(
            read_file(&file)?.map(|t| starts(&t)),
            Some(Starts::Crowbar(_))
        ) {
            std::fs::remove_file(&file)?;
        }
        apps::unset_default(FOLDERS, DESKTOP_ID)?;
    }
    // Without the bus it holds from the next login.
    let later = tell_bus().unwrap_or(true);
    Ok(Read {
        later: on && later,
        ..read()?
    })
}

/// Through a temporary file: the bus never reads half of it.
fn write_whole(file: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let new = file.with_extension(format!("crowbar-{}", std::process::id()));
    std::fs::write(&new, text)
        .and_then(|()| std::fs::rename(&new, file))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&new);
        })
}

/// Has the bus read the service files again, and a Crowbar that has the name
/// let go of it, so that the next call starts the right program. Whether
/// another program has it, and keeps it until it ends.
fn tell_bus() -> zbus::Result<bool> {
    let conn: Connection = connection::Builder::session()?
        .method_timeout(Duration::from_secs(3))
        .build()?;
    let bus = DBusProxy::new(&conn)?;
    bus.reload_config()?;
    let Ok(owner) = bus.get_name_owner(BusName::try_from(NAME)?) else {
        return Ok(false);
    };
    // Its own name: calling the shared one would start a service.
    let ours = conn.call_method(Some(&owner), PATH, Some(OURS), "LetGo", &());
    Ok(ours.is_err())
}

/// `crowbar --set-explorer` / `--unset-explorer`.
pub fn run_flag(on: bool) -> anyhow::Result<()> {
    let now = turn(on)?;
    let expected = if on { Status::On } else { Status::Off };
    if now.status != expected {
        anyhow::bail!("the settings do not match afterwards");
    }
    println!("{}", said(on, now.later));
    if on {
        println!("Undo with: crowbar-explorer --unset-explorer");
    }
    Ok(())
}

/// What turning it on or off did, in words.
pub fn said(on: bool, later: bool) -> &'static str {
    match (on, later) {
        (true, false) => {
            "Folders, and \"Show in folder\" in browsers and other programs, now open in Crowbar."
        }
        (true, true) => {
            "Folders now open in Crowbar. \"Show in folder\" does from the next login: \
             another file manager is answering it until then."
        }
        (false, _) => "Folders open in the desktop's file manager again.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(all: &[&[&str]]) -> Vec<Vec<OsString>> {
        all.iter()
            .map(|a| a.iter().map(OsString::from).collect())
            .collect()
    }

    fn uris(all: &[&str]) -> Vec<String> {
        all.iter().map(|&u| u.into()).collect()
    }

    #[test]
    fn items_are_selected_in_their_folders() {
        let given = uris(&[
            "file:///d/a%20b.zip",
            "file:///e/x",
            "https://example.org/x",
            "file:///d/%C5%BE",
            "file:///d/a%20b.zip",
            "file:///d/sub/",
            "file:///",
        ]);
        assert_eq!(
            showing(&given),
            args(&[
                &["--select", "/d/a b.zip", "/d/ž", "/d/sub/"],
                &["--select", "/e/x"],
                &["/"],
            ])
        );
        assert_eq!(
            opening(&uris(&[
                "file:///d",
                "file:///d",
                "relative",
                "file:///e%20f"
            ])),
            args(&[&["/d"], &["/e f"]])
        );
        let many: Vec<String> = (0..100).map(|i| format!("file:///{i}/x")).collect();
        assert_eq!(showing(&many).len(), MOST);
        assert_eq!(opening(&many).len(), MOST);
    }

    #[test]
    fn a_service_file_says_whom_it_starts() {
        for exe in ["/usr/bin/crowbar-explorer", "/home/a b/ž/crowbar"] {
            let text = service_text(Path::new(exe)).unwrap();
            assert_eq!(starts(&text), Starts::Crowbar(exe.into()), "{text}");
        }
        assert!(service_text(Path::new("/it's/crowbar")).is_err());
        assert!(service_text(Path::new("/a\nExec=b")).is_err());
        let dolphin = "[D-BUS Service]\nName=x\nExec=/usr/bin/dolphin --daemon\n";
        let other = Starts::Other("/usr/bin/dolphin --daemon".into());
        assert_eq!(starts(dolphin), other);
    }

    #[test]
    fn it_is_on_with_both_set() {
        let exe = OsStr::new("/usr/bin/crowbar-explorer");
        let ours = Starts::Crowbar(exe.into());
        let moved = Starts::Crowbar("/old/crowbar".into());
        let other = Starts::Other("dolphin".into());
        let folders = Some(DESKTOP_ID);
        assert_eq!(status(Some(&ours), folders, exe), Status::On);
        assert_eq!(
            status(Some(&ours), Some("org.kde.dolphin.desktop"), exe),
            Status::Partial
        );
        assert_eq!(
            status(Some(&moved), folders, exe),
            Status::Elsewhere("/old/crowbar".into())
        );
        // The default alone, as the desktop's settings make it.
        assert_eq!(status(None, folders, exe), Status::Off);
        assert_eq!(status(Some(&other), folders, exe), Status::Off);
    }
}
