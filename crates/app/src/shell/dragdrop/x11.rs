//! Drags to and from other programs on X11 (the XDND protocol, version 5).
//!
//! winit takes files there and answers their source, but does not say where
//! they are or were dropped, and has no drag source. A thread with an X
//! connection of its own does the rest; winit's events stay winit's.
//!
//! - **In:** winit's events tell that files are over the window, or dropped.
//!   The thread reads the list winit was sent (winit's own paths follow
//!   links, so a move would take what they lead to) and looks where the
//!   pointer is.
//!   winit answers "yes" to every drag of files, wherever it is: a drop that
//!   does nothing here looks accepted to its source. It never says "move",
//!   so the source keeps its files and Crowbar moves them.
//! - **Out:** winit has the pointer while the button is held, so the thread
//!   looks where the pointer is some 60 times a second, for as long as the
//!   drag lasts, and tells the window under it. Over the app's own window it
//!   needs no messages.
//! - The other program copies or moves files dropped on it; Crowbar never
//!   deletes them itself.
//! - A window running as root has no part in either: its drags stay in it.

use super::{clear, files_in, lock, Flight, Judge, Load, MAX_LIST};
use crate::shell::clipboard::desktop::uri_list;
use crate::shell::dragdrop::{Allowed, Dropped, Keys, Zone};
use crossbeam_channel::{Receiver, Sender};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use std::cell::Cell;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, KeyButMask,
    PropMode, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
    CLIENT_MESSAGE_EVENT, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        XdndAware,
        XdndProxy,
        XdndSelection,
        XdndActionList,
        XdndActionCopy,
        XdndActionMove,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        _NET_ACTIVE_WINDOW,
        _NET_STARTUP_INFO_BEGIN,
        _NET_STARTUP_INFO,
        TARGETS,
        UriList: b"text/uri-list",
    }
}

const VERSION: u32 = 5;
/// How often the pointer is looked at during a drag of ours.
const FRAME: Duration = Duration::from_millis(16);
/// How long another program may take to answer where a drag of ours is.
const ANSWER_TIME: Duration = Duration::from_millis(500);

enum Command {
    Drag(Arc<Load>, Arc<Flight>),
    Cancel,
    /// Another program's files came over the window, left it, or were
    /// dropped on it.
    Over,
    Left,
    Dropped,
    /// The window comes to the front, for a start with this id.
    Raise(Option<Vec<u8>>),
    /// The start with this id is over: its window is there.
    Started(Vec<u8>),
    Quit,
}

/// The app's end of the thread; dropping it ends the thread.
pub struct Desktop {
    commands: Sender<Command>,
    wake: Arc<UnixStream>,
    /// Files were over the window when last heard.
    over: Cell<bool>,
}

impl Desktop {
    /// Starts the thread for the app's `window`.
    pub fn start(
        window: Window,
        zone: Arc<Mutex<Zone>>,
        drops: Sender<Dropped>,
        ctx: egui::Context,
    ) -> io::Result<Desktop> {
        let (wake, woken) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        woken.set_nonblocking(true)?;
        let wake = Arc::new(wake);
        let (commands, asked) = crossbeam_channel::unbounded();
        let app = App {
            window,
            zone,
            drops,
            ctx,
            wake: Arc::clone(&wake),
        };
        std::thread::Builder::new()
            .name("crowbar-dragdrop".into())
            .spawn(move || {
                // An error ends it: drags then stay inside the app.
                let _ = run(app, &asked, &woken);
            })?;
        Ok(Desktop {
            commands,
            wake,
            over: Cell::new(false),
        })
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
        nudge(&self.wake);
    }

    pub fn raiser(&self) -> impl Fn(Option<&std::ffi::OsStr>) + Send + 'static {
        let (commands, wake) = (self.commands.clone(), Arc::clone(&self.wake));
        move |id| {
            let id = id.map(|id| id.as_bytes().to_vec());
            let _ = commands.send(Command::Raise(id));
            nudge(&wake);
        }
    }

    /// The window is there: the start the desktop knows as `id` is over.
    pub fn started(&self, id: &std::ffi::OsStr) {
        self.send(Command::Started(id.as_bytes().to_vec()));
    }

    /// Hands a drag of `load` to the thread; `flight` tells how it goes.
    pub fn drag(&self, load: &Arc<Load>, flight: &Arc<Flight>) {
        self.send(Command::Drag(Arc::clone(load), Arc::clone(flight)));
    }

    /// Ends our drag without a drop.
    pub fn cancel(&self) {
        self.send(Command::Cancel);
    }

    /// What winit says each frame: files are over the window, or were just
    /// dropped on it.
    pub fn files(&self, over: bool, dropped: bool) {
        let was = self.over.replace(over);
        if dropped {
            self.send(Command::Dropped);
        } else if over != was {
            self.send(if over { Command::Over } else { Command::Left });
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // Not waited for: it may be waiting for the X server, and uses
        // nothing of the window's but its number.
        self.send(Command::Quit);
    }
}

