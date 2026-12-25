//! The connection to the helper service: one writer and one reader thread,
//! answers sent to each request by id.
//!
//! Searches are sent one at a time, the next once the one before is done or
//! cancelled: a helper up to 1.14 drops a running search without an answer
//! when another one comes, and it speaks the same protocol version.

use super::{entry_of, Found, Job};
use crossbeam_channel::Sender;
use crowbar_index::map::MapItem;
use crowbar_index::proto::{FolderSize, RecentChange, Request, Response, Scope, VolumeStatus};
use crowbar_index::remote::{Client, ConnectError};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How often the helper is asked for its drives' status.
const STATUS_EVERY: Duration = Duration::from_secs(3);
/// How long a folder-sizes answer may take before it is given up.
const SIZES_TIMEOUT: Duration = Duration::from_secs(5);
/// The pauses between tries to connect.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LAST_PAUSE: Duration = Duration::from_secs(60);
const ODD: &str = "the index helper answered something else";

pub struct Hub {
    client: Arc<Client>,
    requests: Sender<Request>,
    /// What waits for an answer; or why there will be none, once the
    /// connection is lost.
    waiting: Mutex<Result<Waiting, String>>,
    next_id: AtomicU32,
}

#[derive(Default)]
struct Waiting {
    searches: HashMap<u32, Search>,
    /// The search the helper is at.
    running: Option<u32>,
    /// Searches to send after it.
    queue: VecDeque<(u32, Request)>,
    /// Everything but searches.
    asks: HashMap<u32, Sender<Result<Response, String>>>,
}

struct Search {
    found: Sender<Found>,
    /// Its run was dropped.
    cancel: Arc<AtomicBool>,
}

impl Waiting {
    /// Sends the next search if none is running.
    fn go_on(&mut self, requests: &Sender<Request>) {
        if self.running.is_none() {
            if let Some((id, request)) = self.queue.pop_front() {
                self.running = Some(id);
                let _ = requests.send(request);
            }
        }
    }

    /// Search `id` got its answer.
    fn done(&mut self, id: u32, requests: &Sender<Request>) -> Option<Search> {
        let search = self.searches.remove(&id);
        if self.running == Some(id) {
            self.running = None;
            self.go_on(requests);
        }
        search
    }

    /// Forgets searches nobody waits for any more; the helper stops the one
    /// it is at.
    fn drop_cancelled(&mut self, requests: &Sender<Request>) {
        self.searches
            .retain(|_, s| !s.cancel.load(Ordering::Relaxed));
        self.queue.retain(|(id, _)| self.searches.contains_key(id));
        if let Some(id) = self.running.filter(|id| !self.searches.contains_key(id)) {
            let _ = requests.send(Request::Cancel { id });
            self.running = None;
        }
        self.go_on(requests);
    }
}

impl Hub {
    /// Starts asking over `client`; its answers go to [`Self::answer`].
    pub fn start(client: Arc<Client>) -> std::io::Result<Arc<Hub>> {
        let (requests, queue) = crossbeam_channel::unbounded::<Request>();
        let writer = Arc::clone(&client);
        // Requests in order, and a status request every few seconds.
        std::thread::Builder::new()
            .name("crowbar-helper-write".into())
            .spawn(move || {
                let mut request = Request::Status;
                while writer.send(&request).is_ok() {
                    request = match queue.recv_timeout(STATUS_EVERY) {
                        Ok(r) => r,
                        Err(e) if e.is_timeout() => Request::Status,
                        Err(_) => break,
                    };
                }
                // The reader finds out as well.
                writer.close();
            })?;
        Ok(Arc::new(Hub {
            client,
            requests,
            waiting: Mutex::new(Ok(Waiting::default())),
            next_id: AtomicU32::new(1),
        }))
    }

    pub fn close(&self) {
        self.client.close();
    }

    fn waiting(&self) -> MutexGuard<'_, Result<Waiting, String>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn id(&self) -> u32 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Sends a request and waits for its answer.
    fn ask(&self, request: impl FnOnce(u32) -> Request) -> Result<Response, String> {
        let id = self.id();
        let (reply, answer) = crossbeam_channel::bounded(1);
        match &mut *self.waiting() {
            Ok(waiting) => waiting.asks.insert(id, reply),
            Err(why) => return Err(why.clone()),
        };
        let _ = self.requests.send(request(id));
        let result = answer.recv_timeout(SIZES_TIMEOUT);
        if let Ok(waiting) = &mut *self.waiting() {
            waiting.asks.remove(&id);
        }
        result.unwrap_or_else(|_| Err("the index helper did not answer".into()))
    }

