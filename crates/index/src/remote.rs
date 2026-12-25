//! Both sides of a helper connection: [`serve`] runs in the helper and
//! answers [`Client`]s from the app.
//!
//! A connection starts with `Hello`. The helper checks the client's account,
//! answers with its protocol version, and closes if the versions differ.
//! After that, requests are read on one thread while searches run on another,
//! one after the other, so a `Cancel` stops the one in progress. A search
//! answers with `Hits` frames of about [`BATCH_BYTES`] each, the last marked
//! `done`, or with one `Error`; only a cancelled search sends nothing more.
//! A new search cancels none: it can come from another pane.
//!
//! The connection is a named pipe on Windows. Everything here only needs a
//! [`Link`], so that the tests also run elsewhere, over a socket.

use crate::engine::Engine;
#[cfg(windows)]
use crate::pipe::{connect, current_user_sid, pipe_name, Pipe, Server};
use crate::proto::{
    read_frame, write_frame, Request, Response, Scope, MAX_LIMIT, MAX_REQUEST, MAX_RESPONSE,
    PROTOCOL_VERSION,
};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Results per `Hits` frame, in bytes (about 2,200 typical paths).
pub const BATCH_BYTES: usize = 256 * 1024;
/// Clients at once; more are refused.
pub const MAX_CLIENTS: usize = 16;
/// How long the other end may take to say hello.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Searches of one client that may wait for their turn; more are refused.
const MAX_WAITING: usize = 64;

/// One end of a connection. A read and a write may run at the same time from
/// two threads.
pub trait Link: Send + Sync {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize>;
    fn write(&self, buf: &[u8]) -> io::Result<usize>;
    /// Ends every read and write, now and later, from any thread.
    fn cancel(&self);
}

#[cfg(windows)]
impl Link for Pipe {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        Read::read(&mut &*self, buf)
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        Write::write(&mut &*self, buf)
    }

    fn cancel(&self) {
        Pipe::cancel(self);
    }
}

/// For tests: the helper itself is Windows only.
#[cfg(unix)]
impl Link for std::os::unix::net::UnixStream {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        Read::read(&mut &*self, buf)
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        Write::write(&mut &*self, buf)
    }

    fn cancel(&self) {
        let _ = self.shutdown(std::net::Shutdown::Both);
    }
}

/// A [`Link`] to read and write frames on.
struct Stream<'a>(&'a dyn Link);

impl Read for Stream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Stream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Where clients come in.
pub trait Listener: Send + Sync {
    type Link: Link;
    /// Waits for the next client; `None` once stopped.
    fn accept(&self) -> io::Result<Option<Self::Link>>;
    /// Whether that client may ask anything. Called after its first request.
    fn check(&self, link: &Self::Link) -> io::Result<()>;
}

#[cfg(windows)]
impl Listener for Server {
    type Link = Pipe;

    fn accept(&self) -> io::Result<Option<Pipe>> {
        Server::accept(self)
    }

    fn check(&self, pipe: &Pipe) -> io::Result<()> {
        let (client, allowed) = (pipe.client_sid()?, self.allowed());
        if client != allowed {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("client {client} is not {allowed}"),
            ));
        }
        Ok(())
    }
}

