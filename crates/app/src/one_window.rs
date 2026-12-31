//! One window for many folders: a second Crowbar hands its folder to the
//! one already running, which opens it as a tab and comes to the front.
//!
//! - The first window owns a door: a named pipe on Windows (the index
//!   helper's kind, for this user only, one a session), a socket in
//!   `$XDG_RUNTIME_DIR` elsewhere, one a display. When it closes, another
//!   window that is open takes the door over.
//! - A Crowbar started on a folder, or on nothing, knocks before it opens a
//!   window. Let in, it ends; refused, or with no answer in time, it opens a
//!   window as before.
//! - The owner reads `one-window` in settings.txt for each knock, so the
//!   switch works from every window.
//! - Root and administrator windows have no part in it: a folder opened by
//!   the user must not land in one, nor the other way round.
//!
//! A knock is `crowbar-window 1`, a line end, then two fields, each a length
//! (u32, little endian) and its bytes: the folder (empty: none was given)
//! and the desktop's leave to come to the front (Linux; may be empty). With
//! items to select it is `crowbar-window 2`, and a third field has their
//! names, a separator between them; a Crowbar from before that refuses it,
//! and the new one opens a window. The answer is one byte, `y` or `n`.
//!
//! Everything here runs off the UI thread, but for the knock itself: that is
//! before there is a window.

use crate::session::Session;
use crossbeam_channel::{Receiver, Sender};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const HEADER: &[u8; 17] = b"crowbar-window 1\n";
/// With items to select.
const HEADER_SELECT: &[u8; 17] = b"crowbar-window 2\n";
/// The longest field: a Windows path is at most 32,767 UTF-16 units.
const MAX_FIELD: u32 = 128 * 1024;
/// How long one side waits for the other.
const PATIENCE: Duration = Duration::from_secs(1);
/// How often a window without the door looks whether it is free.
const LOOK_AGAIN: Duration = Duration::from_secs(5);

/// What a second Crowbar was started with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Knock {
    /// None: started without a folder.
    pub folder: Option<PathBuf>,
    /// Names in it to select.
    pub select: Vec<OsString>,
    /// The desktop's leave to come to the front ([`take_leave`]).
    pub token: Option<OsString>,
}

/// Something for the window to do.
#[derive(Debug, PartialEq)]
pub enum Ask {
    /// Open this folder in a tab, and select these names in it.
    Open(PathBuf, Vec<OsString>),
    /// Started without a folder: the tabs kept from the last run, for a
    /// window that has not opened them (none: they could not be read).
    Tabs(Option<Session>),
}

/// What the owner looks up for a knock.
pub struct Rules {
    /// Whether folders open as tabs here (settings.txt).
    pub wanted: Box<dyn Fn() -> bool + Send>,
    /// The tabs kept from the last run; none if they could not be read.
    pub tabs: Box<dyn Fn() -> Option<Session> + Send>,
}

impl Rules {
    /// From the files the app keeps.
    pub fn kept() -> Rules {
        const READ: Duration = Duration::from_millis(300);
        Rules {
            wanted: Box::new(|| {
                crate::settings::default_file()
                    .and_then(|f| crate::settings::SettingsLoad::spawn(f).take(READ).ok()?)
                    .unwrap_or_default()
                    .one_window
            }),
            tabs: Box::new(|| {
                let kept = match crate::session::default_file() {
                    Some(f) => crate::session::SessionLoad::spawn(f).take(READ).ok()?,
                    None => None,
                };
                Some(kept.unwrap_or_default())
            }),
        }
    }
}

/// Brings the window to the front, given the desktop's leave.
pub type Raise = Box<dyn Fn(Option<&OsStr>) + Send>;

/// The window's end: what other Crowbars were started with. Once dropped,
/// they are refused.
pub struct Listener {
    asks: Receiver<Ask>,
    raise: Arc<Mutex<Option<Raise>>>,
}