    /// Asks the helper for recent changes and waits for the answer.
    pub fn recent(&self, limit: u32) -> Result<Vec<RecentChange>, String> {
        match self.ask(|id| Request::Recent { id, limit })? {
            Response::Recent { items, .. } => Ok(items),
            _ => Err(ODD.into()),
        }
    }

    /// Asks the helper for a folder's sizes and waits for the answer.
    pub fn sizes(&self, folder: Scope) -> Result<(u64, Vec<FolderSize>), String> {
        match self.ask(|id| Request::Sizes { id, folder })? {
            Response::Sizes { total, folders, .. } => Ok((total, folders)),
            _ => Err(ODD.into()),
        }
    }

    /// Asks the helper for a folder's map and waits for the answer.
    pub fn map(&self, folder: Scope, limit: u32) -> Result<Vec<MapItem>, String> {
        match self.ask(|id| Request::Map { id, folder, limit })? {
            Response::Map { items, .. } => Ok(items),
            _ => Err(ODD.into()),
        }
    }

    /// Hands an answer to who waits for it. The drives' status is for all:
    /// that is returned.
    pub fn answer(&self, response: Response) -> Option<Vec<VolumeStatus>> {
        let mut waiting = self.waiting();
        let Ok(waiting) = &mut *waiting else {
            return None;
        };
        match response {
            Response::Status(volumes) => return Some(volumes),
            Response::Hello { .. } => {}
            Response::Hits {
                id,
                total,
                done,
                items,
            } => {
                if let Some(search) = waiting.searches.get(&id) {
                    let entries = items
                        .iter()
                        .map(|i| entry_of(&i.path, i.attributes))
                        .collect();
                    let _ = search.found.send(Found::Items(entries, total));
                }
                if done {
                    if let Some(search) = waiting.done(id, &self.requests) {
                        let _ = search.found.send(Found::Done(Ok(())));
                    }
                }
            }
            Response::Error { id, message } => {
                if let Some(ask) = waiting.asks.remove(&id) {
                    let _ = ask.send(Err(message));
                } else if let Some(search) = waiting.done(id, &self.requests) {
                    let _ = search.found.send(Found::Done(Err(message)));
                }
            }
            Response::Map { id, .. } | Response::Recent { id, .. } | Response::Sizes { id, .. } => {
                if let Some(ask) = waiting.asks.remove(&id) {
                    let _ = ask.send(Ok(response));
                }
            }
        }
        None
    }

    /// The connection is lost: everything asked, now and from now on, is
    /// answered with `why`.
    pub fn lost(&self, why: &str) {
        let waiting = std::mem::replace(&mut *self.waiting(), Err(why.to_owned()));
        let Ok(waiting) = waiting else { return };
        for search in waiting.searches.into_values() {
            let _ = search.found.send(Found::Done(Err(why.to_owned())));
        }
        for ask in waiting.asks.into_values() {
            let _ = ask.send(Err(why.to_owned()));
        }
    }

    /// Starts one search; answers arrive through `found`.
    pub fn search(self: &Arc<Self>, job: &Job, scope: Option<Scope>, found: Sender<Found>) {
        let id = self.id();
        let request = Request::Search {
            id,
            text: job.parsed.words.clone(),
            filter: job.parsed.filter.clone(),
            scope,
            limit: job.limit,
        };
        match &mut *self.waiting() {
            Ok(waiting) => {
                let cancel = Arc::clone(&job.cancel);
                waiting.searches.insert(id, Search { found, cancel });
                waiting.queue.push_back((id, request));
                // Often the one this replaces: it need not be waited for.
                waiting.drop_cancelled(&self.requests);
            }
            Err(why) => {
                let _ = found.send(Found::Done(Err(why.clone())));
                return;
            }
        }
        // Tell the helper to stop once the run is dropped before it is done.
        let (hub, cancel) = (Arc::downgrade(self), Arc::clone(&job.cancel));
        std::thread::spawn(move || loop {
            let Some(hub) = hub.upgrade() else { return };
            match &mut *hub.waiting() {
                Ok(waiting) if waiting.searches.contains_key(&id) => {
                    if cancel.load(Ordering::Relaxed) {
                        waiting.drop_cancelled(&hub.requests);
                        return;
                    }
                }
                _ => return, // finished
            }
            drop(hub);
            std::thread::sleep(Duration::from_millis(20));
        });
    }
}