/// Wakes the thread; a full pipe means it is being woken already.
fn nudge(mut wake: &UnixStream) {
    let _ = wake.write(&[1]);
}

/// What the thread knows of the app.
struct App {
    window: Window,
    zone: Arc<Mutex<Zone>>,
    drops: Sender<Dropped>,
    ctx: egui::Context,
    wake: Arc<UnixStream>,
}

impl App {
    fn judge(&self, load: Arc<Load>) -> Judge {
        let wake = Arc::clone(&self.wake);
        Judge::new(load, move || nudge(&wake))
    }

    fn clear(&self) {
        clear(&mut lock(&self.zone));
        self.ctx.request_repaint();
    }

    /// Shows what a drop at `at` (pixels of the window) would do.
    fn show(&self, judge: &mut Judge, at: (i16, i16), keys: Keys) {
        let mut zone = lock(&self.zone);
        let at = points(at, zone.scale);
        let plan = judge.plan(&zone, at, keys);
        if judge.show(&mut zone, at, plan.as_ref()) {
            self.ctx.request_repaint();
        }
    }

    /// Carries out a drop at `at`.
    fn drop_at(&self, judge: &mut Judge, at: (i16, i16), keys: Keys) {
        let plan = {
            let zone = lock(&self.zone);
            judge.plan(&zone, points(at, zone.scale), keys)
        };
        if let Some(dropped) = plan.and_then(|plan| judge.dropped(plan)) {
            let _ = self.drops.send(dropped);
        }
        self.clear();
    }
}

fn points((x, y): (i16, i16), scale: f32) -> egui::Pos2 {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    egui::pos2(f32::from(x) / scale, f32::from(y) / scale)
}

/// The pointer: where it is on the root window, and what is held.
#[derive(Debug, Clone, Copy)]
struct Pointer {
    x: i16,
    y: i16,
    keys: Keys,
    down: bool,
}

/// The message that the start `id` is over (startup-notification-spec), with
/// the zero that ends it, in the parts it is sent in.
fn start_is_over(id: &[u8]) -> Vec<[u8; 20]> {
    let mut text = b"remove: ID=\"".to_vec();
    for &b in id {
        if matches!(b, b'"' | b'\\') {
            text.push(b'\\');
        }
        text.push(b);
    }
    text.extend(b"\"\0");
    text.chunks(20)
        .map(|part| {
            let mut whole = [0; 20];
            whole[..part.len()].copy_from_slice(part);
            whole
        })
        .collect()
}

/// A window our drag is over that takes drags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Under {
    window: Window,
    /// Where its messages go: itself, or its `XdndProxy`.
    to: Window,
    version: u32,
}

/// A drag of our own.
struct Ours {
    judge: Judge,
    flight: Arc<Flight>,
    under: Option<Under>,
    /// Over our own window.
    home: bool,
    /// The files are on offer to other programs.
    offered: bool,
    /// It said it takes the drop.
    takes: bool,
    /// Told where the pointer is and not answered yet, since when.
    asked: Option<Instant>,
    /// Where and with which action it was last told.
    told: Option<(i16, i16, Atom)>,
}

/// Another program's files over our window.
struct Theirs {
    judge: Judge,
    /// Where on the app's window, and with which keys.
    at: Option<(i16, i16)>,
    keys: Keys,
    grip: Grip,
}

/// Whether a drag from another program is still held. winit tells of a drop a
/// frame after the button's release, and the pointer may have gone on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grip {
    /// The button was not seen held (a pen, a drag from a Wayland program):
    /// the pointer is followed until the drop.
    Unknown,
    Held,
    /// The files stay where the button was let go.
    LetGo,
}

