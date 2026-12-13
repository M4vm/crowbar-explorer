//! Sorting off the UI thread.
//!
//! The UI sends a [`SortRequest`] (a snapshot of the folder's chunks, which costs a
//! few `Arc` clones) to one long-lived worker thread. Several folder models can
//! have a request queued at once (the shown folder and its background refresh).
//! The worker keeps the newest request per model, skips models that were
//! dropped, computes a permutation with rayon, and sends it back tagged with the
//! request's generation, so the UI can ignore results that are stale.
//!
//! Name order matches Explorer: on Windows, sort keys come from `LCMapStringEx`
//! with `SORT_DIGITSASNUMBERS | NORM_IGNORECASE` (the user's locale, digits as
//! numbers, so "file2" < "file10"), and comparing keys is a byte compare.
//! Elsewhere a natural, case-insensitive compare stands in.

use crate::format;
use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::Entry;
use rayon::prelude::*;
use std::cmp::Ordering;
use std::io;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Name,
    /// Search results: the folder an item is in.
    Folder,
    Modified,
    Type,
    Size,
    /// Search results: as ranked (arrival order). No header shows it.
    Relevance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortKey {
    pub column: Column,
    pub ascending: bool,
}

impl Default for SortKey {
    fn default() -> Self {
        Self {
            column: Column::Name,
            ascending: true,
        }
    }
}

impl SortKey {
    /// What a click on `column`'s header does: flip the direction of the current
    /// column, or sort a new column ascending.
    pub fn clicked(self, column: Column) -> Self {
        if self.column == column {
            Self {
                ascending: !self.ascending,
                ..self
            }
        } else {
            Self {
                column,
                ascending: true,
            }
        }
    }
}

pub struct SortRequest {
    /// Which folder the chunks belong to; the worker's name-key cache is per folder.
    pub folder_id: u64,
    pub generation: u64,
    pub chunks: Vec<Arc<[Entry]>>,
    pub key: SortKey,
    /// Dead once the model that asked is dropped: then the sort is skipped.
    pub alive: Weak<()>,
}

pub struct SortResult {
    pub folder_id: u64,
    pub generation: u64,
    /// Flat entry indices in display order. Covers exactly the entries in the
    /// request's chunks, which are always the first `order.len()` entries.
    pub order: Arc<[u32]>,
    /// The inverse of `order`: the display row of each flat index.
    pub rows: Arc<[u32]>,
    pub took: Duration,
}

/// The inverse permutation: `rows[order[r]] == r`.
pub fn invert(order: &[u32]) -> Arc<[u32]> {
    let mut rows = vec![0u32; order.len()];
    for (row, &flat) in order.iter().enumerate() {
        // Both fit in u32: a folder has fewer than 2^32 entries.
        rows[flat as usize] = row as u32;
    }
    rows.into()
}

/// The sort thread. Dropping it ends the thread once its current sort is done.
pub struct SortWorker {
    requests: Sender<SortRequest>,
    results: Receiver<SortResult>,
}

impl SortWorker {
    /// `notify` runs on the worker after each result is sent (to wake the UI).
    pub fn spawn(notify: impl Fn() + Send + 'static) -> io::Result<Self> {
        let (req_tx, req_rx) = crossbeam_channel::unbounded::<SortRequest>();
        let (res_tx, res_rx) = crossbeam_channel::unbounded();
        thread::Builder::new()
            .name("crowbar-sort".into())
            .spawn(move || {
                let mut cache = NameKeyCache::default();
                // Ends when the SortWorker (the sender) is dropped.
                while let Ok(first) = req_rx.recv() {
                    let mut queue = vec![first];
                    queue.extend(req_rx.try_iter());
                    for req in newest_per_folder(queue) {
                        let start = Instant::now();
                        let order = sort_order(&req.chunks, req.key, req.folder_id, &mut cache);
                        let rows = invert(&order);
                        let result = SortResult {
                            folder_id: req.folder_id,
                            generation: req.generation,
                            order: order.into(),
                            rows,
                            took: start.elapsed(),
                        };
                        if res_tx.send(result).is_err() {
                            return;
                        }
                        notify();
                    }
                }
            })?;
        Ok(Self {
            requests: req_tx,
            results: res_rx,
        })
    }