/// What [`keep`] tells.
pub enum News {
    Connected(Arc<Hub>),
    /// The drives' status.
    Volumes(Vec<VolumeStatus>),
    /// The connection ended, and why. What was asked has been answered.
    Lost(String),
    /// One try to connect failed.
    Failed(ConnectError),
}

/// Stays connected to the helper: over and over connects with `dial`, reads
/// the answers until the connection ends, and lets a pause go by that grows
/// from [`FIRST_PAUSE`] to [`LAST_PAUSE`] until a connection works. Ends when
/// `tell` or `pause` says false.
pub fn keep(
    mut dial: impl FnMut() -> Result<Client, ConnectError>,
    mut tell: impl FnMut(News) -> bool,
    mut pause: impl FnMut(Duration) -> bool,
) {
    let mut wait = FIRST_PAUSE;
    loop {
        let connected = dial().and_then(|client| {
            let client = Arc::new(client);
            let hub = Hub::start(Arc::clone(&client)).map_err(ConnectError::Other)?;
            Ok((client, hub))
        });
        let go_on = match connected {
            Ok((client, hub)) => {
                let mut go_on = tell(News::Connected(Arc::clone(&hub)));
                while go_on {
                    match client.recv() {
                        Ok(response) => {
                            if let Some(volumes) = hub.answer(response) {
                                // It works, so the next loss is a new one.
                                wait = FIRST_PAUSE;
                                go_on = tell(News::Volumes(volumes));
                            }
                        }
                        Err(e) => {
                            let why = format!("the index helper stopped answering ({e})");
                            hub.lost(&why);
                            go_on = tell(News::Lost(why));
                            break;
                        }
                    }
                }
                if !go_on {
                    hub.lost("the index helper is not connected");
                    hub.close();
                }
                go_on
            }
            Err(e) => tell(News::Failed(e)),
        };
        if !go_on || !pause(wait) {
            return;
        }
        wait = (wait * 2).min(LAST_PAUSE);
    }
}

#[cfg(all(test, unix))]
pub mod tests {
    use super::super::Scope as Where;
    use super::*;
    use crossbeam_channel::Receiver;
    use crowbar_index::proto::{read_frame, write_frame, Item, MAX_REQUEST, PROTOCOL_VERSION};
    use std::os::unix::net::UnixStream;

    /// The helper's end of a connection, played by the test.
    pub struct Helper(UnixStream);

    impl Helper {
        /// A client, and the helper it said hello to.
        pub fn dial() -> (Client, Helper) {
            let (ours, theirs) = UnixStream::pair().unwrap();
            theirs
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let helper = Helper(theirs);
            // Read later: the socket holds it.
            helper.say(&Response::Hello {
                version: PROTOCOL_VERSION,
            });
            let client = Client::over(ours, Duration::from_secs(20)).unwrap();
            assert!(matches!(helper.read(), Request::Hello { .. }));
            (client, helper)
        }

        /// Ends its side; what it said can still be read.
        pub fn leave(&self) {
            self.0.shutdown(std::net::Shutdown::Write).unwrap();
        }

        /// A hub and the helper it is connected to, after the hello.
        fn new() -> (Arc<Hub>, Arc<Client>, Helper) {
            let (client, helper) = Helper::dial();
            let client = Arc::new(client);
            let hub = Hub::start(Arc::clone(&client)).unwrap();
            (hub, client, helper)
        }

        fn read(&self) -> Request {
            Request::decode(&read_frame(&mut &self.0, MAX_REQUEST).unwrap()).unwrap()
        }

        /// The next request that is not one for the status.
        fn next(&self) -> Request {
            loop {
                match self.read() {
                    Request::Status => {}
                    other => return other,
                }
            }
        }

        fn next_search(&self) -> (u32, String) {
            match self.next() {
                Request::Search { id, text, .. } => (id, text),
                other => panic!("{other:?}"),
            }
        }

        pub fn say(&self, response: &Response) {
            write_frame(&mut &self.0, &response.encode()).unwrap();
        }
    }

    fn job(text: &str) -> Job {
        Job {
            parsed: super::super::parse(text),
            scope: Where::AllDrives,
            limit: 10,
            fill: false,
            cancel: Arc::new(AtomicBool::new(false)),
            reply: crossbeam_channel::unbounded().0,
            notify: Arc::new(|| {}),
        }
    }

    fn start(hub: &Arc<Hub>, text: &str) -> (Job, Receiver<Found>) {
        let (job, (found, results)) = (job(text), crossbeam_channel::unbounded());
        hub.search(&job, None, found);
        (job, results)
    }