/// Accepts clients on `server` until it is stopped, each on its own
/// thread, then ends their connections (waiting up to 2 s for them).
pub fn serve<L: Listener + 'static>(engine: Arc<Engine>, server: Arc<L>) -> io::Result<()> {
    // Weak, so a finished session's pipe closes and its client sees the end.
    let mut sessions: Vec<(Weak<L::Link>, JoinHandle<()>)> = Vec::new();
    while let Some(pipe) = server.accept()? {
        sessions.retain(|(_, thread)| !thread.is_finished());
        if sessions.len() >= MAX_CLIENTS {
            // Short enough never to wait for the client to read it.
            let refusal = Response::Error {
                id: 0,
                message: "too many windows are connected to the index helper".into(),
            };
            let _ = write_frame(&mut Stream(&pipe), &refusal.encode());
            continue;
        }
        let pipe = Arc::new(pipe);
        let (p, e, s) = (Arc::clone(&pipe), Arc::clone(&engine), Arc::clone(&server));
        let spawned = std::thread::Builder::new()
            .name("crowbar-client".into())
            .spawn(move || {
                let _ = session(&e, &*p, &|| s.check(&p), HELLO_TIMEOUT);
            });
        // Out of threads: drop this client, keep serving the others.
        if let Ok(thread) = spawned {
            sessions.push((Arc::downgrade(&pipe), thread));
        }
    }
    for pipe in sessions.iter().filter_map(|(p, _)| p.upgrade()) {
        pipe.cancel();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while sessions.iter().any(|(_, t)| !t.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

struct Job {
    id: u32,
    query: crate::Query,
    scope: Option<Scope>,
    limit: u32,
    cancel: Arc<AtomicBool>,
}

/// One client, from `Hello` until it leaves or the connection is cancelled.
/// `check` says whether it may ask anything; `hello` is how long it may take
/// to say so.
fn session(
    engine: &Engine,
    pipe: &dyn Link,
    check: &dyn Fn() -> io::Result<()>,
    hello: Duration,
) -> io::Result<()> {
    let first = within(pipe, hello, || read_frame(&mut Stream(pipe), MAX_REQUEST))?;
    let first = Request::decode(&first)?;
    check()?;
    let Request::Hello { version } = first else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no Hello first"));
    };
    let out = Mutex::new(());
    send(
        pipe,
        &out,
        &Response::Hello {
            version: PROTOCOL_VERSION,
        },
    )?;
    if version != PROTOCOL_VERSION {
        return Ok(());
    }
    // The searches waiting or running, by id.
    let searches: Mutex<HashMap<u32, Arc<AtomicBool>>> = Mutex::new(HashMap::new());
    let lock = || searches.lock().unwrap_or_else(PoisonError::into_inner);
    let (jobs, queue) = crossbeam_channel::unbounded::<Job>();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Should a search panic, the client must not wait for ever.
            let _close = Close(pipe);
            for job in queue {
                if !job.cancel.load(Ordering::Relaxed) {
                    run_search(engine, pipe, &out, &job);
                }
                let mut searches = lock();
                let its_own = |c: &Arc<AtomicBool>| Arc::ptr_eq(c, &job.cancel);
                if searches.get(&job.id).is_some_and(its_own) {
                    searches.remove(&job.id);
                }
            }
        });
        let result = loop {
            let request = match read_frame(&mut Stream(pipe), MAX_REQUEST)
                .and_then(|f| Request::decode(&f))
            {
                Ok(r) => r,
                Err(e) => break Err(e),
            };
            match request {
                Request::Hello { .. } => {
                    break Err(io::Error::new(io::ErrorKind::InvalidData, "a second Hello"));
                }
                Request::Status => {
                    if let Err(e) = send(pipe, &out, &Response::Status(engine.status())) {
                        break Err(e);
                    }
                }
                Request::Search {
                    id,
                    text,
                    filter,
                    scope,
                    limit,
                } => {
                    if jobs.len() >= MAX_WAITING {
                        let message = "too many searches at once".to_owned();
                        if let Err(e) = send(pipe, &out, &Response::Error { id, message }) {
                            break Err(e);
                        }
                        continue;
                    }
                    let cancel = Arc::new(AtomicBool::new(false));
                    // The same number again: the client gave the first one up.
                    if let Some(old) = lock().insert(id, Arc::clone(&cancel)) {
                        old.store(true, Ordering::Relaxed);
                    }
                    let job = Job {
                        id,
                        query: crate::Query::parse(&text).with_filter(filter),
                        scope,
                        limit,
                        cancel,
                    };
                    if jobs.send(job).is_err() {
                        break Ok(());
                    }
                }
                Request::Cancel { id } => {
                    if let Some(cancel) = lock().remove(&id) {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
                // Answered here: one pass over the folder's volume, a few ms.
                Request::Sizes { id, folder } => {
                    let response = match engine.folder_sizes(folder) {
                        Ok((total, folders)) => Response::Sizes { id, total, folders },
                        Err(message) => Response::Error { id, message },
                    };
                    if let Err(e) = send(pipe, &out, &response) {
                        break Err(e);
                    }
                }
                // Also one pass; the engine caps the limit.
                Request::Map { id, folder, limit } => {
                    let response = match engine.size_map(folder, limit as usize) {
                        Ok(items) => Response::Map { id, items },
                        Err(message) => Response::Error { id, message },
                    };
                    if let Err(e) = send(pipe, &out, &response) {
                        break Err(e);
                    }
                }
                Request::Recent { id, limit } => {
                    let items = engine.recent_changes(limit as usize);
                    if let Err(e) = send(pipe, &out, &Response::Recent { id, items }) {
                        break Err(e);
                    }
                }
            }
        };
        for cancel in lock().values() {
            cancel.store(true, Ordering::Relaxed);
        }
        drop(jobs);
        // Ends a write blocked on a client that stopped reading.
        pipe.cancel();
        result
    })
}