    pub fn request(&self, req: SortRequest) {
        // Fails only if the thread is gone, and then there is nobody to sort.
        let _ = self.requests.send(req);
    }

    /// Every finished result since the last call (for any model). Never blocks.
    pub fn try_results(&self) -> impl Iterator<Item = SortResult> + '_ {
        self.results.try_iter()
    }
}

/// The requests worth doing, in arrival order: the newest per folder model,
/// and none for models that no longer exist.
fn newest_per_folder(queue: Vec<SortRequest>) -> Vec<SortRequest> {
    let mut keep: Vec<SortRequest> = Vec::with_capacity(queue.len());
    for req in queue {
        if req.alive.strong_count() == 0 {
            continue;
        }
        match keep.iter_mut().find(|k| k.folder_id == req.folder_id) {
            Some(older) => *older = req,
            None => keep.push(req),
        }
    }
    keep
}

/// Name sort keys for one folder, computed once per entry: entries are
/// append-only, so a re-sort while streaming only computes keys for new ones.
#[derive(Default)]
struct NameKeyCache {
    folder_id: u64,
    keys: Vec<NameKey>,
}

impl NameKeyCache {
    fn update(&mut self, folder_id: u64, entries: &[&Entry]) {
        if folder_id != self.folder_id || self.keys.len() > entries.len() {
            self.folder_id = folder_id;
            self.keys.clear();
        }
        let start = self.keys.len();
        self.keys
            .par_extend(entries[start..].par_iter().map(|e| NameKey::new(e)));
    }
}

/// Computes the display order of all entries in `chunks` for `key`.
///
/// Folders come first, then the column's order, then name, then arrival order
/// (so the result is deterministic). Descending reverses the whole list,
/// folders included, like Explorer.
fn sort_order(
    chunks: &[Arc<[Entry]>],
    key: SortKey,
    folder_id: u64,
    cache: &mut NameKeyCache,
) -> Vec<u32> {
    let entries: Vec<&Entry> = chunks.iter().flat_map(|c| c.iter()).collect();
    if key.column == Column::Relevance {
        return (0..entries.len() as u32).collect();
    }
    cache.update(folder_id, &entries);
    let names = &cache.keys;
    let types: Vec<String> = match key.column {
        Column::Type => entries.iter().map(|e| format::type_name(e)).collect(),
        _ => Vec::new(),
    };
    let folders: Vec<NameKey> = match key.column {
        Column::Folder => entries
            .par_iter()
            .map(|e| NameKey::of(crate::search::parent(&e.name)))
            .collect(),
        _ => Vec::new(),
    };
    let column_cmp = |a: usize, b: usize| -> Ordering {
        let (ea, eb) = (entries[a], entries[b]);
        match key.column {
            Column::Name | Column::Relevance => Ordering::Equal,
            Column::Folder => folders[a].cmp(&folders[b]),
            Column::Modified => ea.modified.cmp(&eb.modified),
            Column::Type => types[a].cmp(&types[b]),
            Column::Size => ea.size.cmp(&eb.size),
        }
    };
    let mut order: Vec<u32> = (0..entries.len() as u32).collect();
    order.par_sort_unstable_by(|&a, &b| {
        let (a, b) = (a as usize, b as usize);
        let ord = entries[b]
            .is_dir
            .cmp(&entries[a].is_dir)
            .then_with(|| column_cmp(a, b))
            .then_with(|| names[a].cmp(&names[b]))
            .then_with(|| a.cmp(&b));
        if key.ascending {
            ord
        } else {
            ord.reverse()
        }
    });
    order
}

/// A precomputed key whose plain `Ord` is Explorer's name order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct NameKey(
    #[cfg(windows)] Box<[u8]>,
    #[cfg(not(windows))] Box<[NaturalPart]>,
);

impl NameKey {
    /// The key of an entry's name (its file name, for search results).
    fn new(entry: &Entry) -> Self {
        Self::of(crate::search::leaf(&entry.name))
    }

    fn of(name: &std::ffi::OsStr) -> Self {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            let wide: Vec<u16> = name.encode_wide().collect();
            Self(win::sort_key(&wide).unwrap_or_else(|| {
                // Fallback keeps the order total: raw UTF-16 bytes.
                wide.iter().flat_map(|c| c.to_be_bytes()).collect()
            }))
        }
        #[cfg(not(windows))]
        {
            Self(natural_parts(&name.to_string_lossy()))
        }
    }
}

