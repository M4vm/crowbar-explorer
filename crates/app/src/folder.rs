//! One open folder: its entries as they stream in, its load state and its sort.
//!
//! Entries are kept as append-only chunks (one per batch from the engine), so a
//! snapshot for the sort worker is a few `Arc` clones, and an entry's flat index
//! never changes once it has arrived. Selection is kept as flat indices.
//!
//! Display order: the latest sorted permutation (which covers the first
//! `order.len()` entries), then the entries that arrived after it, in arrival
//! order. While loading, a re-sort is requested at most every [`RESORT_EVERY`].
//!
//! Search results are a model too ([`FolderModel::search`]): entries named by
//! their full path, streamed from a [`SearchRun`], shown in rank order until a
//! column is clicked. Their `path()` is empty, so `path().join(name)` is still
//! each item's full path, and the shell treats the empty path as the desktop.
//!
//! A network folder that stops answering is given up on
//! ([`NETWORK_PATIENCE`] with no batch): the model fails with a message, and
//! the listing thread is left to exit once its stuck call returns. Any folder
//! that keeps the UI waiting says so after [`SAY_WAITING_AFTER`].
//!
//! Folder sizes come from the index ([`FolderModel::set_folder_sizes`]): each
//! folder entry's `size` becomes its total, so sorting by Size needs nothing
//! new. Until then (and without an index) folders have no size.

use crate::search::{leaf, SearchEvent, SearchRun};
use crate::selection::Rows;
use crate::sizes::FolderSizes;
use crate::sort::{Column, SortKey, SortRequest, SortResult};
use crowbar_fs_engine::{list_in_background, Entry, ListEvent, Lister, Listing};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the list is re-sorted while entries are still arriving.
pub const RESORT_EVERY: Duration = Duration::from_millis(100);

/// A network folder that sends nothing for this long is given up on.
pub const NETWORK_PATIENCE: Duration = Duration::from_secs(15);

/// After this long with no rows, the list says what it is waiting for.
pub const SAY_WAITING_AFTER: Duration = Duration::from_secs(2);

/// New search results replace the shown ones when the search ends, or after
/// this long if they have rows by then.
const SHOW_RESULTS_AFTER: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    Done,
    /// The listing stopped with this error. Entries that arrived before it stay.
    Failed(String),
}

pub struct FolderModel {
    /// Unique per model, so results for a folder we left are ignored.
    id: u64,
    path: PathBuf,
    chunks: Vec<Arc<[Entry]>>,
    /// Flat index of the first entry of each chunk, for lookups by flat index.
    starts: Vec<usize>,
    len: usize,
    state: LoadState,
    /// The listing failed for want of permission.
    denied: bool,
    /// Dropping it cancels the listing, so it lives exactly as long as the model.
    listing: Option<Listing>,
    /// When the model was made; a fallback when the listing has no stamp.
    started: Instant,
    /// How long the listing may go without sending anything (network
    /// folders), and when it last sent something.
    patience: Option<Duration>,
    last_heard: Instant,
    /// Measured by the listing thread (see `Listing::first_batch_after`), so
    /// the window opening at startup is not counted.
    first_rows_after: Option<Duration>,
    done_after: Option<Duration>,
    /// When the listing ended (stamped by its thread when there is one).
    listed_at: Option<Instant>,
    sort: SortState,
    /// Its sort requests hold a weak reference, so the worker skips them once
    /// this model is gone.
    alive: Arc<()>,
    /// Set for search results.
    search: Option<Search>,
    /// The folder sizes applied: the folder's own total and its largest
    /// folder's (what the size bars are measured against).
    sizes: Option<Totals>,
    /// Subfolders that hold a project, by name, from the same answer.
    badges: Arc<std::collections::HashMap<OsString, crowbar_index::Badge>>,
    /// Subfolders whose size could not be found out.
    unsized_folders: std::collections::HashSet<OsString>,
}

/// What the folder sizes add up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub total: u64,
    pub largest: u64,
}