impl Grip {
    fn next(self, down: bool) -> Grip {
        match (self, down) {
            (_, true) => Grip::Held,
            (Grip::Unknown, false) => Grip::Unknown,
            (_, false) => Grip::LetGo,
        }
    }
}

struct State {
    conn: RustConnection,
    atoms: Atoms,
    root: Window,
    /// Our window for messages and the selection.
    me: Window,
    app: App,
    /// Running as root: nothing to or from others.
    alone: bool,
    ours: Option<Ours>,
    /// What the last drag of ours carried, for a target still reading.
    given: Option<Arc<Load>>,
    theirs: Option<Theirs>,
}

type Failed = Box<dyn std::error::Error + Send + Sync>;

fn run(app: App, asked: &Receiver<Command>, woken: &UnixStream) -> Result<(), Failed> {
    let (conn, screen) = x11rb::connect(None)?;
    let atoms = Atoms::new(&conn)?.reply()?;
    let root = conn.setup().roots[screen].root;
    let me = conn.generate_id()?;
    conn.create_window(
        0,
        me,
        root,
        -10,
        -10,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().override_redirect(1),
    )?
    .check()?;
    let alone = crowbar_fs_engine::is_root();
    if alone {
        // winit's window says it takes drags: it does not.
        conn.delete_property(app.window, atoms.XdndAware)?;
    }
    let mut state = State {
        conn,
        atoms,
        root,
        me,
        app,
        alone,
        ours: None,
        given: None,
        theirs: None,
    };
    let done = state.serve(asked, woken);
    // However it ended, no drag is left hanging.
    state.cancel();
    state.app.clear();
    let _ = state.conn.flush();
    done
}

impl State {
    /// Asks the window manager to show the window, minimized or not. As a
    /// pager does (2): the user opened a folder, in another program.
    fn raise(&mut self) -> Result<(), Failed> {
        let event = ClientMessageEvent::new(
            32,
            self.app.window,
            self.atoms._NET_ACTIVE_WINDOW,
            [2, CURRENT_TIME, 0, 0, 0],
        );
        let to = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.conn.send_event(false, self.root, to, event)?;
        Ok(())
    }

    /// Tells the desktop that a start is over, so the pointer stops showing it.
    fn end_start(&mut self, id: &[u8]) -> Result<(), Failed> {
        let mut kind = self.atoms._NET_STARTUP_INFO_BEGIN;
        for part in start_is_over(id) {
            let event = ClientMessageEvent::new(8, self.me, kind, part);
            self.conn
                .send_event(false, self.root, EventMask::PROPERTY_CHANGE, event)?;
            kind = self.atoms._NET_STARTUP_INFO;
        }
        Ok(())
    }