impl Listener {
    /// From now on `raise` runs for each knock, on the listener's thread: a
    /// hidden window may draw no frames, so it cannot wait for one.
    pub fn attach(&self, raise: Raise) {
        *self.raise.lock().unwrap_or_else(PoisonError::into_inner) = Some(raise);
    }

    /// The next thing to do, if there is one.
    pub fn next(&self) -> Option<Ask> {
        self.asks.try_recv().ok()
    }
}

/// How a start went on.
pub enum Start {
    /// The running window took it: nothing left to do here.
    HandedOver,
    /// Open a window; it listens from now on, or once the door is free.
    Open(Listener),
}

/// Hands `knock` to the running window (none: a window of its own is
/// wanted), or gets ready to be that window.
pub fn start(knock: Option<&Knock>, place: imp::Place, rules: Rules) -> Start {
    let mut door = None;
    // Several started at once: one gets the door, the others find it taken
    // on their second look.
    for _ in 0..3 {
        if let Some(knock) = knock {
            match imp::connect(&place).and_then(|mut c| send(&mut c, knock)) {
                Ok(true) => return Start::HandedOver,
                Ok(false) => break,
                // Nobody there, or no answer.
                Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
                Err(_) => {}
            }
        }
        door = imp::claim(&place).ok();
        if door.is_some() || knock.is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (send, asks) = crossbeam_channel::unbounded();
    let raise = Arc::new(Mutex::new(None));
    let listener = Listener {
        asks,
        raise: Arc::clone(&raise),
    };
    // Without the thread, folders open windows of their own.
    let _ = std::thread::Builder::new()
        .name("crowbar-one-window".into())
        .spawn(move || listen(door, &place, &rules, &send, &raise));
    Start::Open(listener)
}

fn listen(
    mut door: Option<imp::Door>,
    place: &imp::Place,
    rules: &Rules,
    asks: &Sender<Ask>,
    raise: &Mutex<Option<Raise>>,
) {
    loop {
        // Failed: another window has it.
        if let Ok(door) = door.take().map_or_else(|| imp::claim(place), Ok) {
            while let Ok(mut conn) = door.accept() {
                let _ = answer(&mut conn, rules, asks, raise);
            }
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}

/// Reads one knock, passes it on and answers it.
fn answer(
    conn: &mut (impl Read + Write),
    rules: &Rules,
    asks: &Sender<Ask>,
    raise: &Mutex<Option<Raise>>,
) -> io::Result<()> {
    let knock = read_knock(conn)?;
    let taken = (rules.wanted)()
        && asks
            .send(match knock.folder {
                Some(folder) => Ask::Open(folder, knock.select),
                None => Ask::Tabs((rules.tabs)()),
            })
            // Failed: the window is closing.
            .is_ok();
    if taken {
        // Before the answer: Windows lets us come to the front while the
        // program the user started still runs.
        if let Some(raise) = &*raise.lock().unwrap_or_else(PoisonError::into_inner) {
            raise(knock.token.as_deref());
        }
    }
    conn.write_all(if taken { b"y" } else { b"n" })?;
    // Until the other end has read it: closing a pipe drops what it holds.
    let _ = conn.read(&mut [0]);
    Ok(())
}

/// Sends a knock; whether it was let in.
fn send(conn: &mut (impl Read + Write), knock: &Knock) -> io::Result<bool> {
    let folder = knock.folder.as_deref().map(|f| f.as_os_str());
    let mut fields = vec![folder, knock.token.as_deref()];
    // No name has a separator in it.
    let select: PathBuf = knock.select.iter().collect();
    let mut out = HEADER.to_vec();
    if !knock.select.is_empty() {
        out = HEADER_SELECT.to_vec();
        fields.push(Some(select.as_os_str()));
    }
    for field in fields {
        let bytes = imp::to_bytes(field.unwrap_or_default());
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        if len > MAX_FIELD {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        out.extend(len.to_le_bytes());
        out.extend(bytes);
    }
    conn.write_all(&out)?;
    let mut said = [0];
    conn.read_exact(&mut said)?;
    Ok(said == *b"y")
}

fn read_knock(conn: &mut impl Read) -> io::Result<Knock> {
    let bad = || io::Error::from(io::ErrorKind::InvalidData);
    let mut header = [0; HEADER.len()];
    conn.read_exact(&mut header)?;
    let selects = header == *HEADER_SELECT;
    if !selects && header != *HEADER {
        return Err(bad());
    }
    let mut field = || -> io::Result<Option<OsString>> {
        let mut len = [0; 4];
        conn.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len);
        if len > MAX_FIELD {
            return Err(bad());
        }
        let mut bytes = vec![0; len as usize];
        conn.read_exact(&mut bytes)?;
        Ok(Some(imp::from_bytes(bytes).ok_or_else(bad)?).filter(|f| !f.is_empty()))
    };
    let folder = field()?.map(PathBuf::from);
    let token = field()?;
    let select = match selects {
        true => field()?.unwrap_or_default(),
        false => OsString::new(),
    };
    let select = Path::new(&select)
        .components()
        .map(|c| match c {
            Component::Normal(name) => Ok(name.to_owned()),
            _ => Err(bad()),
        })
        .collect::<io::Result<_>>()?;
    // The sender made it absolute; ours is another working directory.
    if folder.as_ref().is_some_and(|f| !f.is_absolute()) {
        return Err(bad());
    }
    Ok(Knock {
        folder,
        select,
        token,
    })
}

/// Where the door is, for this user, session and display; none where there
/// is no place for it.
pub fn place() -> Option<imp::Place> {
    imp::place()
}

/// The desktop's leave to come to the front, given to a program the user
/// starts: Wayland's activation token, or X11's id of the start. Taken out of
/// the environment, as it is not for the programs opened from here. Call it
/// before any thread starts: the environment is not safe to change later.
#[cfg(target_os = "linux")]
pub fn take_leave() -> Option<OsString> {
    let names = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"];
    let given = names.map(|name| {
        let value = std::env::var_os(name).filter(|v| !v.is_empty());
        std::env::remove_var(name);
        value
    });
    given.into_iter().flatten().next()
}

/// Lets the running window come to the front. Windows grants that only to
/// the program the user started, which passes it on.
pub fn let_others_in_front() {
    #[cfg(windows)]
    imp::let_others_in_front();
}

/// Restores the window if it is minimized, and puts it in front.
#[cfg(windows)]
pub use imp::to_front;

#[cfg(unix)]
mod imp {
    use super::PATIENCE;
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;

    /// The socket's path; the lock is beside it.
    #[derive(Debug, Clone)]
    pub struct Place(pub PathBuf);

    pub fn place() -> Option<Place> {
        // Only this user can look into it.
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
        if !dir.is_absolute() {
            return None;
        }
        let display = ["WAYLAND_DISPLAY", "DISPLAY"]
            .into_iter()
            .find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()))?;
        let display: String = display
            .as_bytes()
            .iter()
            .map(|&b| match b {
                b if b.is_ascii_alphanumeric() => char::from(b),
                _ => '-',
            })
            .collect();
        Some(Place(dir.join(format!("crowbar-explorer-{display}.sock"))))
    }

    pub struct Door {
        socket: UnixListener,
        /// Locked for as long as the socket is ours; the system lets go of
        /// it however we end.
        _lock: std::fs::File,
    }

    // Before the window opens, or on the listener's thread.
    #[allow(clippy::disallowed_methods)]
    pub fn claim(place: &Place) -> io::Result<Door> {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(place.0.with_extension("lock"))?;
        lock.try_lock()?;
        // One left by a window that is gone.
        match std::fs::remove_file(&place.0) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        Ok(Door {
            socket: UnixListener::bind(&place.0)?,
            _lock: lock,
        })
    }

    fn patient(stream: UnixStream) -> io::Result<UnixStream> {
        stream.set_read_timeout(Some(PATIENCE))?;
        stream.set_write_timeout(Some(PATIENCE))?;
        Ok(stream)
    }

    impl Door {
        pub fn accept(&self) -> io::Result<UnixStream> {
            patient(self.socket.accept()?.0)
        }
    }

    /// A socket, whose timeouts say `TimedOut` as Windows' do.
    pub struct Conn(UnixStream);

    fn late(e: io::Error) -> io::Error {
        match e.kind() {
            io::ErrorKind::WouldBlock => io::ErrorKind::TimedOut.into(),
            _ => e,
        }
    }

    impl io::Read for Conn {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf).map_err(late)
        }
    }

    impl io::Write for Conn {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf).map_err(late)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    pub fn connect(place: &Place) -> io::Result<Conn> {
        patient(UnixStream::connect(&place.0)?).map(Conn)
    }

    pub fn to_bytes(s: &OsStr) -> Vec<u8> {
        s.as_bytes().to_vec()
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Option<OsString> {
        Some(OsString::from_vec(bytes))
    }
}