/// One run of a name split for natural ordering: text (lowercased) or a number.
/// Numbers sort before text, and compare by value, then by digit count, so
/// "a1" < "a01" < "a2" < "a10" < "ab".
#[cfg(any(not(windows), test))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum NaturalPart {
    Number { value: u128, digits: usize },
    Text(String),
}

/// Splits a name into lowercase text runs and number runs (portable fallback).
#[cfg(any(not(windows), test))]
pub fn natural_parts(name: &str) -> Box<[NaturalPart]> {
    let mut parts = Vec::new();
    let mut chars = name.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            let mut digits = String::new();
            while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                digits.push(d);
                chars.next();
            }
            // Over 38 digits saturates; such names are not worth more.
            let value = digits.parse().unwrap_or(u128::MAX);
            parts.push(NaturalPart::Number {
                value,
                digits: digits.len(),
            });
        } else {
            let mut text = String::new();
            while let Some(&t) = chars.peek().filter(|t| !t.is_ascii_digit()) {
                text.extend(t.to_lowercase());
                chars.next();
            }
            parts.push(NaturalPart::Text(text));
        }
    }
    parts.into_boxed_slice()
}

#[cfg(windows)]
mod win {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::Globalization::{
        LCMapStringEx, LCMAP_SORTKEY, NORM_IGNORECASE, SORT_DIGITSASNUMBERS,
    };

    /// Windows' collation sort key for `name` in the user's locale. Comparing two
    /// keys bytewise gives the same order as `CompareStringEx` with the same
    /// flags. CPU only: no disk or registry access per call.
    pub fn sort_key(name: &[u16]) -> Option<Box<[u8]>> {
        if name.is_empty() {
            return Some(Box::new([]));
        }
        // Most names fit here; long ones (a 255-character name can need well
        // over 512 bytes) ask for the size and use the heap.
        let mut buf = [0u16; 512];
        if let Some(key) = map(name, Some(&mut buf)) {
            return Some(key);
        }
        let needed = usize::try_from(map_len(name, None))
            .ok()
            .filter(|&n| n > 0)?;
        // One u16 per byte needed: the binding reports `needed` bytes of room
        // (see `map_len`) while the buffer holds twice that.
        let mut heap = vec![0u16; needed];
        map(name, Some(&mut heap))
    }

    /// The sort key written into `buf`, or `None` if it does not fit.
    fn map(name: &[u16], buf: Option<&mut [u16]>) -> Option<Box<[u8]>> {
        let buf = buf?;
        let len = usize::try_from(map_len(name, Some(buf)))
            .ok()
            .filter(|&n| n > 0)?;
        let bytes: Vec<u8> = buf.iter().flat_map(|c| c.to_ne_bytes()).take(len).collect();
        Some(bytes.into_boxed_slice())
    }