    fn hits(id: u32) -> Response {
        Response::Hits {
            id,
            total: 1,
            done: true,
            items: vec![Item {
                path: format!("/found/{id}").into_bytes(),
                attributes: 0,
                rank: 0,
            }],
        }
    }

    /// The end of a search: how many it found, or why not.
    fn end(results: &Receiver<Found>) -> Result<usize, String> {
        let mut n = 0;
        loop {
            match results.recv_timeout(Duration::from_secs(20)).unwrap() {
                Found::Items(items, _) => n += items.len(),
                Found::Done(result) => return result.map(|()| n),
            }
        }
    }

    #[test]
    fn searches_of_two_panes_both_get_their_answer() {
        let (hub, _client, helper) = Helper::new();
        let (_a, left) = start(&hub, "left");
        let (_b, right) = start(&hub, "right");
        let (first, text) = helper.next_search();
        assert_eq!(text, "left");
        // An old helper would drop the first one for the second: that is not
        // sent before the first is answered.
        assert_eq!(hub.waiting().as_ref().unwrap().queue.len(), 1);
        hub.answer(hits(first));
        assert_eq!(end(&left), Ok(1));
        let (second, text) = helper.next_search();
        assert_eq!(text, "right");
        // One that fails is done as well.
        hub.answer(Response::Error {
            id: second,
            message: "no such folder".into(),
        });
        assert_eq!(end(&right), Err("no such folder".into()));
        let waiting = hub.waiting();
        let waiting = waiting.as_ref().unwrap();
        assert!(waiting.searches.is_empty() && waiting.running.is_none());
    }

    #[test]
    fn a_dropped_search_makes_room_for_the_next() {
        let (hub, _client, helper) = Helper::new();
        let (old, _) = start(&hub, "ol");
        let (id, _) = helper.next_search();
        // Never sent: dropped while it waits.
        let (waits, _) = start(&hub, "old");
        waits.cancel.store(true, Ordering::Relaxed);
        old.cancel.store(true, Ordering::Relaxed);
        let (_new, results) = start(&hub, "older");
        assert_eq!(helper.next(), Request::Cancel { id });
        let (new, text) = helper.next_search();
        assert_eq!(text, "older");
        // Sent before the cancel came: for nobody.
        hub.answer(hits(id));
        hub.answer(hits(new));
        assert_eq!(end(&results), Ok(1));
    }

    #[test]
    fn what_waits_when_the_connection_ends_is_answered() {
        let (hub, client, helper) = Helper::new();
        let (_a, sent) = start(&hub, "a");
        let (_b, queued) = start(&hub, "b");
        let asking = Arc::clone(&hub);
        let recent = std::thread::spawn(move || asking.recent(8));
        while !matches!(helper.next(), Request::Recent { .. }) {}
        drop(helper);
        assert!(client.recv().is_err());
        hub.lost("gone");
        assert_eq!(end(&sent), Err("gone".into()));
        assert_eq!(end(&queued), Err("gone".into()));
        assert_eq!(recent.join().unwrap(), Err("gone".into()));
        // And so is what comes after.
        let (_c, late) = start(&hub, "c");
        assert_eq!(end(&late), Err("gone".into()));
        assert_eq!(hub.recent(8), Err("gone".into()));
    }

    #[test]
    fn it_connects_again_after_pauses_that_grow() {
        let gone = || {
            let gone = std::io::Error::from(std::io::ErrorKind::NotFound);
            Err(ConnectError::NotRunning(gone))
        };
        let mut helpers = Vec::new();
        let mut tries = 0;
        let mut told = Vec::new();
        let mut pauses = Vec::new();
        keep(
            || {
                tries += 1;
                // Not there, there twice (the second time it says nothing
                // before it leaves), and away for good.
                if ![4, 5].contains(&tries) {
                    return gone();
                }
                let (client, helper) = Helper::dial();
                if tries == 4 {
                    helper.say(&Response::Status(Vec::new()));
                }
                helper.leave();
                helpers.push(helper);
                Ok(client)
            },
            |news| {
                told.push(match news {
                    News::Connected(_) => 'c',
                    News::Volumes(_) => 'v',
                    News::Lost(_) => 'l',
                    News::Failed(_) => 'f',
                });
                true
            },
            |pause| {
                pauses.push(pause.as_secs());
                pauses.len() < 13
            },
        );
        assert_eq!(told.iter().collect::<String>(), "fffcvlclffffffff");
        assert_eq!(pauses, [1, 2, 4, 1, 2, 4, 8, 16, 32, 60, 60, 60, 60]);
    }
}