/// Runs `talk` on `link`, and ends the connection if that takes longer than
/// `time`.
fn within<T>(
    link: &dyn Link,
    time: Duration,
    talk: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    std::thread::scope(|scope| {
        let (done, wait) = crossbeam_channel::bounded::<()>(0);
        let timer = std::thread::Builder::new()
            .name("crowbar-hello".into())
            .spawn_scoped(scope, move || {
                let late = wait.recv_timeout(time).is_err_and(|e| e.is_timeout());
                if late {
                    link.cancel();
                }
                late
            })?;
        let result = talk();
        drop(done);
        if timer.join().unwrap_or(false) {
            let late = "the other end said nothing in time";
            return Err(io::Error::new(io::ErrorKind::TimedOut, late));
        }
        result
    })
}

/// Ends the connection when dropped.
struct Close<'a>(&'a dyn Link);

impl Drop for Close<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn run_search(engine: &Engine, pipe: &dyn Link, out: &Mutex<()>, job: &Job) {
    let limit = job.limit.min(MAX_LIMIT) as usize;
    let cancelled = || job.cancel.load(Ordering::Relaxed);
    let (total, items) = match engine.search(&job.query, job.scope, limit, &job.cancel) {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(message) => {
            let _ = send(
                pipe,
                out,
                &Response::Error {
                    id: job.id,
                    message,
                },
            );
            return;
        }
    };
    let mut batch = Vec::new();
    let mut bytes = 0;
    for item in items {
        bytes += item.wire_bytes();
        batch.push(item);
        if bytes >= BATCH_BYTES {
            if cancelled() {
                return;
            }
            let hits = Response::Hits {
                id: job.id,
                total,
                done: false,
                items: std::mem::take(&mut batch),
            };
            if send(pipe, out, &hits).is_err() {
                return;
            }
            bytes = 0;
        }
    }
    if !cancelled() {
        let hits = Response::Hits {
            id: job.id,
            total,
            done: true,
            items: batch,
        };
        let _ = send(pipe, out, &hits);
    }
}

fn send(pipe: &dyn Link, out: &Mutex<()>, response: &Response) -> io::Result<()> {
    let _one_at_a_time = out.lock().unwrap_or_else(PoisonError::into_inner);
    write_frame(&mut Stream(pipe), &response.encode())
}

/// The app's end of a connection to the helper. [`Self::send`] and
/// [`Self::recv`] may be called from different threads at once.
pub struct Client {
    pipe: Box<dyn Link>,
    out: Mutex<()>,
}

/// Why [`Client::connect`] failed, so the app knows what to offer.
#[derive(Debug)]
pub enum ConnectError {
    /// No helper is running for this user (not installed, or stopped).
    NotRunning(io::Error),
    /// The helper speaks another protocol version: update it.
    Version {
        helper: u32,
    },
    Other(io::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::NotRunning(e) => write!(f, "the index helper is not running ({e})"),
            ConnectError::Version { helper } => write!(
                f,
                "the index helper speaks protocol {helper}, this app {PROTOCOL_VERSION}"
            ),
            ConnectError::Other(e) => write!(f, "the index helper did not answer properly ({e})"),
        }
    }
}