    /// `LCMapStringEx` with `LCMAP_SORTKEY`: bytes written into `buf`, or the
    /// bytes needed when `buf` is `None`; 0 on failure (including "too small").
    ///
    /// With LCMAP_SORTKEY the destination length is in bytes, but the binding
    /// takes a u16 slice and passes its element count, so it reports half the
    /// real room. That is safe: the API never writes more than it was told.
    fn map_len(name: &[u16], buf: Option<&mut [u16]>) -> i32 {
        let flags = LCMAP_SORTKEY | NORM_IGNORECASE.0 | SORT_DIGITSASNUMBERS.0;
        // SAFETY: `name` and `buf` are valid slices whose lengths the binding
        // passes along; a null locale means the user's default; no version info,
        // reserved pointer or sort handle is used.
        unsafe { LCMapStringEx(PCWSTR::null(), flags, name, buf, None, None, LPARAM(0)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn entry(name: &str, is_dir: bool, size: u64, age_secs: u64) -> Entry {
        Entry {
            name: name.into(),
            is_dir,
            size,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 - age_secs)),
            hidden: false,
            link: false,
            cloud: false,
        }
    }

    fn sorted(entries: Vec<Entry>, key: SortKey) -> Vec<String> {
        let chunks: Vec<Arc<[Entry]>> = vec![entries.clone().into()];
        let order = sort_order(&chunks, key, 1, &mut NameKeyCache::default());
        order
            .iter()
            .map(|&i| entries[i as usize].name.to_string_lossy().into_owned())
            .collect()
    }

    fn key(column: Column, ascending: bool) -> SortKey {
        SortKey { column, ascending }
    }

    fn sample() -> Vec<Entry> {
        vec![
            entry("file10.txt", false, 300, 30),
            entry("File2.txt", false, 100, 10),
            entry("zeta", true, 0, 50),
            entry("alpha", true, 0, 5),
            entry("file1.png", false, 200, 20),
        ]
    }

    #[test]
    fn name_order_is_natural_with_folders_first() {
        assert_eq!(
            sorted(sample(), key(Column::Name, true)),
            ["alpha", "zeta", "file1.png", "File2.txt", "file10.txt"]
        );
        // Descending reverses everything, folders included.
        assert_eq!(
            sorted(sample(), key(Column::Name, false)),
            ["file10.txt", "File2.txt", "file1.png", "zeta", "alpha"]
        );
    }

    #[test]
    fn other_columns_then_name() {
        assert_eq!(
            sorted(sample(), key(Column::Size, true)),
            ["alpha", "zeta", "File2.txt", "file1.png", "file10.txt"]
        );
        // Newest first when descending; folders go last.
        assert_eq!(
            sorted(sample(), key(Column::Modified, false)),
            ["File2.txt", "file1.png", "file10.txt", "alpha", "zeta"]
        );
        // PNG before TXT; same type falls back to name.
        assert_eq!(
            sorted(sample(), key(Column::Type, true)),
            ["alpha", "zeta", "file1.png", "File2.txt", "file10.txt"]
        );
    }

    #[test]
    fn search_results_sort_by_file_name_folder_or_rank() {
        let results = || {
            vec![
                entry(r"C:\zz\b.txt", false, 1, 1),
                entry(r"C:\aa\c.txt", false, 1, 1),
                entry(r"D:\a.txt", false, 1, 1),
                entry(r"C:\aa\Folder", true, 0, 1),
            ]
        };
        // Rank order is arrival order, folders not first.
        assert_eq!(
            sorted(results(), key(Column::Relevance, true)),
            [r"C:\zz\b.txt", r"C:\aa\c.txt", r"D:\a.txt", r"C:\aa\Folder"]
        );
        // By file name, not by full path.
        assert_eq!(
            sorted(results(), key(Column::Name, true)),
            [r"C:\aa\Folder", r"D:\a.txt", r"C:\zz\b.txt", r"C:\aa\c.txt"]
        );
        assert_eq!(
            sorted(results(), key(Column::Folder, true)),
            [r"C:\aa\Folder", r"C:\aa\c.txt", r"C:\zz\b.txt", r"D:\a.txt"]
        );
    }

    #[test]
    fn header_clicks() {
        let k = SortKey::default();
        assert_eq!(k.clicked(Column::Name), key(Column::Name, false));
        assert_eq!(k.clicked(Column::Size), key(Column::Size, true));
    }

    #[test]
    fn natural_parts_order() {
        let mut names = ["a10", "a2", "B1", "a01", "a1", "ab", "a"];
        names.sort_by_key(|n| natural_parts(n));
        assert_eq!(names, ["a", "a1", "a01", "a2", "a10", "ab", "B1"]);
    }

    #[test]
    fn cache_grows_with_streaming_and_resets_per_folder() {
        let mut cache = NameKeyCache::default();
        let a = entry("a", false, 0, 0);
        let b = entry("b", false, 0, 0);
        cache.update(7, &[&a]);
        cache.update(7, &[&a, &b]);
        assert_eq!(cache.keys.len(), 2);
        cache.update(8, &[&b]);
        assert_eq!((cache.folder_id, cache.keys.len()), (8, 1));
        assert_eq!(cache.keys[0], NameKey::new(&b));
    }

    #[test]
    fn worker_returns_the_newest_request() {
        let worker = SortWorker::spawn(|| {}).unwrap();
        let chunks: Vec<Arc<[Entry]>> = vec![sample().into()];
        let alive = Arc::new(());
        for generation in 1..=3 {
            worker.request(SortRequest {
                folder_id: 1,
                generation,
                chunks: chunks.clone(),
                key: SortKey::default(),
                alive: Arc::downgrade(&alive),
            });
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last = 0;
        while last != 3 {
            assert!(Instant::now() < deadline, "no result for generation 3");
            for r in worker.try_results() {
                assert_eq!(r.order.len(), 5);
                last = r.generation;
            }
            thread::yield_now();
        }
    }

    /// Two models with requests queued together both get their answer (a
    /// refresh sorting in the background must not starve the shown folder),
    /// and a dropped model's request is skipped.
    #[test]
    fn queued_requests_keep_one_per_live_folder() {
        let chunks: Vec<Arc<[Entry]>> = vec![sample().into()];
        let (a, b) = (Arc::new(()), Arc::new(()));
        let gone = Arc::new(());
        let req = |folder_id, generation, alive: &Arc<()>| SortRequest {
            folder_id,
            generation,
            chunks: chunks.clone(),
            key: SortKey::default(),
            alive: Arc::downgrade(alive),
        };
        let queue = vec![
            req(1, 1, &a),
            req(2, 1, &b),
            req(3, 1, &gone),
            req(1, 2, &a),
        ];
        drop(gone);
        let kept: Vec<(u64, u64)> = newest_per_folder(queue)
            .iter()
            .map(|r| (r.folder_id, r.generation))
            .collect();
        assert_eq!(kept, [(1, 2), (2, 1)]);
    }

    /// The Windows sort keys must order names exactly like Explorer does.
    #[cfg(windows)]
    #[test]
    fn sort_keys_match_str_cmp_logical() {
        #[link(name = "shlwapi")]
        extern "system" {
            fn StrCmpLogicalW(a: *const u16, b: *const u16) -> i32;
        }
        let names: Vec<String> = [
            "file1",
            "file2",
            "file10",
            "File10",
            "file010",
            "file01",
            "file",
            "file-1",
            "file_1",
            "file 1",
            "file.1",
            "fileA",
            "filea",
            "fileb",
            "Ärger",
            "arger",
            "zebra",
            "Zebra",
            "école",
            "ecole",
            "Ecole",
            "x9y",
            "x10y",
            "x9y2",
            "x9y10",
            "10",
            "9",
            "0009",
            "1.5",
            "1.10",
            "a b",
            "ab",
            "a-b",
            "a'b",
            "日本",
            "中文",
            "δέλτα",
            "~tmp",
            "#hash",
            "_under",
            "(paren)",
            "[bracket]",
            "!bang",
            "Ñandu",
            "nandu",
            "001a",
            "1a",
            "a0",
            "a00",
            "a000",
            "v1.2.3",
            "v1.10.0",
            "v1.2.10",
            "IMG_0001.JPG",
            "img_0002.jpg",
            "IMG_0010.JPG",
            "report final",
            "report-final",
            "reportfinal",
        ]
        .iter()
        .map(|s| s.to_string())
        .chain([
            // Names near NTFS's 255-character limit need long sort keys.
            format!("{}2", "x".repeat(250)),
            format!("{}10", "x".repeat(250)),
            format!("{}1", "É".repeat(254)),
            "é".repeat(255),
            "日本".repeat(127),
            format!("{} 7", "Ñandu ".repeat(41)),
        ])
        .collect();
        let wide: Vec<Vec<u16>> = names
            .iter()
            .map(|n| n.encode_utf16().chain([0]).collect())
            .collect();
        let keys: Vec<Box<[u8]>> = wide
            .iter()
            .map(|w| win::sort_key(&w[..w.len() - 1]).unwrap())
            .collect();
        let mut mismatches = Vec::new();
        for i in 0..names.len() {
            for j in 0..names.len() {
                // SAFETY: both strings are NUL-terminated and outlive the call.
                let logical = unsafe { StrCmpLogicalW(wide[i].as_ptr(), wide[j].as_ptr()) };
                let ours = keys[i].cmp(&keys[j]) as i32;
                if logical.signum() != ours {
                    mismatches.push(format!(
                        "{:?} vs {:?}: logical {logical}, key {ours}",
                        names[i], names[j]
                    ));
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "{} mismatches:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }
}
