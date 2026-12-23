//! Drags to and from other programs on Wayland (`wl_data_device`).
//!
//! winit has no drag source and no drop target there, so a thread of our own
//! talks to the compositor over winit's connection: libwayland gives each
//! event queue its own events, so nothing of winit's is taken or held up.
//! The thread waits for the compositor, the app and the pipes at once, and
//! never waits for the UI.
//!
//! - **Out:** the button press the thread saw starts the drag, with the
//!   files as `text/uri-list`. The program they are dropped on copies or
//!   moves them; Crowbar never deletes them itself.
//! - **In:** the files' names are read through a pipe, with limits on time
//!   and size. Where a drop goes and what it does follow the rules and zone
//!   the rest of the app uses; the compositor turns Ctrl and Shift into
//!   copy and move.
//! - A drag of our own over our own window comes back in the same way. It
//!   is known by a type only this run of the app offers.
//! - A window running as root offers that type alone, with nothing behind
//!   it, so no other program takes the drag; and it takes none from others.

use super::{clear, files_in, lock, Flight, Judge, Load, Stage, MAX_LIST};
use crate::shell::clipboard::desktop::{uri_list, URI_LIST};
use crate::shell::dragdrop::{Allowed, Dropped, Kind, Zone};
use crossbeam_channel::{Receiver, Sender};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_token_v1::{
    self, XdgActivationTokenV1,
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

/// How long another program may take to say which files it drags.
const READ_TIME: Duration = Duration::from_secs(2);
/// How long another program may take to read which files we drag.
const WRITE_TIME: Duration = Duration::from_secs(10);
/// How often the compositor is told again what we take (see `State::decide`).
const TELL_AGAIN: Duration = Duration::from_millis(50);
/// The left button, from linux/input-event-codes.h.
const BTN_LEFT: u32 = 0x110;

enum Command {
    Drag(Arc<Load>, Arc<Flight>),
    Cancel,
    /// The window comes to the front, with this token.
    Raise(Option<String>),
    Quit,
}

/// The app's end of the thread; dropping it ends the thread.
pub struct Desktop {
    commands: Sender<Command>,
    wake: Arc<UnixStream>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Desktop {
    /// Starts the thread for the window with this surface.
    ///
    /// # Safety
    /// `display` and `surface` are the window's live `wl_display` and
    /// `wl_surface`, and outlive the `Desktop` returned.
    pub unsafe fn start(
        display: *mut std::ffi::c_void,
        surface: *mut std::ffi::c_void,
        zone: Arc<Mutex<Zone>>,
        drops: Sender<Dropped>,
        ctx: egui::Context,
    ) -> io::Result<Desktop> {
        // SAFETY: the caller's display, valid until after the thread has
        // ended (see `Drop`), so past the last use of this connection.
        let backend =
            unsafe { wayland_client::backend::Backend::from_foreign_display(display.cast()) };
        let conn = Connection::from_backend(backend);
        // SAFETY: the caller's surface, valid for as long.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) };
        let surface = id
            .and_then(|id| WlSurface::from_id(&conn, id))
            .map_err(io::Error::other)?;
        let (wake, woken) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        woken.set_nonblocking(true)?;
        let wake = Arc::new(wake);
        let (commands, asked) = crossbeam_channel::unbounded();
        let window = Window {
            surface,
            zone,
            drops,
            ctx,
            wake: Arc::clone(&wake),
        };
        let thread = std::thread::Builder::new()
            .name("crowbar-dragdrop".into())
            .spawn(move || run(&conn, window, &asked, &woken))?;
        Ok(Desktop {
            commands,
            wake,
            thread: Some(thread),
        })
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
        nudge(&self.wake);
    }

    /// Hands a drag of `load` to the desktop; `flight` tells how it goes.
    pub fn drag(&self, load: &Arc<Load>, flight: &Arc<Flight>) {
        self.send(Command::Drag(Arc::clone(load), Arc::clone(flight)));
    }

    pub fn raiser(&self) -> impl Fn(Option<&std::ffi::OsStr>) + Send + 'static {
        let (commands, wake) = (self.commands.clone(), Arc::clone(&self.wake));
        move |token| {
            let token = token.and_then(|t| t.to_str()).map(str::to_owned);
            let _ = commands.send(Command::Raise(token));
            nudge(&wake);
        }
    }

    /// Ends our drag without a drop.
    pub fn cancel(&self) {
        self.send(Command::Cancel);
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Wakes the thread; a full pipe means it is being woken already.
fn nudge(mut wake: &UnixStream) {
    let _ = wake.write(&[1]);
}

/// What the thread knows of the app's window.
struct Window {
    surface: WlSurface,
    zone: Arc<Mutex<Zone>>,
    drops: Sender<Dropped>,
    ctx: egui::Context,
    wake: Arc<UnixStream>,
}

impl Window {
    fn judge(&self, load: Arc<Load>) -> Judge {
        let wake = Arc::clone(&self.wake);
        Judge::new(load, move || nudge(&wake))
    }

    fn clear(&self) {
        clear(&mut lock(&self.zone));
        self.ctx.request_repaint();
    }

    fn drop_files(&self, dropped: Option<Dropped>) {
        if let Some(dropped) = dropped {
            let _ = self.drops.send(dropped);
        }
        self.ctx.request_repaint();
    }
}

/// The thread. Any error ends it: drags then stay inside the app.
fn run(conn: &Connection, window: Window, asked: &Receiver<Command>, woken: &UnixStream) {
    let Ok((globals, mut queue)) = registry_queue_init::<State>(conn) else {
        return;
    };
    let qh = queue.handle();
    let Ok(manager) = globals.bind::<WlDataDeviceManager, _, _>(&qh, 1..=3, ()) else {
        return;
    };
    let activation = globals.bind::<XdgActivationV1, _, _>(&qh, 1..=1, ()).ok();
    let mut state = State {
        manager,
        activation,
        window,
        tag: tag(),
        root: crowbar_fs_engine::is_root(),
        seats: Vec::new(),
        ours: None,
        over: None,
        landed: Vec::new(),
    };
    globals.contents().with_list(|list| {
        for global in list.iter().filter(|g| g.interface == "wl_seat") {
            state.add_seat(globals.registry(), &qh, global.name, global.version);
        }
    });
    loop {
        if queue.dispatch_pending(&mut state).is_err() {
            break;
        }
        let mut quit = false;
        for command in asked.try_iter() {
            match command {
                Command::Drag(load, flight) => state.start(&qh, load, flight),
                Command::Cancel => state.cancel(),
                Command::Raise(token) => state.raise(&qh, token),
                Command::Quit => quit = true,
            }
        }
        state.read();
        state.decide();
        // A full socket is flushed next time round.
        let _ = conn.flush();
        if quit {
            break;
        }
        // Events are there already: handle them first.
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let (readable, told) = {
            let connection = guard.connection_fd();
            let mut fds = vec![
                PollFd::new(&connection, PollFlags::IN),
                PollFd::new(woken, PollFlags::IN),
            ];
            let pipes = state.pipes();
            fds.extend(pipes.iter().map(|r| PollFd::new(&r.pipe, PollFlags::IN)));
            let again = state.over.as_ref().map(|o| o.told_at + TELL_AGAIN);
            let until = pipes.iter().map(|r| r.until).chain(again).min();
            let wait = until.map(|at| timespec(at.saturating_duration_since(Instant::now())));
            match poll(&mut fds, wait.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(_) => break,
            }
            (!fds[0].revents().is_empty(), !fds[1].revents().is_empty())
        };
        // Read or let go at once: winit's thread may be waiting for it.
        if readable {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        } else {
            drop(guard);
        }
        if told {
            let mut bytes = [0; 64];
            let mut woken = woken;
            while woken.read(&mut bytes).is_ok_and(|n| n == bytes.len()) {}
        }
    }
    state.finish();
    let _ = conn.flush();
}

/// A type no other run of the app offers (the process number alone may come
/// up twice, in containers).
fn tag() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.unwrap_or_default().as_nanos();
    format!(
        "application/x-crowbar-explorer-{}-{now}",
        std::process::id()
    )
}

fn timespec(wait: Duration) -> Timespec {
    Timespec {
        tv_sec: wait.as_secs().min(3600) as i64,
        tv_nsec: i64::from(wait.subsec_nanos()),
    }
}

/// A seat: a pointer and what is dragged with it.
struct Seat {
    name: u32,
    seat: WlSeat,
    pointer: Option<WlPointer>,
    device: WlDataDevice,
    /// The serial of the left button's press, while it is held.
    press: Option<u32>,
}

/// A drag of our own.
struct Ours {
    load: Arc<Load>,
    flight: Arc<Flight>,
    source: WlDataSource,
}

/// The names of dragged files, on their way through a pipe.
struct Reading {
    pipe: std::fs::File,
    bytes: Vec<u8>,
    until: Instant,
}

impl Reading {
    /// Reads what there is: the files once it is all there, `Some(None)`
    /// when there are none to be had.
    fn step(&mut self) -> Option<Option<Vec<PathBuf>>> {
        let mut buf = [0; 16 * 1024];
        loop {
            match self.pipe.read(&mut buf) {
                Ok(0) => return Some(files_in(&self.bytes)),
                Ok(n) if self.bytes.len() + n > MAX_LIST => return Some(None),
                Ok(n) => self.bytes.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return Some(None),
            }
            // A sender that never pauses is held to the time as well.
            if Instant::now() >= self.until {
                break;
            }
        }
        (Instant::now() >= self.until).then_some(None)
    }
}

/// The drag over our window.
struct Over {
    serial: u32,
    offer: WlDataOffer,
    /// The type we take it as.
    mime: String,
    at: egui::Pos2,
    /// None while the files are not known (or are none of ours to take).
    judge: Option<Judge>,
    reading: Option<Reading>,
    /// What the compositor was last told we take: copy, move, and which
    /// first.
    told: Option<(DndAction, DndAction)>,
    /// When, and what the compositor had picked then.
    told_at: Instant,
    heard: Option<DndAction>,
}

/// A drop whose files are still being read.
struct Landed {
    offer: WlDataOffer,
    into: PathBuf,
    kind: Kind,
    allowed: Allowed,
    reading: Reading,
}

/// What an offer said of itself.
#[derive(Default)]
struct Offered {
    types: Vec<String>,
    source: Option<DndAction>,
    /// What the compositor picked, from what both sides do and the keys.
    action: Option<DndAction>,
}

type Offer = Mutex<Offered>;

/// `f` on what `offer` said.
fn of<R>(offer: &WlDataOffer, f: impl FnOnce(&mut Offered) -> R) -> Option<R> {
    let said = offer.data::<Offer>()?;
    Some(f(&mut said.lock().unwrap_or_else(PoisonError::into_inner)))
}

/// What the compositor picked for `offer`; a copy where it cannot say.
fn picked(offer: &WlDataOffer) -> Option<Kind> {
    if offer.version() < 3 {
        return Some(Kind::Copy);
    }
    match of(offer, |o| o.action).flatten() {
        Some(DndAction::Copy) => Some(Kind::Copy),
        Some(DndAction::Move) => Some(Kind::Move),
        _ => None,
    }
}

struct State {
    manager: WlDataDeviceManager,
    /// Brings the window to the front, where the compositor has it.
    activation: Option<XdgActivationV1>,
    window: Window,
    /// The type that marks our own drags.
    tag: String,
    root: bool,
    seats: Vec<Seat>,
    ours: Option<Ours>,
    over: Option<Over>,
    landed: Vec<Landed>,
}

impl State {
    fn add_seat(
        &mut self,
        registry: &WlRegistry,
        qh: &QueueHandle<State>,
        name: u32,
        version: u32,
    ) {
        let seat: WlSeat = registry.bind(name, version.min(5), qh, name);
        let device = self.manager.get_data_device(&seat, qh, ());
        self.seats.push(Seat {
            name,
            seat,
            pointer: None,
            device,
            press: None,
        });
    }

    fn remove_seat(&mut self, name: u32) {
        if let Some(i) = self.seats.iter().position(|s| s.name == name) {
            self.seats.remove(i).release();
        }
    }

    fn seat(&mut self, name: u32) -> Option<&mut Seat> {
        self.seats.iter_mut().find(|s| s.name == name)
    }

    /// Asks for the window to come to the front. `token` is the leave the
    /// program the user acted in got from the compositor; without one we ask
    /// for our own, which most only answer by marking the window.
    fn raise(&mut self, qh: &QueueHandle<State>, token: Option<String>) {
        let Some(activation) = &self.activation else {
            return;
        };
        match token {
            Some(token) => activation.activate(token, &self.window.surface),
            None => {
                let ask = activation.get_activation_token(qh, ());
                ask.set_app_id("crowbar-explorer".into());
                ask.commit();
            }
        }
    }

    /// Starts our drag. Without a held button to start it from, it stays
    /// inside the app.
    fn start(&mut self, qh: &QueueHandle<State>, load: Arc<Load>, flight: Arc<Flight>) {
        self.cancel();
        let held = self
            .seats
            .iter()
            .find_map(|s| Some((s.device.clone(), s.press?)));
        let Some((device, serial)) = held else {
            return;
        };
        let source = self.manager.create_data_source(qh, Arc::clone(&load));
        source.offer(self.tag.clone());
        if !self.root {
            source.offer(URI_LIST.to_owned());
        }
        if source.version() >= 3 {
            source.set_actions(actions(load.allowed));
        }
        device.start_drag(Some(&source), &self.window.surface, None, serial);
        self.ours = Some(Ours {
            load,
            flight,
            source,
        });
    }

    /// Our drag is over, dropped or not. The source stays, to hand out the
    /// names, until the compositor says it is done with.
    fn ended(&mut self) {
        if let Some(ours) = self.ours.take() {
            ours.flight.land();
            self.window.ctx.request_repaint();
        }
    }

    /// The compositor gives the pointer back after a drag, however that
    /// ended.
    fn pointer_back(&mut self) {
        let away = |ours: &Ours| ours.flight.stage() == Stage::Away;
        if self.ours.as_ref().is_some_and(away) {
            self.ended();
        }
    }

    /// Esc: destroying the source ends the drag.
    fn cancel(&mut self) {
        if let Some(source) = self.ours.as_ref().map(|o| &o.source) {
            source.destroy();
        }
        self.ended();
    }

    fn enter(&mut self, serial: u32, at: egui::Pos2, offer: WlDataOffer) {
        self.leave();
        let own = of(&offer, |o| o.types.contains(&self.tag)) == Some(true);
        let mut over = Over {
            serial,
            mime: if own {
                self.tag.clone()
            } else {
                URI_LIST.to_owned()
            },
            offer,
            at,
            judge: None,
            reading: None,
            told: None,
            told_at: Instant::now(),
            heard: None,
        };
        if own {
            if let Some(ours) = &self.ours {
                ours.flight.leave_app();
                over.judge = Some(self.window.judge(Arc::clone(&ours.load)));
            }
        } else if !self.root {
            over.reading = receive(&over.offer);
        }
        self.over = Some(over);
    }

    /// The drag left the window (or ended some other way).
    fn leave(&mut self) {
        if let Some(over) = self.over.take() {
            over.offer.destroy();
            self.window.clear();
        }
    }

    /// The button was let go over the window.
    fn dropped(&mut self) {
        let Some(mut over) = self.over.take() else {
            return;
        };
        self.window.clear();
        let offer = over.offer;
        let kind = picked(&offer);
        if let (Some(reading), Some(kind)) = (over.reading.take(), kind) {
            let into = lock(&self.window.zone).target_at(over.at).0;
            self.landed.push(Landed {
                into,
                kind,
                allowed: allowed(&offer),
                reading,
                offer,
            });
            return;
        }
        let own = self.ours.is_some() && over.judge.is_some();
        let plan = kind.and_then(|kind| {
            let zone = lock(&self.window.zone);
            over.judge.as_mut()?.plan_kind(&zone, over.at, kind)
        });
        let done = plan.is_some();
        let dropped = plan.and_then(|plan| over.judge.as_ref()?.dropped(plan));
        self.window.drop_files(dropped);
        if let (true, Some(kind)) = (done, kind) {
            settle(&offer, kind, own);
        }
        offer.destroy();
    }

    /// Reads more of the names that are on their way.
    fn read(&mut self) {
        if let Some(over) = &mut self.over {
            if let Some(files) = over.reading.as_mut().and_then(Reading::step) {
                over.reading = None;
                if let Some(files) = files {
                    let load = Arc::new(Load::new(files, allowed(&over.offer)));
                    over.judge = Some(self.window.judge(load));
                }
            }
        }
        let mut i = 0;
        while i < self.landed.len() {
            let Some(files) = self.landed[i].reading.step() else {
                i += 1;
                continue;
            };
            let landed = self.landed.remove(i);
            if let Some(files) = files {
                let load = Arc::new(Load::new(files, landed.allowed));
                let dropped = self
                    .window
                    .judge(load)
                    .dropped_into(landed.into, landed.kind);
                if dropped.is_some() {
                    settle(&landed.offer, landed.kind, false);
                }
                self.window.drop_files(dropped);
            }
            landed.offer.destroy();
        }
    }

    /// Tells the compositor what we would do with the drag where it is, and
    /// the user what it picked.
    fn decide(&mut self) {
        let Some(mut over) = self.over.take() else {
            return;
        };
        let offer = &over.offer;
        let mut zone = lock(&self.window.zone);
        let takes = match &mut over.judge {
            Some(judge) => judge.takes(&zone, over.at),
            // Still reading: a copy, so a quick drop is not lost.
            None if over.reading.is_some() => Some((allowed(offer), Kind::Copy)),
            None => None,
        };
        let nothing = (DndAction::empty(), DndAction::empty());
        let told = takes.map_or(nothing, |(all, first)| (actions(all), action(first)));
        // The clipboard code egui brings has a `wl_data_device` too, which
        // gets the same drag and never answers. When Ctrl or Shift goes down
        // KWin asks every one, and if that one is asked last it takes
        // "nothing" for the answer and later cancels the drop. So: told
        // again when it picks something else, and every moment besides (not
        // whenever it speaks: it does so each time it is told).
        let heard = of(offer, |o| o.action).flatten();
        let again = over.heard != heard || over.told_at.elapsed() >= TELL_AGAIN;
        if over.told != Some(told) || again {
            over.told = Some(told);
            over.told_at = Instant::now();
            over.heard = heard;
            offer.accept(over.serial, takes.is_some().then(|| over.mime.clone()));
            if offer.version() >= 3 {
                if takes.is_some() {
                    let (mask, first) = detour(told, heard);
                    offer.set_actions(mask, first);
                }
                offer.set_actions(told.0, told.1);
            }
        }
        if let Some(judge) = &mut over.judge {
            let kind = takes.and(picked(offer));
            let plan = kind.and_then(|kind| judge.plan_kind(&zone, over.at, kind));
            if judge.show(&mut zone, over.at, plan.as_ref()) {
                self.window.ctx.request_repaint();
            }
        }
        drop(zone);
        self.over = Some(over);
    }

    /// The pipes being read.
    fn pipes(&self) -> Vec<&Reading> {
        let over = self.over.iter().filter_map(|o| o.reading.as_ref());
        over.chain(self.landed.iter().map(|l| &l.reading)).collect()
    }

    /// The window is closing.
    fn finish(&mut self) {
        self.cancel();
        self.leave();
        for landed in self.landed.drain(..) {
            landed.offer.destroy();
        }
        for seat in self.seats.drain(..) {
            seat.release();
        }
    }
}

impl Seat {
    fn release(self) {
        if self.device.version() >= 2 {
            self.device.release();
        }
        if let Some(pointer) = self.pointer {
            release_pointer(&pointer);
        }
        if self.seat.version() >= 5 {
            self.seat.release();
        }
    }
}

fn release_pointer(pointer: &WlPointer) {
    if pointer.version() >= 3 {
        pointer.release();
    }
}

/// What to tell the compositor just before `told`: KWin does nothing when it
/// is told the same twice. Other than `told`, and with the action it picked
/// (`heard`) for its answer, so that this changes nothing to be seen.
fn detour(told: (DndAction, DndAction), heard: Option<DndAction>) -> (DndAction, DndAction) {
    let pick = heard.filter(|h| !h.is_empty()).unwrap_or(told.1);
    if told.0 == pick {
        (DndAction::Copy | DndAction::Move, pick)
    } else {
        (pick, pick)
    }
}

fn action(kind: Kind) -> DndAction {
    match kind {
        Kind::Copy => DndAction::Copy,
        Kind::Move => DndAction::Move,
    }
}

fn actions(allowed: Allowed) -> DndAction {
    let mut out = DndAction::empty();
    out.set(DndAction::Copy, allowed.copy);
    out.set(DndAction::Move, allowed.moving);
    out
}

/// What the offer's source allows; before version 3 there were only copies.
fn allowed(offer: &WlDataOffer) -> Allowed {
    let source = of(offer, |o| o.source).flatten();
    let source = source.unwrap_or(DndAction::Copy);
    Allowed {
        copy: source.contains(DndAction::Copy),
        moving: source.contains(DndAction::Move),
    }
}

/// Asks for the offer's files, if it has any.
fn receive(offer: &WlDataOffer) -> Option<Reading> {
    if !of(offer, |o| o.types.iter().any(|t| t == URI_LIST))? {
        return None;
    }
    let (ours, theirs) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).ok()?;
    // Only our end: theirs may expect to wait.
    rustix::fs::fcntl_setfl(&ours, rustix::fs::OFlags::NONBLOCK).ok()?;
    offer.receive(URI_LIST.to_owned(), theirs.as_fd());
    Some(Reading {
        pipe: ours.into(),
        bytes: Vec::new(),
        until: Instant::now() + READ_TIME,
    })
}

/// Tells the source the drop was carried out. Not for a move of another
/// program's files: we do that move, later, and "finished" with a move
/// allows the source to delete the files before we have them. The offer
/// destroyed without it reads as "nothing for you to do". (KWin says
/// "finished" even so; file managers never delete what they gave as
/// `text/uri-list`, as every one of them moves the files itself.)
fn settle(offer: &WlDataOffer, kind: Kind, own: bool) {
    if offer.version() >= 3 && (own || kind == Kind::Copy) {
        offer.finish();
    }
}

/// Writes the names of `load` for a program that asked, on a thread of its
/// own: it may be slow, or never read them.
fn hand_out(load: Arc<Load>, pipe: OwnedFd) {
    let _ = std::thread::Builder::new()
        .name("crowbar-drag-data".into())
        .spawn(move || {
            let _ = rustix::fs::fcntl_setfl(&pipe, rustix::fs::OFlags::NONBLOCK);
            let text = uri_list(&load.paths);
            let mut rest = text.as_bytes();
            let mut pipe = std::fs::File::from(pipe);
            let until = Instant::now() + WRITE_TIME;
            while !rest.is_empty() {
                match pipe.write(rest) {
                    Ok(n) => rest = &rest[n..],
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        let left = until.saturating_duration_since(Instant::now());
                        let mut fds = [PollFd::new(&pipe, PollFlags::OUT)];
                        if left.is_zero() || poll(&mut fds, Some(&timespec(left))).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_seat" => state.add_seat(registry, qh, name, version),
            wl_registry::Event::GlobalRemove { name } => state.remove_seat(name),
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, u32> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        &name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(has),
        } = event
        else {
            return;
        };
        let Some(entry) = state.seat(name) else {
            return;
        };
        if !has.contains(wl_seat::Capability::Pointer) {
            entry.press = None;
            if let Some(pointer) = entry.pointer.take() {
                release_pointer(&pointer);
            }
        } else if entry.pointer.is_none() {
            entry.pointer = Some(seat.get_pointer(qh, name));
        }
    }
}

impl Dispatch<WlPointer, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        &name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Button {
                serial,
                button: BTN_LEFT,
                state: WEnum::Value(button),
                ..
            } => {
                let down = button == wl_pointer::ButtonState::Pressed;
                if let Some(seat) = state.seat(name) {
                    seat.press = down.then_some(serial);
                }
                // The button came to us: the compositor has no drag, and the
                // app finishes its own.
                if !down {
                    if let Some(ours) = state.ours.take() {
                        ours.source.destroy();
                    }
                }
            }
            // The compositor took the pointer for the drag.
            wl_pointer::Event::Leave { .. } => {
                if let Some(seat) = state.seat(name) {
                    seat.press = None;
                }
                if let Some(ours) = &state.ours {
                    ours.flight.leave_app();
                    if state.over.is_none() {
                        state.window.clear();
                    }
                }
            }
            wl_pointer::Event::Enter { .. } => state.pointer_back(),
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Points of the surface; egui's are those over its zoom.
        let at = |x: f64, y: f64| {
            let zoom = state.window.ctx.zoom_factor();
            egui::pos2(x as f32 / zoom, y as f32 / zoom)
        };
        match event {
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                let at = at(x, y);
                match id {
                    Some(offer) if surface == state.window.surface => {
                        state.enter(serial, at, offer);
                    }
                    Some(offer) => offer.destroy(),
                    None => {}
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                let at = at(x, y);
                if let Some(over) = &mut state.over {
                    over.at = at;
                }
            }
            wl_data_device::Event::Leave => state.leave(),
            wl_data_device::Event::Drop => state.dropped(),
            // The clipboard is not our business here.
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, Offer::default()),
    ]);
}