impl std::error::Error for ConnectError {}

impl Client {
    /// Connects to this user's helper.
    #[cfg(windows)]
    pub fn connect(timeout: Duration) -> Result<Self, ConnectError> {
        let sid = current_user_sid().map_err(ConnectError::Other)?;
        Self::connect_to(&pipe_name(&sid), timeout)
    }

    /// Connects to the helper at pipe `name` and says hello.
    #[cfg(windows)]
    pub fn connect_to(name: &str, timeout: Duration) -> Result<Self, ConnectError> {
        let pipe = connect(name, timeout).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => ConnectError::NotRunning(e),
            _ => ConnectError::Other(e),
        })?;
        Self::over(pipe, HELLO_TIMEOUT)
    }

    /// Says hello to the helper at the other end of `link`, which has
    /// `timeout` to answer.
    pub fn over(link: impl Link + 'static, timeout: Duration) -> Result<Self, ConnectError> {
        let client = Self {
            pipe: Box::new(link),
            out: Mutex::new(()),
        };
        let hello = Request::Hello {
            version: PROTOCOL_VERSION,
        };
        let answer = within(&*client.pipe, timeout, || {
            client.send(&hello)?;
            client.recv()
        });
        match answer.map_err(ConnectError::Other)? {
            Response::Hello { version } if version == PROTOCOL_VERSION => Ok(client),
            Response::Hello { version } => Err(ConnectError::Version { helper: version }),
            Response::Error { message, .. } => Err(ConnectError::Other(io::Error::other(message))),
            other => Err(ConnectError::Other(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{other:?} instead of Hello"),
            ))),
        }
    }

    pub fn send(&self, request: &Request) -> io::Result<()> {
        let _one_at_a_time = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        write_frame(&mut Stream(&*self.pipe), &request.encode())
    }

    /// The next response; blocks until one comes or the connection ends.
    pub fn recv(&self) -> io::Result<Response> {
        Response::decode(&read_frame(&mut Stream(&*self.pipe), MAX_RESPONSE)?)
    }

    /// Ends a [`Self::recv`] blocked on another thread.
    pub fn close(&self) {
        self.pipe.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Item, VolumeState};
    use crate::store::{Builder, JournalPos};

    const ROOT: u64 = 5 | 5 << 48;

    fn frn(record: u64) -> u64 {
        1 << 48 | record
    }

    /// A C: volume with `Docs\notes.txt`, `note`, and `n` files `bulk-NNNNN.dat`.
    fn engine(n: u64) -> Arc<Engine> {
        let mut b = Builder::new(r"C:\");
        b.add(frn(20), ROOT, 0x10, "Docs".encode_utf16()).unwrap();
        b.add(frn(21), frn(20), 0x20, "notes.txt".encode_utf16())
            .unwrap();
        b.add(frn(22), ROOT, 0, "note".encode_utf16()).unwrap();
        for i in 0..n {
            let name = format!("bulk-{i:05}.dat");
            b.add(frn(100 + i), ROOT, 0, name.encode_utf16()).unwrap();
        }
        Arc::new(Engine::with_indexes(vec![b.finish(JournalPos::default())]))
    }

    /// [`engine`] with sizes: `notes.txt` 300 bytes, `note` 5.
    fn sized_engine() -> Arc<Engine> {
        let mut b = Builder::new(r"C:\");
        b.add(frn(20), ROOT, 0x10, "Docs".encode_utf16()).unwrap();
        b.add(frn(21), frn(20), 0x20, "notes.txt".encode_utf16())
            .unwrap();
        b.add(frn(22), ROOT, 0, "note".encode_utf16()).unwrap();
        let mut ix = b.finish(JournalPos::default());
        ix.set_file_sizes(|f| match f {
            f if f == frn(21) => Some(300),
            f if f == frn(22) => Some(5),
            _ => None,
        });
        Arc::new(Engine::with_indexes(vec![ix]))
    }

    /// A helper serving `engine` on a fresh pipe (elsewhere than on Windows,
    /// on sockets), stopped on drop.
    struct Helper {
        #[cfg(windows)]
        name: String,
        server: Arc<Place>,
        thread: Option<JoinHandle<io::Result<()>>>,
    }

    #[cfg(windows)]
    type Place = Server;

    #[cfg(windows)]
    impl Helper {
        fn start(engine: Arc<Engine>) -> Self {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let name = format!(
                r"\\.\pipe\crowbar-remote-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            );
            let server = Arc::new(Server::new(&name, &current_user_sid().unwrap()).unwrap());
            let s = Arc::clone(&server);
            let thread = Some(std::thread::spawn(move || serve(engine, s)));
            Self {
                name,
                server,
                thread,
            }
        }

        fn connect(&self) -> Pipe {
            connect(&self.name, Duration::from_secs(5)).unwrap()
        }
    }

    #[cfg(unix)]
    use std::os::unix::net::UnixStream;

    /// Hands over one end of a socket pair for each client.
    #[cfg(unix)]
    struct Place {
        clients: Mutex<Option<crossbeam_channel::Sender<UnixStream>>>,
        waiting: crossbeam_channel::Receiver<UnixStream>,
    }

    #[cfg(unix)]
    impl Place {
        fn stop(&self) {
            *self.clients.lock().unwrap() = None;
        }
    }

    #[cfg(unix)]
    impl Listener for Place {
        type Link = UnixStream;

        fn accept(&self) -> io::Result<Option<UnixStream>> {
            Ok(self.waiting.recv().ok())
        }

        fn check(&self, _: &UnixStream) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    impl Helper {
        fn start(engine: Arc<Engine>) -> Self {
            let (clients, waiting) = crossbeam_channel::unbounded();
            let server = Arc::new(Place {
                clients: Mutex::new(Some(clients)),
                waiting,
            });
            let s = Arc::clone(&server);
            let thread = Some(std::thread::spawn(move || serve(engine, s)));
            Self { server, thread }
        }

        fn connect(&self) -> UnixStream {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let clients = self.server.clients.lock().unwrap();
            clients.as_ref().unwrap().send(theirs).unwrap();
            ours
        }
    }

    impl Helper {
        fn client(&self) -> Client {
            Client::over(self.connect(), Duration::from_secs(20)).unwrap()
        }
    }

    impl Drop for Helper {
        fn drop(&mut self) {
            self.server.stop();
            if let Some(t) = self.thread.take() {
                t.join().unwrap().unwrap();
            }
        }
    }

    /// Sends a search and collects its answer: (total, items) or the error.
    fn search(
        c: &Client,
        id: u32,
        text: &str,
        scope: Option<Scope>,
        limit: u32,
    ) -> Result<(u64, Vec<Item>), String> {
        c.send(&Request::Search {
            id,
            text: text.into(),
            filter: Default::default(),
            scope,
            limit,
        })
        .unwrap();
        let mut items = Vec::new();
        loop {
            match c.recv().unwrap() {
                Response::Hits {
                    id: got,
                    total,
                    done,
                    items: batch,
                } if got == id => {
                    items.extend(batch);
                    if done {
                        return Ok((total, items));
                    }
                }
                Response::Error { id: got, message } if got == id => return Err(message),
                _ => {}
            }
        }
    }

    #[test]
    fn sizes_and_dates_come_with_the_results() {
        let mut b = Builder::new(r"C:\");
        for (record, attributes, name) in [(20, 0x10, "one"), (21, 0, "one.txt"), (22, 0, "one")] {
            b.add(frn(record), ROOT, attributes, name.encode_utf16())
                .unwrap();
        }
        let mut ix = b.finish(JournalPos::default());
        // The second file's could not be read.
        let date = 116_444_736_000_000_000 + 1_700_000_000 * 10_000_000;
        ix.set_file_facts(|f| (f == frn(21)).then_some((0, date)));
        let helper = Helper::start(Arc::new(Engine::with_indexes(vec![ix])));
        let (_, items) = search(&helper.client(), 1, "one", None, 10).unwrap();
        let of = |i: &Item| i.details.map(|d| (d.size, d.modified.get()));
        let mut details: Vec<_> = items.iter().map(of).collect();
        details.sort();
        assert_eq!(details, [None, None, Some((0, 1_700_000_000))]);
    }

    fn paths(items: &[Item]) -> Vec<String> {
        items
            .iter()
            .map(|i| String::from_utf8(i.path.clone()).unwrap())
            .collect()
    }

    #[test]
    fn status_and_search_over_the_pipe() {
        let helper = Helper::start(engine(0));
        let c = helper.client();
        c.send(&Request::Status).unwrap();
        let Response::Status(volumes) = c.recv().unwrap() else {
            panic!("no status")
        };
        assert_eq!(volumes.len(), 1);
        assert_eq!(
            (volumes[0].state, volumes[0].records),
            (VolumeState::Ready, 3)
        );
        let (total, items) = search(&c, 1, "note", None, 10).unwrap();
        assert_eq!(total, 2);
        assert_eq!(paths(&items), [r"C:\note", r"C:\Docs\notes.txt"]);
        let docs = Scope {
            drive: b'C',
            frn: frn(20),
        };
        let (total, items) = search(&c, 2, "note", Some(docs), 10).unwrap();
        assert_eq!(
            (total, paths(&items)),
            (1, vec![r"C:\Docs\notes.txt".to_owned()])
        );
        let gone = Scope {
            drive: b'C',
            frn: frn(99),
        };
        assert!(search(&c, 3, "note", Some(gone), 10).is_err());
    }

    /// Asks for `folder`'s sizes: (total, [(name, size)]) or the error.
    fn sizes(c: &Client, id: u32, folder: Scope) -> Result<(u64, Vec<(String, u64)>), String> {
        c.send(&Request::Sizes { id, folder }).unwrap();
        loop {
            match c.recv().unwrap() {
                Response::Sizes {
                    id: got,
                    total,
                    folders,
                } if got == id => {
                    let folders = folders
                        .into_iter()
                        .map(|f| (String::from_utf8(f.name).unwrap(), f.size))
                        .collect();
                    return Ok((total, folders));
                }
                Response::Error { id: got, message } if got == id => return Err(message),
                _ => {}
            }
        }
    }

    #[test]
    fn folder_sizes_over_the_pipe() {
        let helper = Helper::start(sized_engine());
        let c = helper.client();
        let root = Scope {
            drive: b'c',
            frn: ROOT,
        };
        assert_eq!(sizes(&c, 1, root), Ok((305, vec![("Docs".into(), 300)])));
        let docs = Scope {
            drive: b'C',
            frn: frn(20),
        };
        assert_eq!(sizes(&c, 2, docs), Ok((300, Vec::new())));
        let gone = Scope {
            drive: b'C',
            frn: frn(99),
        };
        assert!(sizes(&c, 3, gone).is_err());
        let other = Scope {
            drive: b'D',
            frn: ROOT,
        };
        assert_eq!(sizes(&c, 4, other), Err("Drive D: is not indexed.".into()));
        // The connection goes on after errors.
        assert!(search(&c, 5, "note", None, 10).is_ok());
        // An index without sizes says so.
        let unsized_helper = Helper::start(engine(0));
        let c = unsized_helper.client();
        assert_eq!(sizes(&c, 1, root), Err("Drive C: has no sizes yet.".into()));
    }

    #[test]
    fn a_size_map_over_the_pipe() {
        let helper = Helper::start(sized_engine());
        let c = helper.client();
        let ask = |id, frn| {
            let folder = Scope { drive: b'C', frn };
            let limit = 100;
            c.send(&Request::Map { id, folder, limit }).unwrap();
            loop {
                match c.recv().unwrap() {
                    Response::Map { id: got, items } if got == id => return Ok(items),
                    Response::Error { id: got, message } if got == id => return Err(message),
                    _ => {}
                }
            }
        };
        let map = ask(1, ROOT).unwrap();
        assert_eq!((map[0].size, map[0].is_dir), (305, true));
        assert_eq!((map[1].name.as_slice(), map[1].size), (&b"Docs"[..], 300));
        assert!(ask(2, frn(99)).is_err());
    }

    #[test]
    fn recent_changes_over_the_pipe() {
        let mut b = Builder::new(r"C:\");
        b.add(frn(20), ROOT, 0x10, "Docs".encode_utf16()).unwrap();
        let mut ix = b.finish(JournalPos::default());
        // A file made in Docs at time 77.
        let buf = crate::record::build::v2(frn(30), frn(20), 77, 0x8000_0100, 0x20, "new.txt");
        let record = crate::record::Records::new(&buf).next().unwrap().unwrap();
        ix.apply(&record).unwrap();
        let helper = Helper::start(Arc::new(Engine::with_indexes(vec![ix])));
        let c = helper.client();
        c.send(&Request::Recent { id: 9, limit: 8 }).unwrap();
        let items = loop {
            if let Response::Recent { id: 9, items } = c.recv().unwrap() {
                break items;
            }
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].path, br"C:\Docs\new.txt".to_vec());
        assert_eq!(items[0].time, 77);
    }

    #[test]
    fn many_results_come_in_batches_and_the_limit_is_capped() {
        let helper = Helper::start(engine(20_000));
        let c = helper.client();
        c.send(&Request::Search {
            id: 7,
            text: "bulk".into(),
            filter: Default::default(),
            scope: None,
            limit: u32::MAX,
        })
        .unwrap();
        let mut frames = 0;
        let mut items = Vec::new();
        loop {
            let Response::Hits {
                total,
                done,
                items: batch,
                ..
            } = c.recv().unwrap()
            else {
                panic!("not hits")
            };
            assert_eq!(total, 20_000);
            frames += 1;
            items.extend(batch);
            if done {
                break;
            }
        }
        assert_eq!(items.len(), 20_000);
        assert!(frames >= 2, "{frames} frames");
        assert!(paths(&items[..2]) == [r"C:\bulk-00000.dat", r"C:\bulk-00001.dat"]);
        const { assert!(MAX_LIMIT >= 20_000) };
    }

    #[test]
    fn a_newer_search_leaves_the_others_alone() {
        let helper = Helper::start(engine(20_000));
        let c = helper.client();
        let ask = |id, text: &str, limit| {
            c.send(&Request::Search {
                id,
                text: text.into(),
                filter: Default::default(),
                scope: None,
                limit,
            })
            .unwrap();
        };
        // Two panes and the drop-down at once: each gets its whole answer.
        ask(1, "bulk", 20_000);
        ask(2, "bulk-1", 20_000);
        ask(3, "notes", 10);
        let mut found = HashMap::new();
        let mut done = Vec::new();
        while done.len() < 3 {
            let Response::Hits {
                id,
                total,
                done: last,
                items,
            } = c.recv().unwrap()
            else {
                panic!("not hits")
            };
            let so_far = found.entry(id).or_insert((0, total));
            so_far.0 += items.len();
            if last {
                done.push(id);
            }
        }
        assert_eq!(done, [1, 2, 3]);
        assert_eq!((found[&1], found[&3]), ((20_000, 20_000), (1, 1)));
        assert!(found[&2].0 >= 10_000 && found[&2].0 as u64 == found[&2].1);
    }

    #[test]
    fn cancel_stops_only_the_search_it_names() {
        let helper = Helper::start(engine(20_000));
        let c = helper.client();
        let ask = |id| {
            c.send(&Request::Search {
                id,
                text: "bulk".into(),
                filter: Default::default(),
                scope: None,
                limit: 1,
            })
            .unwrap();
        };
        ask(1);
        ask(2);
        c.send(&Request::Cancel { id: 1 }).unwrap();
        c.send(&Request::Cancel { id: 77 }).unwrap();
        // The first may have been done before the cancel came.
        loop {
            match c.recv().unwrap() {
                Response::Hits { id: 1, .. } => {}
                Response::Hits {
                    id: 2, done: true, ..
                } => break,
                other => panic!("{other:?}"),
            }
        }
        c.send(&Request::Status).unwrap();
        assert!(matches!(c.recv().unwrap(), Response::Status(_)));
    }

    #[test]
    fn a_wrong_version_gets_the_helpers_and_is_closed() {
        let helper = Helper::start(engine(0));
        let pipe = helper.connect();
        write_frame(&mut Stream(&pipe), &Request::Hello { version: 99 }.encode()).unwrap();
        let hello =
            Response::decode(&read_frame(&mut Stream(&pipe), MAX_RESPONSE).unwrap()).unwrap();
        assert_eq!(
            hello,
            Response::Hello {
                version: PROTOCOL_VERSION
            }
        );
        assert!(read_frame(&mut Stream(&pipe), MAX_RESPONSE).is_err());
    }

    /// The app then offers to update the helper.
    #[test]
    #[cfg(unix)]
    fn a_helper_from_before_an_update_is_told_apart() {
        let (link, old) = UnixStream::pair().unwrap();
        let version = PROTOCOL_VERSION - 1;
        write_frame(&mut Stream(&old), &Response::Hello { version }.encode()).unwrap();
        match Client::over(link, Duration::from_secs(20)) {
            Err(ConnectError::Version { helper }) => assert_eq!(helper, version),
            other => panic!("{:?}", other.err()),
        }
    }

    #[test]
    fn one_client_too_many_is_refused_and_the_others_stay() {
        let helper = Helper::start(engine(0));
        let mut clients: Vec<Client> = (0..MAX_CLIENTS).map(|_| helper.client()).collect();
        for _ in 0..3 {
            let refused = Client::over(helper.connect(), Duration::from_secs(20));
            assert!(matches!(refused, Err(ConnectError::Other(_))));
        }
        for c in &clients {
            assert_eq!(search(c, 1, "note", None, 10).unwrap().0, 2);
        }
        // One leaves: there is room again, as soon as the helper noticed.
        clients.pop();
        let until = Instant::now() + Duration::from_secs(20);
        while Client::over(helper.connect(), Duration::from_secs(20)).is_err() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[cfg(unix)]
    fn an_end_that_says_nothing_is_not_waited_for() {
        let short = Duration::from_millis(30);
        let (link, _silent) = UnixStream::pair().unwrap();
        let ended = session(&engine(0), &link, &|| Ok(()), short).unwrap_err();
        assert_eq!(ended.kind(), io::ErrorKind::TimedOut);
        let (link, _silent) = UnixStream::pair().unwrap();
        match Client::over(link, short) {
            Err(ConnectError::Other(e)) => assert_eq!(e.kind(), io::ErrorKind::TimedOut),
            other => panic!("{:?}", other.err()),
        }
    }

    #[test]
    fn bad_requests_end_only_their_own_connection() {
        let helper = Helper::start(engine(0));
        let good = helper.client();
        // No Hello first.
        let pipe = helper.connect();
        write_frame(&mut Stream(&pipe), &Request::Status.encode()).unwrap();
        assert!(read_frame(&mut Stream(&pipe), MAX_RESPONSE).is_err());
        // Garbage after Hello, and a frame over the cap.
        let bad = helper.client();
        write_frame(&mut Stream(&*bad.pipe), &[0xEE, 1, 2]).unwrap();
        assert!(bad.recv().is_err());
        let big = helper.client();
        let _ = write_frame(&mut Stream(&*big.pipe), &vec![2u8; MAX_REQUEST + 1]);
        assert!(big.recv().is_err());
        // The first client is unaffected.
        assert_eq!(search(&good, 1, "note", None, 10).unwrap().0, 2);
    }

    #[test]
    fn stopping_the_helper_ends_connected_clients() {
        let helper = Helper::start(engine(0));
        let c = helper.client();
        let t = Instant::now();
        drop(helper);
        assert!(c.recv().is_err());
        assert!(t.elapsed() < Duration::from_secs(3));
        #[cfg(windows)]
        match Client::connect_to(
            r"\\.\pipe\crowbar-no-such-helper",
            Duration::from_millis(50),
        ) {
            Err(ConnectError::NotRunning(_)) => {}
            other => panic!("{:?}", other.err()),
        }
    }
}