/// What a results model knows beyond its entries.
struct Search {
    /// Dropping it cancels the search.
    run: Option<SearchRun>,
    /// How many match in all (more than are shown past the limit).
    total: u64,
}

struct SortState {
    key: SortKey,
    /// Flat indices of the first `order.len()` entries, in display order.
    order: Arc<[u32]>,
    /// Display row of each of those entries (the inverse of `order`).
    rows: Arc<[u32]>,
    /// Generation of the last request sent.
    generation: u64,
    in_flight: bool,
    /// The shown order is out of date (new entries, or a new key).
    dirty: bool,
    last_request: Option<Instant>,
    took: Option<Duration>,
}

impl FolderModel {
    /// Starts listing `path` in the background. `notify` wakes the UI after
    /// every batch. Returns at once: nothing here touches the disk.
    pub fn open(
        path: PathBuf,
        key: SortKey,
        lister: Arc<dyn Lister>,
        notify: impl Fn() + Send + 'static,
    ) -> Self {
        let patience = is_network(&path).then_some(NETWORK_PATIENCE);
        Self::open_patient(path, key, lister, notify, patience)
    }

    /// As [`open`](Self::open), giving up after `patience` with nothing sent.
    fn open_patient(
        path: PathBuf,
        key: SortKey,
        lister: Arc<dyn Lister>,
        notify: impl Fn() + Send + 'static,
        patience: Option<Duration>,
    ) -> Self {
        let mut model = Self::empty(path.clone(), key);
        model.patience = patience;
        match list_in_background(lister, path, notify) {
            Ok(listing) => model.listing = Some(listing),
            Err(e) => model.state = LoadState::Failed(format!("cannot start listing: {e}")),
        }
        model
    }

    /// A folder already listed, for tests of what shows one.
    #[cfg(test)]
    pub fn for_test(path: &Path, entries: Vec<Entry>) -> Self {
        let mut folder = Self::empty(path.to_path_buf(), SortKey::default());
        folder.apply(ListEvent::Batch(entries));
        folder.apply(ListEvent::Done(Ok(())));
        folder
    }