impl Dispatch<WlDataOffer, Offer> for State {
    fn event(
        _: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &Offer,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        of(offer, |o| match event {
            // Another program's list: only so many are looked at.
            wl_data_offer::Event::Offer { mime_type } if o.types.len() < 256 => {
                o.types.push(mime_type);
            }
            wl_data_offer::Event::SourceActions {
                source_actions: WEnum::Value(actions),
            } => o.source = Some(actions),
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(action),
            } => o.action = Some(action),
            _ => {}
        });
    }
}

impl Dispatch<WlDataSource, Arc<Load>> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        load: &Arc<Load>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let current = state.ours.as_ref().is_some_and(|o| o.source == *source);
        match event {
            wl_data_source::Event::Send { mime_type, fd } if mime_type == URI_LIST => {
                hand_out(Arc::clone(load), fd);
            }
            // Dropped: the button is up, though the target may still read.
            wl_data_source::Event::DndDropPerformed if current => state.ended(),
            // The target did what it does, a move too: nothing to delete.
            wl_data_source::Event::DndFinished => {
                source.destroy();
                if current {
                    state.ended();
                }
            }
            wl_data_source::Event::Cancelled => {
                source.destroy();
                if current {
                    let away = state.ours.as_ref().map(|o| o.flight.stage());
                    if away == Some(Stage::Away) {
                        state.ended();
                    } else {
                        // Refused at the start: the app's own drag goes on.
                        state.ours = None;
                    }
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlDataDeviceManager);
delegate_noop!(State: ignore XdgActivationV1);

impl Dispatch<XdgActivationTokenV1, ()> for State {
    fn event(
        state: &mut Self,
        ask: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            ask.destroy();
            state.raise(qh, Some(token));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(until: Instant) -> (Reading, std::fs::File) {
        let (ours, theirs) = rustix::pipe::pipe().unwrap();
        rustix::fs::fcntl_setfl(&ours, rustix::fs::OFlags::NONBLOCK).unwrap();
        let reading = Reading {
            pipe: ours.into(),
            bytes: Vec::new(),
            until,
        };
        (reading, theirs.into())
    }

    #[test]
    fn a_file_list_arrives_in_pieces() {
        let (mut reading, mut source) = reading(Instant::now() + Duration::from_secs(60));
        assert_eq!(reading.step(), None);
        source.write_all(b"file:///home/me/a").unwrap();
        assert_eq!(reading.step(), None);
        source.write_all(b".txt\r\n").unwrap();
        drop(source);
        let files = vec![PathBuf::from("/home/me/a.txt")];
        assert_eq!(reading.step(), Some(Some(files)));
    }

    #[test]
    fn a_source_that_never_answers_or_never_stops_is_given_up() {
        let (mut late, _source) = reading(Instant::now());
        assert_eq!(late.step(), Some(None));

        let (mut endless, mut source) = reading(Instant::now() + Duration::from_secs(60));
        let writer = std::thread::spawn(move || {
            let line = b"file:///x\r\n".repeat(1000);
            while source.write_all(&line).is_ok() {}
        });
        let answer = loop {
            if let Some(answer) = endless.step() {
                break answer;
            }
        };
        assert_eq!(answer, None);
        assert!(endless.bytes.len() <= MAX_LIST);
        drop(endless);
        writer.join().unwrap();
    }

    #[test]
    fn the_detour_differs_and_keeps_the_pick() {
        let (copy, moving) = (DndAction::Copy, DndAction::Move);
        let both = copy | moving;
        for told in [(both, copy), (both, moving), (copy, copy), (moving, moving)] {
            for heard in [None, Some(DndAction::empty()), Some(told.1)] {
                let (mask, first) = detour(told, heard);
                assert_ne!(mask, told.0);
                assert_eq!(first, told.1);
                assert!(mask.contains(first));
            }
        }
        // Ctrl is held: a copy was picked, though we would rather move.
        assert_eq!(detour((both, moving), Some(copy)), (copy, copy));
    }

    #[test]
    fn a_program_that_asks_gets_every_name() {
        let both = Allowed {
            copy: true,
            moving: true,
        };
        // More than a pipe holds at once.
        let paths: Vec<_> = (0..9000)
            .map(|i| format!("/home/me/{i}.txt").into())
            .collect();
        let (ours, theirs) = rustix::pipe::pipe().unwrap();
        hand_out(Arc::new(Load::new(paths.clone(), both)), theirs);
        let mut text = Vec::new();
        std::fs::File::from(ours).read_to_end(&mut text).unwrap();
        assert_eq!(files_in(&text), Some(paths));
    }
}