    fn serve(&mut self, asked: &Receiver<Command>, woken: &UnixStream) -> Result<(), Failed> {
        loop {
            for command in asked.try_iter() {
                match command {
                    Command::Drag(load, flight) => self.start(load, flight)?,
                    Command::Cancel => self.cancel(),
                    Command::Over => self.over()?,
                    Command::Left => {
                        self.theirs = None;
                        self.app.clear();
                    }
                    Command::Dropped => self.dropped()?,
                    Command::Raise(id) => {
                        self.raise()?;
                        if let Some(id) = id {
                            self.end_start(&id)?;
                        }
                    }
                    Command::Started(id) => self.end_start(&id)?,
                    Command::Quit => return Ok(()),
                }
            }
            self.follow()?;
            self.watch()?;
            // Last, so that no event is left in the queue while we wait.
            while let Some(event) = self.conn.poll_for_event()? {
                self.event(event)?;
            }
            self.conn.flush()?;
            let mut fds = [
                PollFd::new(self.conn.stream(), PollFlags::IN),
                PollFd::new(woken, PollFlags::IN),
            ];
            let busy = self.ours.is_some() || self.theirs.is_some();
            let wait = busy.then(|| Timespec {
                tv_sec: 0,
                tv_nsec: i64::from(FRAME.subsec_nanos()),
            });
            match poll(&mut fds, wait.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            if !fds[1].revents().is_empty() {
                let mut bytes = [0; 64];
                let mut woken = woken;
                while woken.read(&mut bytes).is_ok_and(|n| n == bytes.len()) {}
            }
        }
    }

    fn pointer(&self) -> Result<Pointer, Failed> {
        let p = self.conn.query_pointer(self.root)?.reply()?;
        Ok(Pointer {
            x: p.root_x,
            y: p.root_y,
            keys: Keys {
                ctrl: p.mask.contains(KeyButMask::CONTROL),
                shift: p.mask.contains(KeyButMask::SHIFT),
            },
            down: p.mask.contains(KeyButMask::BUTTON1),
        })
    }

    /// A point of the root window as one of the app's window.
    fn in_app(&self, x: i16, y: i16) -> Option<(i16, i16)> {
        let at = self
            .conn
            .translate_coordinates(self.root, self.app.window, x, y)
            .ok()?
            .reply()
            .ok()?;
        Some((at.dst_x, at.dst_y))
    }

    /// The first value of a window's property. A window may be gone.
    fn property(&self, window: Window, name: Atom, kind: AtomEnum) -> Option<u32> {
        self.values(window, name, kind)?.first().copied()
    }

    fn values(&self, window: Window, name: Atom, kind: AtomEnum) -> Option<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, window, name, kind, 0, 256)
            .ok()?
            .reply()
            .ok()?;
        let values = reply.value32()?.collect();
        Some(values)
    }

    /// Sends one of the protocol's messages about `window` to `to`.
    fn tell(&self, to: Window, window: Window, kind: Atom, data: [u32; 5]) {
        let event = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window,
            type_: kind,
            data: data.into(),
        };
        // A window that is gone has nothing to be told.
        let _ = self.conn.send_event(false, to, EventMask::NO_EVENT, event);
    }

    fn start(&mut self, load: Arc<Load>, flight: Arc<Flight>) -> Result<(), Failed> {
        self.cancel();
        if !self.pointer()?.down {
            // Let go already: the app sees that too, and ends the drag.
            return Ok(());
        }
        if !self.alone {
            let mut actions = Vec::new();
            if load.allowed.copy {
                actions.push(self.atoms.XdndActionCopy);
            }
            if load.allowed.moving {
                actions.push(self.atoms.XdndActionMove);
            }
            let list = self.atoms.XdndActionList;
            self.conn.change_property32(
                PropMode::REPLACE,
                self.me,
                list,
                AtomEnum::ATOM,
                &actions,
            )?;
            self.given = Some(Arc::clone(&load));
        }
        flight.leave_app();
        self.ours = Some(Ours {
            judge: self.app.judge(load),
            flight,
            under: None,
            home: false,
            offered: false,
            takes: false,
            asked: None,
            told: None,
        });
        Ok(())
    }

    /// Ends our drag without a drop.
    fn cancel(&mut self) {
        if let Some(ours) = self.ours.take() {
            if let Some(under) = ours.under {
                self.leave(under);
            }
            self.app.clear();
            ours.flight.land();
            self.app.ctx.request_repaint();
        }
    }

    fn leave(&self, under: Under) {
        let leave = self.atoms.XdndLeave;
        self.tell(under.to, under.window, leave, [self.me, 0, 0, 0, 0]);
    }

    /// The window at a point of the root window that takes drags; ours too.
    fn under(&self, x: i16, y: i16) -> Option<Under> {
        let mut window = self.root;
        // Deeper than windows are nested, so that this ends.
        for _ in 0..32 {
            let at = self.conn.translate_coordinates(self.root, window, x, y);
            window = at.ok()?.reply().ok()?.child;
            if window == NONE {
                return None;
            }
            if window == self.app.window {
                return Some(Under {
                    window,
                    to: window,
                    version: VERSION,
                });
            }
            if self.alone {
                continue;
            }
            // A proxy names itself as its own, or it is a leftover.
            let proxy = |w| self.property(w, self.atoms.XdndProxy, AtomEnum::WINDOW);
            let to = proxy(window)
                .filter(|&p| proxy(p) == Some(p))
                .unwrap_or(window);
            let version = self.property(to, self.atoms.XdndAware, AtomEnum::ATOM);
            // Version 3 is the oldest one still met.
            if let Some(version) = version.filter(|&v| v >= 3) {
                return Some(Under {
                    window,
                    to,
                    version: version.min(VERSION),
                });
            }
        }
        None
    }

    /// Our drag: goes where the pointer is, and is dropped with the button.
    fn follow(&mut self) -> Result<(), Failed> {
        let Some(mut ours) = self.ours.take() else {
            return Ok(());
        };
        let pointer = match self.pointer() {
            Ok(pointer) => pointer,
            Err(e) => {
                self.ours = Some(ours);
                return Err(e);
            }
        };
        let (x, y) = (pointer.x, pointer.y);
        // Where it was let go is where it was last: the button is up.
        let under = if pointer.down {
            self.under(x, y)
        } else {
            ours.under
                .or_else(|| self.under(x, y).filter(|_| ours.home))
        };
        let home = under.is_some_and(|u| u.window == self.app.window);
        let away = under.filter(|_| !home);
        // Not before the drag leaves our window: KWin runs a drag of its own
        // beside any that offers files from an X window on Wayland.
        if !home && !ours.offered && !self.alone && pointer.down {
            ours.offered = true;
            self.conn
                .set_selection_owner(self.me, self.atoms.XdndSelection, CURRENT_TIME)?;
        }
        if away != ours.under {
            if let Some(old) = ours.under {
                self.leave(old);
            }
            (ours.takes, ours.asked, ours.told) = (false, None, None);
            if let Some(new) = away {
                let data = [self.me, new.version << 24, self.atoms.UriList, 0, 0];
                self.tell(new.to, new.window, self.atoms.XdndEnter, data);
            }
            ours.under = away;
        }
        if ours.home && !home {
            self.app.clear();
        }
        ours.home = home;
        let in_app = if home { self.in_app(x, y) } else { None };
        if !pointer.down {
            if let Some(at) = in_app {
                self.app.drop_at(&mut ours.judge, at, pointer.keys);
            } else if let Some(under) = away {
                if ours.takes {
                    let data = [self.me, 0, CURRENT_TIME, 0, 0];
                    self.tell(under.to, under.window, self.atoms.XdndDrop, data);
                } else {
                    self.leave(under);
                }
            }
            self.app.clear();
            ours.flight.land();
            self.app.ctx.request_repaint();
            return Ok(());
        }
        if let Some(at) = in_app {
            self.app.show(&mut ours.judge, at, pointer.keys);
        } else if let Some(under) = away {
            let action = self.suggest(&ours.judge.load, pointer.keys);
            let now = (x, y, action);
            // One question at a time, but not for ever.
            let free = ours.asked.is_none_or(|at| at.elapsed() >= ANSWER_TIME);
            if free && ours.told != Some(now) {
                let at = u32::from(x as u16) << 16 | u32::from(y as u16);
                let data = [self.me, 0, at, CURRENT_TIME, action];
                self.tell(under.to, under.window, self.atoms.XdndPosition, data);
                ours.asked = Some(Instant::now());
                ours.told = Some(now);
            }
        }
        self.ours = Some(ours);
        Ok(())
    }

    /// The action another program is asked for: what the keys say, or a
    /// copy (file managers then go by the list of all we allow).
    fn suggest(&self, load: &Load, keys: Keys) -> Atom {
        if load.allowed.moving && (keys.shift && !keys.ctrl || !load.allowed.copy) {
            self.atoms.XdndActionMove
        } else {
            self.atoms.XdndActionCopy
        }
    }

    fn event(&mut self, event: Event) -> Result<(), Failed> {
        match event {
            Event::ClientMessage(m) if m.format == 32 => self.message(m.type_, m.data.as_data32()),
            Event::SelectionRequest(request) => self.hand_out(&request)?,
            _ => {}
        }
        Ok(())
    }

    fn message(&mut self, kind: Atom, data: [u32; 5]) {
        if kind == self.atoms.XdndStatus {
            if let Some(ours) = &mut self.ours {
                if ours.under.is_some_and(|u| u.window == data[0]) {
                    ours.takes = data[1] & 1 != 0;
                    ours.asked = None;
                }
            }
        }
    }

    /// Another program's files came over the window.
    fn over(&mut self) -> Result<(), Failed> {
        if self.alone || self.theirs.is_some() {
            return Ok(());
        }
        let selection = self.atoms.XdndSelection;
        let source = self.conn.get_selection_owner(selection)?.reply()?.owner;
        // Ours come back too, by way of KWin's drag beside them.
        if source == self.me || self.ours.is_some() {
            return Ok(());
        }
        // winit asked the source for the list, had it put here, and leaves
        // it. In units of four bytes; a longer list is refused.
        let most = (MAX_LIST / 4) as u32;
        let list = self
            .conn
            .get_property(
                false,
                self.app.window,
                selection,
                self.atoms.UriList,
                0,
                most,
            )?
            .reply()?;
        let whole = list.type_ == self.atoms.UriList && list.bytes_after == 0;
        let Some(files) = whole.then(|| files_in(&list.value)).flatten() else {
            return Ok(());
        };
        let actions = self.values(source, self.atoms.XdndActionList, AtomEnum::ATOM);
        let load = Load::new(files, self.allowed(actions.as_deref()));
        self.theirs = Some(Theirs {
            judge: self.app.judge(Arc::new(load)),
            at: None,
            keys: Keys::default(),
            grip: Grip::Unknown,
        });
        Ok(())
    }

    /// What a source allows by its list. One without a list only ever asks
    /// for one thing, which winit does not tell: a copy is always safe.
    fn allowed(&self, list: Option<&[Atom]>) -> Allowed {
        let moving = list.is_some_and(|l| l.contains(&self.atoms.XdndActionMove));
        let copy = list.is_none_or(|l| l.contains(&self.atoms.XdndActionCopy));
        Allowed {
            copy: copy || !moving,
            moving,
        }
    }

    /// Follows the pointer with another program's files.
    fn watch(&mut self) -> Result<(), Failed> {
        let Some(mut theirs) = self.theirs.take() else {
            return Ok(());
        };
        let pointer = self.pointer()?;
        theirs.grip = theirs.grip.next(pointer.down);
        if theirs.grip != Grip::LetGo {
            theirs.at = self.in_app(pointer.x, pointer.y);
            theirs.keys = pointer.keys;
        }
        if let Some(at) = theirs.at {
            self.app.show(&mut theirs.judge, at, theirs.keys);
        }
        self.theirs = Some(theirs);
        Ok(())
    }

    fn dropped(&mut self) -> Result<(), Failed> {
        if self.theirs.is_none() {
            // Dropped in the frame it came: nothing was said of it yet.
            self.over()?;
            self.watch()?;
        }
        if let Some(mut theirs) = self.theirs.take() {
            if let Some(at) = theirs.at {
                self.app.drop_at(&mut theirs.judge, at, theirs.keys);
            }
            self.app.clear();
        }
        Ok(())
    }

    /// Another program asks for the files we drag.
    fn hand_out(&self, request: &SelectionRequestEvent) -> Result<(), Failed> {
        let atoms = &self.atoms;
        // Old programs leave the property to us.
        let property = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        let to = request.requestor;
        let mut given = NONE;
        if request.selection == atoms.XdndSelection {
            if request.target == atoms.TARGETS {
                let types = [atoms.TARGETS, atoms.UriList];
                self.conn.change_property32(
                    PropMode::REPLACE,
                    to,
                    property,
                    AtomEnum::ATOM,
                    &types,
                )?;
                given = property;
            } else if let (true, Some(load)) = (request.target == atoms.UriList, &self.given) {
                let text = uri_list(&load.paths);
                // With room for the request's own fields.
                if text.len() + 64 <= self.conn.maximum_request_bytes() {
                    self.conn.change_property8(
                        PropMode::REPLACE,
                        to,
                        property,
                        atoms.UriList,
                        text.as_bytes(),
                    )?;
                    given = property;
                }
            }
        }
        let answer = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: to,
            selection: request.selection,
            target: request.target,
            property: given,
        };
        self.conn
            .send_event(false, to, EventMask::NO_EVENT, answer)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_stays_where_the_button_was_let_go() {
        let after = |downs: &[bool]| downs.iter().fold(Grip::Unknown, |g, &d| g.next(d));
        assert_eq!(after(&[false, false]), Grip::Unknown, "followed");
        assert_eq!(after(&[true, true]), Grip::Held);
        assert_eq!(after(&[true, false, false]), Grip::LetGo);
        assert_eq!(after(&[true, false, true]), Grip::Held, "taken up again");
    }

    #[test]
    fn the_end_of_a_start_is_sent_in_parts_of_20_bytes() {
        let whole = |id: &str| start_is_over(id.as_bytes()).concat();
        assert_eq!(whole("a"), *b"remove: ID=\"a\"\0\0\0\0\0\0");
        let long = whole(r#"kwin "x\_TIME123456"#);
        assert_eq!(long.len(), 40);
        let end = long.iter().position(|&b| b == 0).unwrap();
        assert_eq!(&long[..end], br#"remove: ID="kwin \"x\\_TIME123456""#);
        // The zero gets a part of its own if the others are full.
        assert_eq!(start_is_over(b"1234567").len(), 2);
    }
}