    fn empty(path: PathBuf, key: SortKey) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            path,
            chunks: Vec::new(),
            starts: Vec::new(),
            len: 0,
            state: LoadState::Loading,
            denied: false,
            listing: None,
            started: Instant::now(),
            patience: None,
            last_heard: Instant::now(),
            first_rows_after: None,
            done_after: None,
            listed_at: None,
            sort: SortState {
                key,
                order: Arc::new([]),
                rows: Arc::new([]),
                generation: 0,
                in_flight: false,
                dirty: false,
                last_request: None,
                took: None,
            },
            alive: Arc::new(()),
            search: None,
            sizes: None,
            badges: Arc::default(),
            unsized_folders: Default::default(),
        }
    }

    /// Search results, streamed from `run`. Shown in rank order
    /// (the order the results arrive in) until another column is chosen.
    pub fn search(run: SearchRun) -> Self {
        let key = SortKey {
            column: Column::Relevance,
            ascending: true,
        };
        let mut model = Self::empty(PathBuf::new(), key);
        model.search = Some(Search {
            run: Some(run),
            total: 0,
        });
        model
    }

    /// True for search results.
    pub fn is_results(&self) -> bool {
        self.search.is_some()
    }

    /// Results worth showing before the search ends (a walk can take long):
    /// some rows, and long enough for a fast source to have finished.
    pub fn results_ready(&self) -> bool {
        self.search.is_some() && self.len > 0 && self.started.elapsed() >= SHOW_RESULTS_AFTER
    }

    /// How many items match in all, for results (can exceed `len()`).
    pub fn search_total(&self) -> Option<u64> {
        self.search.as_ref().map(|s| s.total)
    }

    /// Takes everything the listing thread has sent so far. Never blocks.
    pub fn poll(&mut self) {
        if let Some(run) = self.search.as_ref().and_then(|s| s.run.as_ref()) {
            let events: Vec<SearchEvent> = run.events().try_iter().collect();
            for event in events {
                self.apply_search(event);
            }
            return;
        }
        let Some(listing) = &self.listing else {
            return;
        };
        let events: Vec<ListEvent> = listing.events().try_iter().collect();
        let now = Instant::now();
        if !events.is_empty() {
            self.last_heard = now;
        }
        for event in events {
            self.apply(event);
        }
        self.give_up_if_silent(now);
    }

    /// A network folder silent for its whole patience: failed, and its
    /// listing dropped (the thread stops once its call returns).
    fn give_up_if_silent(&mut self, now: Instant) {
        let Some(patience) = self.patience else {
            return;
        };
        if self.state != LoadState::Loading || self.listing.is_none() {
            return;
        }
        if now.duration_since(self.last_heard) >= patience {
            self.listing = None;
            self.state = LoadState::Failed(format!(
                "{} did not answer in {} s",
                root_name(&self.path),
                patience.as_secs()
            ));
        }
    }

    /// While a listing keeps the UI waiting: how long it has gone with no
    /// rows, once that is [`SAY_WAITING_AFTER`] or more.
    pub fn waiting_for(&self, now: Instant) -> Option<Duration> {
        if self.state != LoadState::Loading || self.len > 0 || self.search.is_some() {
            return None;
        }
        let waited = now.duration_since(self.started);
        (waited >= SAY_WAITING_AFTER).then_some(waited)
    }

    /// When the UI should look again although nothing arrives: to count the
    /// seconds waited and to give up on time. None when nothing waits.
    pub fn wake_in(&self, now: Instant) -> Option<Duration> {
        if self.state != LoadState::Loading || self.listing.is_none() {
            return None;
        }
        let tick = Duration::from_secs(1);
        let say = SAY_WAITING_AFTER.saturating_sub(now.duration_since(self.started));
        let give_up = self
            .patience
            .map(|p| p.saturating_sub(now.duration_since(self.last_heard)));
        let mut wake = if self.len == 0 { tick } else { Duration::MAX };
        if !say.is_zero() {
            wake = wake.min(say);
        }
        if let Some(g) = give_up {
            wake = wake.min(g);
        }
        (wake != Duration::MAX).then_some(wake)
    }

    /// The drive or share of the folder, for messages.
    pub fn root_name(&self) -> String {
        root_name(&self.path)
    }

    fn apply(&mut self, event: ListEvent) {
        match event {
            ListEvent::Batch(batch) if batch.is_empty() => {}
            ListEvent::Batch(batch) => {
                if self.first_rows_after.is_none() {
                    self.first_rows_after = Some(self.stamp(Listing::first_batch_after));
                }
                self.starts.push(self.len);
                self.len += batch.len();
                self.chunks.push(batch.into());
                self.sort.dirty = true;
            }
            ListEvent::Done(result) => {
                self.done_after = Some(self.stamp(Listing::done_after));
                self.listed_at = Some(
                    self.listing
                        .as_ref()
                        .and_then(Listing::done_at)
                        .unwrap_or_else(Instant::now),
                );
                self.denied = result
                    .as_ref()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
                self.state = match result {
                    Ok(()) => LoadState::Done,
                    Err(e) => LoadState::Failed(e.to_string()),
                };
                // The thread has exited; dropping the handle is free now.
                self.listing = None;
            }
        }
    }

    fn apply_search(&mut self, event: SearchEvent) {
        match event {
            SearchEvent::Batch { entries, total } => {
                if let Some(search) = &mut self.search {
                    search.total = total;
                }
                if entries.is_empty() {
                    return;
                }
                if self.first_rows_after.is_none() {
                    self.first_rows_after = Some(self.started.elapsed());
                }
                self.starts.push(self.len);
                self.len += entries.len();
                self.chunks.push(entries.into());
                self.sort.dirty = true;
            }
            SearchEvent::Filled { chunk, entries } => {
                let same = self
                    .chunks
                    .get(chunk)
                    .is_some_and(|c| c.len() == entries.len());
                if same {
                    self.chunks[chunk] = entries.into();
                    // Only these columns read what was filled in.
                    if matches!(self.sort.key.column, Column::Size | Column::Modified) {
                        self.sort.dirty = true;
                        self.sort.last_request = None;
                    }
                }
            }
            SearchEvent::Done(result) => {
                self.done_after = Some(self.started.elapsed());
                self.listed_at = Some(Instant::now());
                self.state = match result {
                    Ok(()) => LoadState::Done,
                    Err(e) => LoadState::Failed(e),
                };
            }
        }
    }

    /// A time the listing thread stamped, or the time since the model was made.
    fn stamp(&self, of: fn(&Listing) -> Option<Duration>) -> Duration {
        self.listing
            .as_ref()
            .and_then(of)
            .unwrap_or_else(|| self.started.elapsed())
    }

    pub fn sort_key(&self) -> SortKey {
        self.sort.key
    }

    /// Changes the sort; the new order arrives from the worker a frame or two later.
    pub fn set_sort_key(&mut self, key: SortKey) {
        if key != self.sort.key {
            self.sort.key = key;
            self.sort.dirty = true;
            // A key change should not wait for the streaming throttle.
            self.sort.last_request = None;
        }
    }

    /// A request for the sort worker, if one is due: the order is out of date,
    /// no request is in flight, and (while loading) the last one was at least
    /// [`RESORT_EVERY`] ago.
    pub fn take_sort_request(&mut self, now: Instant) -> Option<SortRequest> {
        let s = &mut self.sort;
        if !s.dirty || s.in_flight || self.len == 0 {
            return None;
        }
        let throttled = self.state == LoadState::Loading
            && s.last_request
                .is_some_and(|t| now.duration_since(t) < RESORT_EVERY);
        if throttled {
            return None;
        }
        s.generation += 1;
        s.in_flight = true;
        s.dirty = false;
        s.last_request = Some(now);
        Some(SortRequest {
            folder_id: self.id,
            generation: s.generation,
            chunks: self.chunks.clone(),
            key: s.key,
            alive: Arc::downgrade(&self.alive),
        })
    }

    /// How long until a throttled re-sort is due, so the UI can wake up for it.
    pub fn sort_due_in(&self, now: Instant) -> Option<Duration> {
        let s = &self.sort;
        if !s.dirty || s.in_flight {
            return None;
        }
        let since = now.duration_since(s.last_request?);
        Some(RESORT_EVERY.saturating_sub(since))
    }

    /// Applies a worker result if it is the answer to this model's latest request.
    pub fn apply_sort(&mut self, result: SortResult) {
        let s = &mut self.sort;
        if result.folder_id != self.id || result.generation != s.generation {
            return;
        }
        s.order = result.order;
        s.rows = result.rows;
        s.in_flight = false;
        s.took = Some(result.took);
    }

    /// True once every entry that has arrived is in the sorted order.
    pub fn fully_sorted(&self) -> bool {
        self.sort.order.len() == self.len
    }

    pub fn sort_took(&self) -> Option<Duration> {
        self.sort.took
    }

    /// The flat index and entry shown at display row `row`.
    pub fn row(&self, row: usize) -> Option<(usize, &Entry)> {
        let order = &self.sort.order;
        // Entries after the sorted prefix are shown in arrival order, and their
        // flat indices are exactly order.len()..len.
        let flat = order.get(row).map_or(row, |&i| i as usize);
        Some((flat, self.get(flat)?))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Unique per model; sort results carry it.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// When the listing ended, if it has.
    pub fn listed_at(&self) -> Option<Instant> {
        self.listed_at
    }

    /// Listed (or failed) and fully sorted: ready to replace the shown list.
    pub fn is_settled(&self) -> bool {
        self.state != LoadState::Loading && self.fully_sorted()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the folder could not be listed for want of permission.
    #[cfg(any(target_os = "linux", test))] // Open as root.
    pub fn denied(&self) -> bool {
        self.denied
    }

    pub fn state(&self) -> &LoadState {
        &self.state
    }

    pub fn first_rows_after(&self) -> Option<Duration> {
        self.first_rows_after
    }

    pub fn done_after(&self) -> Option<Duration> {
        self.done_after
    }

    /// The project badge of subfolder `name`, if the index found one.
    pub fn badge(&self, name: &OsStr) -> Option<crowbar_index::Badge> {
        self.badges.get(name).copied()
    }

    /// Whether `entry`'s size is known: a file's is, a folder's once its
    /// total has come, a link's to a folder never.
    pub fn size_known(&self, entry: &Entry) -> bool {
        !entry.is_dir
            || (self.sizes.is_some() && !entry.link && !self.unsized_folders.contains(&entry.name))
    }

    /// The folder sizes applied, if any.
    pub fn totals(&self) -> Option<Totals> {
        self.sizes
    }

    /// Gives every folder entry its total from `sizes` (0 for a folder the
    /// index does not know yet). Returns whether anything changed; a list
    /// sorted by size is sorted again.
    pub fn set_folder_sizes(&mut self, sizes: &FolderSizes) -> bool {
        let mut changed = self.sizes.is_none();
        let mut largest = 0;
        for chunk in &mut self.chunks {
            let differs = chunk
                .iter()
                .any(|e| e.is_dir && sizes.of(&e.name) != e.size);
            if differs {
                let mut entries = chunk.to_vec();
                for e in entries.iter_mut().filter(|e| e.is_dir) {
                    e.size = sizes.of(&e.name);
                }
                *chunk = entries.into();
                changed = true;
            }
            largest = chunk
                .iter()
                .filter(|e| e.is_dir)
                .map(|e| e.size)
                .fold(largest, u64::max);
        }
        let totals = Totals {
            total: sizes.total,
            largest,
        };
        changed |= self.sizes != Some(totals);
        self.sizes = Some(totals);
        if self.unsized_folders != sizes.unknown {
            self.unsized_folders = sizes.unknown.clone();
            changed = true;
        }
        if *self.badges != sizes.badges {
            self.badges = Arc::new(sizes.badges.clone());
            changed = true;
        }
        if changed && self.sort.key.column == Column::Size {
            self.sort.dirty = true;
            self.sort.last_request = None;
        }
        changed
    }

    /// The entry at flat index `i` (arrival order), if it has arrived.
    pub fn get(&self, i: usize) -> Option<&Entry> {
        let chunk = self
            .starts
            .partition_point(|&start| start <= i)
            .checked_sub(1)?;
        self.chunks[chunk].get(i - self.starts[chunk])
    }
}

impl Rows for FolderModel {
    fn len(&self) -> usize {
        self.len
    }

    fn flat(&self, row: usize) -> usize {
        self.sort.order.get(row).map_or(row, |&i| i as usize)
    }

    fn row_of(&self, flat: usize) -> usize {
        // The unsorted tail is shown in arrival order: row == flat.
        self.sort.rows.get(flat).map_or(flat, |&r| r as usize)
    }

    fn name(&self, row: usize) -> Option<&OsStr> {
        // The file name in search results, for type-to-select.
        self.row(row).map(|(_, entry)| leaf(&entry.name))
    }

    fn flat_name(&self, flat: usize) -> Option<&OsStr> {
        self.get(flat).map(|entry| entry.name.as_os_str())
    }
}

/// Whether `path` is on a network share or a drive letter mapped to one.
/// A share path is known from its text; a letter asks Windows about the
/// mapping (`GetDriveTypeW`), which does not reach the server.
fn is_network(path: &Path) -> bool {
    crowbar_thumbs::is_remote_root(&crowbar_thumbs::root_of(path))
}

/// The drive or share `path` is on, for display.
fn root_name(path: &Path) -> String {
    let root = crowbar_thumbs::root_of(path);
    let shown = root.display().to_string();
    let shown = shown
        .strip_prefix(r"\\?\UNC\")
        .map_or(shown.clone(), |s| format!(r"\\{s}"));
    let shown = shown
        .strip_prefix(r"\\?\")
        .map_or(shown.clone(), str::to_owned);
    shown.trim_end_matches('\\').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::Column;

    fn entry(name: &str) -> Entry {
        Entry {
            name: name.into(),
            is_dir: false,
            size: 0,
            modified: None,
            hidden: false,
            link: false,
            cloud: false,
        }
    }

    fn model() -> FolderModel {
        FolderModel::empty(PathBuf::from("x"), SortKey::default())
    }

    fn result(m: &FolderModel, generation: u64, order: &[u32]) -> SortResult {
        SortResult {
            folder_id: m.id,
            generation,
            order: order.into(),
            rows: crate::sort::invert(order),
            took: Duration::ZERO,
        }
    }

    fn shown(m: &FolderModel) -> Vec<String> {
        (0..m.len())
            .map(|r| m.row(r).unwrap().1.name.to_string_lossy().into_owned())
            .collect()
    }

    fn folder(name: &str) -> Entry {
        Entry {
            is_dir: true,
            ..entry(name)
        }
    }

    /// A listing stuck in a call that does not return, as on a share that
    /// stopped answering; `go` lets it end.
    struct Stuck {
        go: crossbeam_channel::Receiver<()>,
    }

    impl Lister for Stuck {
        fn name(&self) -> &str {
            "stuck"
        }

        fn list(
            &self,
            _dir: &Path,
            _sink: &mut crowbar_fs_engine::Sink<'_>,
        ) -> std::io::Result<()> {
            let _ = self.go.recv();
            Ok(())
        }
    }

    #[test]
    fn a_silent_network_folder_is_given_up_on() {
        let (go, wait) = crossbeam_channel::bounded(1);
        let mut m = FolderModel::open_patient(
            PathBuf::from(r"\\server\share\docs"),
            SortKey::default(),
            Arc::new(Stuck { go: wait }),
            || {},
            Some(Duration::from_millis(50)),
        );
        let now = Instant::now();
        m.poll();
        assert_eq!(m.state(), &LoadState::Loading);
        assert!(m
            .wake_in(now)
            .is_some_and(|d| d <= Duration::from_millis(50)));
        std::thread::sleep(Duration::from_millis(80));
        m.poll();
        let LoadState::Failed(why) = m.state() else {
            panic!("still {:?}", m.state());
        };
        assert!(why.contains("did not answer in"), "{why}");
        #[cfg(windows)]
        assert!(why.starts_with(r"\\server\share did not"), "{why}");
        assert_eq!(m.wake_in(Instant::now()), None, "nothing left to wait for");
        let _ = go.send(()); // the stuck thread ends
    }

    #[test]
    fn a_slow_folder_says_it_is_waiting() {
        let mut m = model();
        let start = m.started;
        assert_eq!(m.waiting_for(start + Duration::from_secs(1)), None);
        assert_eq!(
            m.waiting_for(start + Duration::from_secs(3)),
            Some(Duration::from_secs(3))
        );
        m.apply(ListEvent::Batch(vec![entry("a")]));
        assert_eq!(
            m.waiting_for(start + Duration::from_secs(3)),
            None,
            "rows came"
        );
    }

    #[cfg(windows)]
    #[test]
    fn roots_are_named_plainly() {
        assert_eq!(
            root_name(Path::new(r"\\server\share\a\b")),
            r"\\server\share"
        );
        assert_eq!(
            root_name(Path::new(r"\\?\UNC\server\share\a")),
            r"\\server\share"
        );
        assert_eq!(root_name(Path::new(r"C:\Windows")), "C:");
        assert_eq!(root_name(Path::new(r"\\?\D:\x")), "D:");
    }

    #[test]
    fn folder_sizes_go_into_folder_entries() {
        let mut m = model();
        m.apply(ListEvent::Batch(vec![folder("Docs"), entry("a.txt")]));
        m.apply(ListEvent::Batch(vec![folder("Music"), folder("New")]));
        assert_eq!(m.totals(), None);
        let sizes = FolderSizes {
            total: 1_000,
            folders: [("Docs".into(), 300), ("Music".into(), 600)].into(),
            badges: [("Music".into(), crowbar_index::Badge::Git)].into(),
            ..Default::default()
        };
        assert!(m.set_folder_sizes(&sizes));
        let size = |m: &FolderModel, i| m.get(i).unwrap().size;
        // A folder the index does not know yet counts as 0; files keep theirs.
        assert_eq!(
            [size(&m, 0), size(&m, 1), size(&m, 2), size(&m, 3)],
            [300, 0, 600, 0]
        );
        assert_eq!(
            m.badge(OsStr::new("Music")),
            Some(crowbar_index::Badge::Git)
        );
        assert_eq!(m.badge(OsStr::new("Docs")), None);
        assert_eq!(
            m.totals(),
            Some(Totals {
                total: 1_000,
                largest: 600
            })
        );
        // The same answer again changes nothing.
        assert!(!m.set_folder_sizes(&sizes));
        // A new total for one folder does.
        let mut grown = sizes.clone();
        grown.folders.insert("Docs".into(), 900);
        assert!(m.set_folder_sizes(&grown));
        assert_eq!(size(&m, 0), 900);
        assert_eq!(m.totals().map(|t| t.largest), Some(900));
    }

    #[test]
    fn new_folder_sizes_sort_again_by_size_only() {
        let mut m = model();
        m.apply(ListEvent::Batch(vec![folder("a"), folder("b")]));
        let t0 = Instant::now();
        let req = m.take_sort_request(t0).unwrap();
        m.apply_sort(result(&m, req.generation, &[0, 1]));
        assert!(m.fully_sorted());
        let sizes = FolderSizes {
            total: 5,
            folders: [("b".into(), 5)].into(),
            ..Default::default()
        };
        m.set_folder_sizes(&sizes);
        assert!(
            m.take_sort_request(t0).is_none(),
            "sorted by name: no new sort"
        );
        m.set_sort_key(SortKey {
            column: Column::Size,
            ascending: false,
        });
        let req = m.take_sort_request(t0).unwrap();
        m.apply_sort(result(&m, req.generation, &[1, 0]));
        assert!(m.fully_sorted());
        let mut grown = sizes.clone();
        grown.folders.insert("a".into(), 50);
        m.set_folder_sizes(&grown);
        assert!(
            m.take_sort_request(t0).is_some(),
            "sorted by size: sorted again"
        );
    }

    #[test]
    fn flat_indices_span_chunks() {
        let mut m = model();
        m.apply(ListEvent::Batch(vec![entry("a"), entry("b")]));
        m.apply(ListEvent::Batch(vec![]));
        m.apply(ListEvent::Batch(vec![entry("c")]));
        m.apply(ListEvent::Batch(vec![entry("d"), entry("e"), entry("f")]));
        assert_eq!(m.len(), 6);
        let names: Vec<_> = (0..6).map(|i| m.get(i).unwrap().name.clone()).collect();
        assert_eq!(names, ["a", "b", "c", "d", "e", "f"]);
        assert!(m.get(6).is_none());
        assert!(m.first_rows_after().is_some());
    }

    #[test]
    fn done_and_failed_states() {
        let mut m = model();
        m.apply(ListEvent::Batch(vec![entry("a")]));
        m.apply(ListEvent::Done(Err(std::io::Error::other("boom"))));
        assert_eq!(m.state(), &LoadState::Failed("boom".into()));
        assert!(!m.denied());
        assert_eq!(m.len(), 1, "entries before the error stay");

        let mut m = model();
        m.apply(ListEvent::Done(Ok(())));
        assert_eq!(m.state(), &LoadState::Done);
        assert!(m.done_after().is_some());
    }

    #[test]
    fn sorted_prefix_then_arrival_order_tail() {
        let mut m = model();
        m.apply(ListEvent::Batch(vec![entry("c"), entry("a"), entry("b")]));
        let t0 = Instant::now();
        let req = m.take_sort_request(t0).unwrap();
        assert_eq!(req.chunks.len(), 1);
        // More entries arrive while the sort runs.
        m.apply(ListEvent::Batch(vec![entry("z"), entry("y")]));
        m.apply_sort(result(&m, req.generation, &[1, 2, 0]));
        assert_eq!(shown(&m), ["a", "b", "c", "z", "y"]);
        assert!(!m.fully_sorted());
        // The selection is a flat index, so it still points at "z".
        assert_eq!(m.row(3).unwrap().0, 3);
        // Row <-> flat mapping covers the sorted prefix and the tail.
        for row in 0..m.len() {
            assert_eq!(m.row_of(m.flat(row)), row);
        }
        assert_eq!(m.name(0), Some(OsStr::new("a")));
    }

    #[test]
    fn requests_are_throttled_while_loading_and_one_at_a_time() {
        let mut m = model();
        let t0 = Instant::now();
        assert!(m.take_sort_request(t0).is_none(), "nothing to sort yet");
        m.apply(ListEvent::Batch(vec![entry("a")]));
        let first = m.take_sort_request(t0).unwrap();
        m.apply(ListEvent::Batch(vec![entry("b")]));
        assert!(m.take_sort_request(t0).is_none(), "one in flight");
        m.apply_sort(result(&m, first.generation, &[0]));
        assert!(
            m.take_sort_request(t0 + Duration::from_millis(10))
                .is_none(),
            "throttled"
        );
        assert_eq!(
            m.sort_due_in(t0 + Duration::from_millis(10)),
            Some(Duration::from_millis(90))
        );
        assert!(m.take_sort_request(t0 + RESORT_EVERY).is_some());

        // Once loaded, no throttle; a key change also skips it.
        let mut m = model();
        m.apply(ListEvent::Batch(vec![entry("a")]));
        let r = m.take_sort_request(t0).unwrap();
        m.apply_sort(result(&m, r.generation, &[0]));
        m.set_sort_key(SortKey::default().clicked(Column::Size));
        assert!(m.take_sort_request(t0).is_some());
    }

    #[test]
    fn search_results_stream_fill_in_and_finish() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut m = FolderModel::search(SearchRun::for_test(rx));
        assert!(m.is_results());
        assert_eq!(m.sort_key().column, Column::Relevance);
        let full = |p: &str| Entry {
            name: p.into(),
            ..entry("")
        };
        tx.send(SearchEvent::Batch {
            entries: vec![full("C:/a/report.txt"), full("C:/b/rep.pdf")],
            total: 7,
        })
        .unwrap();
        m.poll();
        assert_eq!((m.len(), m.search_total()), (2, Some(7)));
        assert_eq!(m.name(1), Some(OsStr::new("rep.pdf")));
        assert_eq!(
            m.path().join(&m.get(0).unwrap().name),
            PathBuf::from("C:/a/report.txt")
        );
        // Size and date arrive later for the same chunk; a wrong length is ignored.
        let mut filled = vec![full("C:/a/report.txt"), full("C:/b/rep.pdf")];
        filled[1].size = 42;
        tx.send(SearchEvent::Filled {
            chunk: 0,
            entries: vec![full("x")],
        })
        .unwrap();
        tx.send(SearchEvent::Done(Ok(()))).unwrap();
        tx.send(SearchEvent::Filled {
            chunk: 0,
            entries: filled,
        })
        .unwrap();
        m.poll();
        assert_eq!(m.get(1).unwrap().size, 42);
        assert_eq!(m.state(), &LoadState::Done);
        tx.send(SearchEvent::Done(Err("gone".into()))).unwrap();
        m.poll();
        assert_eq!(m.state(), &LoadState::Failed("gone".into()));
    }

    #[test]
    fn stale_and_foreign_results_are_ignored() {
        let mut m = model();
        m.apply(ListEvent::Batch(vec![entry("b"), entry("a")]));
        let r = m.take_sort_request(Instant::now()).unwrap();
        m.apply_sort(result(&m, r.generation - 1, &[1, 0]));
        assert_eq!(shown(&m), ["b", "a"], "old generation ignored");
        let other = model();
        m.apply_sort(SortResult {
            folder_id: other.id,
            ..result(&m, r.generation, &[1, 0])
        });
        assert_eq!(shown(&m), ["b", "a"], "another folder's result ignored");
        m.apply_sort(result(&m, r.generation, &[1, 0]));
        assert_eq!(shown(&m), ["a", "b"]);
        assert!(m.fully_sorted());
    }
}