#[cfg(windows)]
mod imp {
    use super::PATIENCE;
    use crossbeam_channel::{RecvTimeoutError, Sender};
    use crowbar_index::pipe::{self, Pipe, Server};
    use std::ffi::{OsStr, OsString};
    use std::io::{self, Read, Write};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::sync::Arc;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, IsIconic, SetForegroundWindow, ShowWindowAsync, ASFW_ANY,
        SW_RESTORE,
    };

    /// The pipe's name, and the user it is for.
    #[derive(Debug, Clone)]
    pub struct Place {
        pub name: String,
        pub user: String,
    }

    pub fn place() -> Option<Place> {
        let user = pipe::current_user_sid().ok()?;
        let mut session = 0;
        // SAFETY: writes the session's number to a live local.
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.ok()?;
        // A window in another session (Remote Desktop) cannot be seen here.
        let name = format!(r"\\.\pipe\crowbar-window-{user}-{session}");
        Some(Place { name, user })
    }

    pub struct Door(Server);

    pub fn claim(place: &Place) -> io::Result<Door> {
        Server::new(&place.name, &place.user).map(Door)
    }

    impl Door {
        pub fn accept(&self) -> io::Result<Conn> {
            match self.0.accept()? {
                Some(pipe) => Conn::new(pipe),
                None => Err(io::ErrorKind::Interrupted.into()),
            }
        }
    }

    /// A pipe that is cut off after `PATIENCE`.
    pub struct Conn {
        pipe: Arc<Pipe>,
        /// Dropped with the connection, which ends the watch.
        _done: Sender<()>,
    }

    impl Conn {
        fn new(pipe: Pipe) -> io::Result<Conn> {
            let pipe = Arc::new(pipe);
            let watched = Arc::clone(&pipe);
            let (done, ended) = crossbeam_channel::bounded::<()>(0);
            std::thread::Builder::new()
                .name("crowbar-one-window-watch".into())
                .spawn(move || {
                    if ended.recv_timeout(PATIENCE) == Err(RecvTimeoutError::Timeout) {
                        watched.cancel();
                    }
                })?;
            Ok(Conn { pipe, _done: done })
        }
    }

    /// Cut off by the watch.
    fn late(e: io::Error) -> io::Error {
        const ABORTED: i32 = 995;
        match e.raw_os_error() {
            Some(ABORTED) => io::ErrorKind::TimedOut.into(),
            _ => e,
        }
    }

    impl Read for Conn {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            (&*self.pipe).read(buf).map_err(late)
        }
    }

    impl Write for Conn {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            (&*self.pipe).write(buf).map_err(late)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn connect(place: &Place) -> io::Result<Conn> {
        Conn::new(pipe::connect(&place.name, PATIENCE)?)
    }

    pub fn to_bytes(s: &OsStr) -> Vec<u8> {
        s.encode_wide().flat_map(u16::to_le_bytes).collect()
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Option<OsString> {
        let (units, rest) = bytes.as_chunks::<2>();
        let wide: Vec<u16> = units.iter().map(|&b| u16::from_le_bytes(b)).collect();
        rest.is_empty().then(|| OsString::from_wide(&wide))
    }

    pub fn let_others_in_front() {
        // SAFETY: no pointers; fails harmlessly if we may not ourselves.
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    }

    pub fn to_front(hwnd: isize) {
        let hwnd = HWND(hwnd as *mut _);
        // SAFETY: a window handle is only a number to these calls: one that
        // is gone makes them fail. Async: a window that hangs is not waited
        // for.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn somewhere(name: &str) -> imp::Place {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("crowbar-one-window-test-{}-{n}-{name}", std::process::id());
        #[cfg(unix)]
        return imp::Place(std::env::temp_dir().join(format!("{name}.sock")));
        #[cfg(windows)]
        return imp::Place {
            name: format!(r"\\.\pipe\{name}"),
            user: crowbar_index::pipe::current_user_sid().unwrap(),
        };
    }

    #[cfg(unix)]
    fn tidy(place: &imp::Place) {
        #[allow(clippy::disallowed_methods)]
        for file in [place.0.clone(), place.0.with_extension("lock")] {
            let _ = std::fs::remove_file(file);
        }
    }
    #[cfg(windows)]
    fn tidy(_: &imp::Place) {}

    fn rules(wanted: bool) -> Rules {
        Rules {
            wanted: Box::new(move || wanted),
            tabs: Box::new(|| Some(Session::default())),
        }
    }

    fn at(folder: &str) -> Knock {
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        Knock {
            folder: Some(PathBuf::from(root).join(folder)),
            select: Vec::new(),
            token: Some("leave-1".into()),
        }
    }

    fn open(start: Start) -> Listener {
        match start {
            Start::Open(listener) => listener,
            Start::HandedOver => panic!("handed over with nobody there"),
        }
    }

    fn handed(start: Start) -> bool {
        matches!(start, Start::HandedOver)
    }

    fn wait(listener: &Listener) -> Ask {
        listener.asks.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn a_second_start_hands_its_folder_over() {
        let place = somewhere("second");
        let first = open(start(Some(&at("a")), place.clone(), rules(true)));
        // Before the window is there: kept until it is.
        assert!(handed(start(Some(&at("b c")), place.clone(), rules(true))));
        assert_eq!(wait(&first), Ask::Open(at("b c").folder.unwrap(), vec![]));
        let (told, raised) = crossbeam_channel::unbounded();
        first.attach(Box::new(move |token| {
            let _ = told.send(token.map(OsStr::to_owned));
        }));
        let nothing = Knock::default();
        assert!(handed(start(Some(&nothing), place.clone(), rules(true))));
        assert_eq!(wait(&first), Ask::Tabs(Some(Session::default())));
        assert_eq!(raised.try_recv(), Ok(None));
        assert!(handed(start(Some(&at("ž")), place.clone(), rules(true))));
        assert_eq!(wait(&first), Ask::Open(at("ž").folder.unwrap(), vec![]));
        assert_eq!(raised.try_recv(), Ok(Some("leave-1".into())));
        let show = Knock {
            select: vec!["a b.zip".into(), "ž".into()],
            ..at("x")
        };
        assert!(handed(start(Some(&show), place.clone(), rules(true))));
        assert_eq!(
            wait(&first),
            Ask::Open(at("x").folder.unwrap(), show.select.clone())
        );
        tidy(&place);
    }

    #[test]
    fn switched_off_or_closing_or_on_its_own_opens_a_window() {
        let place = somewhere("off");
        let first = open(start(None, place.clone(), rules(false)));
        let raised = Arc::new(AtomicBool::new(false));
        let was = Arc::clone(&raised);
        first.attach(Box::new(move |_| was.store(true, Ordering::Relaxed)));
        open(start(Some(&at("a")), place.clone(), rules(true)));
        assert_eq!(first.next(), None);
        assert!(!raised.load(Ordering::Relaxed));
        tidy(&place);

        let place = somewhere("closing");
        drop(open(start(None, place.clone(), rules(true))));
        open(start(Some(&at("a")), place.clone(), rules(true)));
        tidy(&place);

        let place = somewhere("own");
        let first = open(start(None, place.clone(), rules(true)));
        open(start(None, place.clone(), rules(true)));
        assert_eq!(first.next(), None);
        tidy(&place);
    }

    #[test]
    fn many_at_once_make_one_window() {
        let place = somewhere("many");
        let all: Vec<_> = (0..8)
            .map(|i| {
                let place = place.clone();
                std::thread::spawn(move || start(Some(&at(&i.to_string())), place, rules(true)))
            })
            .collect();
        let mut windows: Vec<Listener> = all
            .into_iter()
            .filter_map(|t| match t.join().unwrap() {
                Start::Open(listener) => Some(listener),
                Start::HandedOver => None,
            })
            .collect();
        assert_eq!(windows.len(), 1);
        let first = windows.remove(0);
        for _ in 0..7 {
            wait(&first);
        }
        assert_eq!(first.next(), None);
        tidy(&place);
    }

    #[test]
    fn the_door_is_free_once_its_owner_is_gone() {
        let place = somewhere("free");
        let first = imp::claim(&place).unwrap();
        assert!(imp::claim(&place).is_err());
        drop(first);
        // On Linux the socket is still lying there.
        assert!(imp::connect(&place).is_err());
        assert!(imp::claim(&place).is_ok());
        tidy(&place);
    }

    #[test]
    fn an_owner_that_never_answers_is_not_waited_for() {
        let place = somewhere("deaf");
        let _deaf = imp::claim(&place).unwrap();
        let began = std::time::Instant::now();
        // On Windows nobody even accepts; the pipe still opens.
        open(start(Some(&at("a")), place.clone(), rules(true)));
        assert!(began.elapsed() < PATIENCE * 3);
        tidy(&place);
    }

    #[test]
    fn knocks_that_are_not_ours_are_refused() {
        /// Reads what was sent, and keeps what is written.
        struct Talk(io::Cursor<Vec<u8>>, Vec<u8>);
        impl Read for Talk {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl Write for Talk {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.1.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut talk = Talk(io::Cursor::new(b"y".to_vec()), Vec::new());
        assert!(send(&mut talk, &at("x")).unwrap());
        let sent = talk.1;
        assert_eq!(read_knock(&mut &sent[..]).unwrap(), at("x"));
        for cut in 0..sent.len() {
            assert!(read_knock(&mut &sent[..cut]).is_err(), "{cut} bytes");
        }
        let mut other = sent.clone();
        other[15] = b'3';
        assert!(read_knock(&mut &other[..]).is_err());
        // Names to select are names, not ways out of the folder.
        for (names, good) in [("a", true), ("..", false), ("/etc", false)] {
            let mut talk = Talk(io::Cursor::new(b"y".to_vec()), Vec::new());
            let knock = Knock {
                select: vec![names.into()],
                ..at("x")
            };
            send(&mut talk, &knock).unwrap();
            let read = read_knock(&mut &talk.1[..]);
            assert_eq!(read.ok(), good.then_some(knock), "{names}");
        }
        let mut long = HEADER.to_vec();
        long.extend(u32::MAX.to_le_bytes());
        assert!(read_knock(&mut &long[..]).is_err());
        // A folder of another working directory.
        let mut talk = Talk(io::Cursor::new(b"y".to_vec()), Vec::new());
        let relative = Knock {
            folder: Some("x".into()),
            ..Knock::default()
        };
        send(&mut talk, &relative).unwrap();
        assert!(read_knock(&mut &talk.1[..]).is_err());
    }
}
