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
//! numbers, so "file2" < "file10"). Elsewhere a natural, case-insensitive order
//! stands in (`push_natural_key`). Either way comparing keys is a byte compare.

use crate::format;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use crowbar_fs_engine::Entry;
use rayon::prelude::*;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::hash::Hash;
use std::io;
use std::path::Path;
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

/// How long the name keys of the last sorted folder are kept for the next sort.
/// Making them again on all threads is quick, so there is little use in more.
const KEEP_KEYS: Duration = Duration::from_secs(10);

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
                while let Some(first) = next_request(&req_rx, &mut cache, KEEP_KEYS) {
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

/// Waits for the next request; `None` once the [`SortWorker`] is gone. If none
/// comes for `keep`, the name keys are freed: one timed wait after a sort, so an
/// idle thread is not woken again.
fn next_request(
    requests: &Receiver<SortRequest>,
    cache: &mut NameKeyCache,
    keep: Duration,
) -> Option<SortRequest> {
    if cache.keys.len() > 0 {
        match requests.recv_timeout(keep) {
            Ok(req) => return Some(req),
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {
                let large = cache.keys.bytes.capacity() > 1 << 20;
                *cache = NameKeyCache::default();
                if large {
                    give_back_memory();
                }
            }
        }
    }
    requests.recv().ok()
}

/// Sorting a huge folder leaves free memory behind that glibc would keep, in
/// every thread that took part.
fn give_back_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: glibc's own function, declared as in malloc.h; it frees unused
        // pages and is safe to call at any time.
        unsafe { malloc_trim(0) };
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
    keys: NameKeys,
}

impl NameKeyCache {
    fn update(&mut self, folder_id: u64, entries: &[&Entry]) {
        if folder_id != self.folder_id || self.keys.len() > entries.len() {
            self.folder_id = folder_id;
            self.keys.clear();
        }
        self.keys.extend(&entries[self.keys.len()..]);
    }
}

/// Keys whose byte order is Explorer's name order, one after the other in one
/// buffer: a box for each would take more memory than the keys themselves.
#[derive(Default)]
struct NameKeys {
    bytes: Vec<u8>,
    /// Where each key ends (and the next one starts).
    ends: Vec<usize>,
}

impl NameKeys {
    fn len(&self) -> usize {
        self.ends.len()
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.ends.clear();
    }

    fn get(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.bytes[start..self.ends[i]]
    }

    /// The first eight bytes as a number, which orders like the keys do except
    /// that different keys can have the same start.
    fn start(&self, i: usize) -> u64 {
        let key = self.get(i);
        let mut start = [0; 8];
        let len = key.len().min(8);
        start[..len].copy_from_slice(&key[..len]);
        u64::from_be_bytes(start)
    }

    /// Adds the keys of the entries' names (their file names, for search
    /// results), made on all threads.
    fn extend(&mut self, entries: &[&Entry]) {
        let pieces: Vec<NameKeys> = entries
            .par_chunks(4096)
            .map(|entries| {
                let mut keys = NameKeys::default();
                for entry in entries {
                    push_name_key(crate::search::shown(entry), &mut keys.bytes);
                    keys.ends.push(keys.bytes.len());
                }
                keys
            })
            .collect();
        self.bytes
            .reserve(pieces.iter().map(|p| p.bytes.len()).sum());
        self.ends.reserve(entries.len());
        for piece in pieces {
            let start = self.bytes.len();
            self.bytes.extend_from_slice(&piece.bytes);
            self.ends.extend(piece.ends.iter().map(|end| start + end));
        }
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
    let asc = key.ascending;
    match key.column {
        Column::Name | Column::Relevance => sorted_by(&entries, names, asc, |_| ()),
        Column::Folder => {
            let parents = entries.iter().map(|e| crate::search::parent(&e.name));
            let folders = ranks(parents, |_, parent| name_key(parent));
            sorted_by(&entries, names, asc, |i| folders[i])
        }
        Column::Modified => sorted_by(&entries, names, asc, |i| entries[i].modified),
        Column::Type => {
            // All that `type_name` looks at.
            let kinds = entries
                .iter()
                .map(|e| (e.is_dir, e.link, Path::new(&e.name).extension()));
            let types = ranks(kinds, |i, _| format::type_name(entries[i]));
            sorted_by(&entries, names, asc, |i| types[i])
        }
        Column::Size => sorted_by(&entries, names, asc, |i| entries[i].size),
    }
}

/// The order of [`sort_order`], where `column` gives an entry's value in the
/// column. That and the start of the name are sorted along with the index: most
/// comparisons end there, and need not look up two entries all over the memory.
fn sorted_by<C: Ord + Copy + Send>(
    entries: &[&Entry],
    names: &NameKeys,
    ascending: bool,
    column: impl Fn(usize) -> C + Sync,
) -> Vec<u32> {
    let mut rows: Vec<(bool, C, u64, u32)> = (0..entries.len())
        .into_par_iter()
        .map(|i| (!entries[i].is_dir, column(i), names.start(i), i as u32))
        .collect();
    rows.par_sort_unstable_by(|a, b| {
        let ord = (a.0, a.1, a.2)
            .cmp(&(b.0, b.1, b.2))
            .then_with(|| names.get(a.3 as usize).cmp(names.get(b.3 as usize)))
            .then_with(|| a.3.cmp(&b.3));
        if ascending {
            ord
        } else {
            ord.reverse()
        }
    });
    rows.into_iter().map(|row| row.3).collect()
}

/// Each item's place in the order of `name`, equal for equal names. Many entries
/// share a type or a folder, so `name` is only made, and compared, once for each
/// different item; it also gets the index of the first of them.
fn ranks<T: Copy + Eq + Hash + Sync, N: Ord + Send>(
    items: impl Iterator<Item = T>,
    name: impl Fn(usize, T) -> N + Sync,
) -> Vec<u32> {
    let mut ids = HashMap::new();
    let mut different: Vec<(usize, T)> = Vec::new();
    let mut ranks: Vec<u32> = items
        .enumerate()
        .map(|(i, item)| {
            *ids.entry(item).or_insert_with(|| {
                different.push((i, item));
                different.len() as u32 - 1
            })
        })
        .collect();
    let mut names: Vec<(N, usize)> = (different.par_iter().enumerate())
        .map(|(id, &(i, item))| (name(i, item), id))
        .collect();
    names.par_sort_unstable();
    let mut rank_of = vec![0; names.len()];
    let mut rank = 0;
    for (i, (name, id)) in names.iter().enumerate() {
        // Two items can have one name: "jpg" and "JPG" are one type.
        if i > 0 && *name != names[i - 1].0 {
            rank += 1;
        }
        rank_of[*id] = rank;
    }
    for rank in &mut ranks {
        *rank = rank_of[*rank as usize];
    }
    ranks
}

fn name_key(name: &OsStr) -> Vec<u8> {
    let mut key = Vec::new();
    push_name_key(name, &mut key);
    key
}

/// Adds the sort key of `name` to `key`.
fn push_name_key(name: &OsStr, key: &mut Vec<u8>) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = name.encode_wide().collect();
        match win::sort_key(&wide) {
            Some(made) => key.extend_from_slice(&made),
            // Fallback keeps the order total: raw UTF-16 bytes.
            None => key.extend(wide.iter().flat_map(|c| c.to_be_bytes())),
        }
    }
    #[cfg(not(windows))]
    push_natural_key(&name.to_string_lossy(), key);
}

/// Adds a key whose byte order is the natural order of names, ignoring case
/// (portable fallback): numbers sort before text, by value, then by digit
/// count, so "a1" < "a01" < "a2" < "a10" < "ab".
///
/// The key is the name in lowercase with each number replaced by
/// - how many bytes its value takes (0 to 16),
/// - the value in those bytes, highest first,
/// - its digit count: one byte, or 255 and eight bytes.
///
/// What ends a run of text (the end of the key, or a number's first byte) is
/// thus lower than any byte that goes on with it: the few control characters
/// that are not get a `CONTROL` in front.
#[cfg(any(not(windows), test))]
fn push_natural_key(name: &str, key: &mut Vec<u8>) {
    /// Higher than a number's first byte; itself the last byte it stands before.
    const CONTROL: u8 = 17;
    let push_text = |key: &mut Vec<u8>, byte: u8| {
        if byte <= CONTROL {
            key.push(CONTROL);
        }
        key.push(byte);
    };
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(first) = c.to_digit(10) {
            let (mut value, mut digits) = (u128::from(first), 1usize);
            while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                // Over 38 digits saturates; such names are not worth more.
                value = value.saturating_mul(10).saturating_add(d.into());
                digits += 1;
                chars.next();
            }
            let unused = value.leading_zeros() as usize / 8;
            key.push(16 - unused as u8);
            key.extend_from_slice(&value.to_be_bytes()[unused..]);
            match u8::try_from(digits) {
                Ok(digits) if digits < 255 => key.push(digits),
                _ => {
                    key.push(255);
                    key.extend_from_slice(&(digits as u64).to_be_bytes());
                }
            }
        } else if c.is_ascii() {
            push_text(key, c.to_ascii_lowercase() as u8);
        } else {
            for lower in c.to_lowercase() {
                for &byte in lower.encode_utf8(&mut [0; 4]).as_bytes() {
                    push_text(key, byte);
                }
            }
        }
    }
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
    use std::cmp::Ordering;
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
            shown: None,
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
                entry("C:/zz/b.txt", false, 1, 1),
                entry("C:/aa/c.txt", false, 1, 1),
                entry("D:/a.txt", false, 1, 1),
                entry("C:/aa/Folder", true, 0, 1),
            ]
        };
        // Rank order is arrival order, folders not first.
        assert_eq!(
            sorted(results(), key(Column::Relevance, true)),
            ["C:/zz/b.txt", "C:/aa/c.txt", "D:/a.txt", "C:/aa/Folder"]
        );
        // By file name, not by full path.
        assert_eq!(
            sorted(results(), key(Column::Name, true)),
            ["C:/aa/Folder", "D:/a.txt", "C:/zz/b.txt", "C:/aa/c.txt"]
        );
        assert_eq!(
            sorted(results(), key(Column::Folder, true)),
            ["C:/aa/Folder", "C:/aa/c.txt", "C:/zz/b.txt", "D:/a.txt"]
        );
    }

    #[test]
    fn header_clicks() {
        let k = SortKey::default();
        assert_eq!(k.clicked(Column::Name), key(Column::Name, false));
        assert_eq!(k.clicked(Column::Size), key(Column::Size, true));
    }

    /// Numbers below the one asked for, the same ones in each run.
    fn random_numbers() -> impl FnMut(usize) -> usize {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        move |below| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) as usize % below
        }
    }

    fn natural_key(name: &str) -> Vec<u8> {
        let mut key = Vec::new();
        push_natural_key(name, &mut key);
        key
    }

    #[test]
    fn natural_key_order() {
        let mut names = ["a10", "a2", "B1", "a01", "a1", "ab", "a"];
        names.sort_by_key(|n| natural_key(n));
        assert_eq!(names, ["a", "a1", "a01", "a2", "a10", "ab", "B1"]);
    }

    /// The order the byte keys stand for, spelled out: a name as runs of text
    /// (lowercased) and numbers.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum NaturalPart {
        Number { value: u128, digits: usize },
        Text(String),
    }

    fn natural_parts(name: &str) -> Vec<NaturalPart> {
        let mut parts = Vec::new();
        let mut chars = name.chars().peekable();
        while let Some(&c) = chars.peek() {
            if c.is_ascii_digit() {
                let mut digits = String::new();
                while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                    digits.push(d);
                    chars.next();
                }
                parts.push(NaturalPart::Number {
                    value: digits.parse().unwrap_or(u128::MAX),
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
        parts
    }

    #[test]
    fn natural_keys_order_like_natural_parts() {
        let same_order = |names: &[String]| {
            let keys: Vec<_> = names.iter().map(|n| natural_key(n)).collect();
            let parts: Vec<_> = names.iter().map(|n| natural_parts(n)).collect();
            for (a, b) in (0..names.len()).flat_map(|a| (0..a).map(move |b| (a, b))) {
                let (ours, right) = (keys[a].cmp(&keys[b]), parts[a].cmp(&parts[b]));
                assert_eq!(ours, right, "{:?} and {:?}", names[a], names[b]);
            }
        };

        // Around the largest value, and digit counts that need more than a byte.
        let max = u128::MAX.to_string();
        let mut names = vec![max.replace("455", "454"), max.replace("455", "456")];
        for n in [1, 2, 37, 38, 39, 40, 254, 255, 256, 257, 512, 70_000] {
            names.extend(["0", "9"].map(|digit| digit.repeat(n)));
            names.push("0".repeat(n) + "7");
            names.push("0".repeat(n) + &max);
        }
        names.extend(
            "255 256 65535 65536 a ß ẞ k \u{212a} ς σ Σ \u{fffd}"
                .split(' ')
                .map(String::from),
        );
        names.extend(names.clone().iter().map(|n| format!("a{n}b")));
        names.push(max);
        same_order(&names);

        let chars: Vec<char> = "001199aAbBzZ .-_\0\u{1}\u{2}\u{10}\u{11}\u{12}\u{1f}éÉİΣ日😀٣"
            .chars()
            .collect();
        let mut random = random_numbers();
        for _ in 0..200 {
            let mut names = vec![String::new()];
            for _ in 0..80 {
                // Each goes on where another one, or a part of it, stops.
                let other = &names[random(names.len())];
                let keep = random(other.chars().count() + 1);
                let mut name: String = other.chars().take(keep).collect();
                name.extend((0..random(6)).map(|_| chars[random(chars.len())]));
                names.push(name);
            }
            same_order(&names);
        }
    }

    /// The order of [`sort_order`] spelled out: folders first, then the column,
    /// then the name, then as they arrived.
    #[test]
    fn every_column_orders_like_comparing_entries() {
        let mut random = random_numbers();
        let mut one_of = |all: &str| {
            let all: Vec<&str> = all.split('|').collect();
            all[random(all.len())].to_string()
        };
        let names: Vec<String> = (0..3_000)
            .map(|_| {
                one_of("/a|/A|/a2|/a10|/a 1|/b/c")
                    + "/"
                    + &one_of("x|X|photo|Photo 2|photo 10|long name 7|long name 12||é")
                    + &one_of("|.|.txt|.TXT|.jpg|.é|.É|.tar.gz")
            })
            .collect();
        let entries: Vec<Entry> = names
            .iter()
            .map(|name| {
                let at = Duration::new(random(3) as u64, random(3) as u32);
                Entry {
                    is_dir: random(4) == 0,
                    link: random(4) == 0,
                    size: [0, 1, 256, u64::MAX][random(4)],
                    modified: match random(4) {
                        0 => None,
                        1 => SystemTime::UNIX_EPOCH.checked_sub(at),
                        _ => Some(SystemTime::UNIX_EPOCH + at),
                    },
                    ..entry(name, false, 0, 0)
                }
            })
            .collect();
        let chunks: Vec<Arc<[Entry]>> = entries.chunks(700).map(|c| c.into()).collect();
        let folder = |e: &Entry| name_key(crate::search::parent(&e.name));
        for column in [
            Column::Name,
            Column::Folder,
            Column::Modified,
            Column::Type,
            Column::Size,
        ] {
            let mut expected: Vec<u32> = (0..entries.len() as u32).collect();
            expected.sort_by(|&a, &b| {
                let (a, b) = (&entries[a as usize], &entries[b as usize]);
                let by_column = match column {
                    Column::Name | Column::Relevance => Ordering::Equal,
                    Column::Folder => folder(a).cmp(&folder(b)),
                    Column::Modified => a.modified.cmp(&b.modified),
                    Column::Type => format::type_name(a).cmp(&format::type_name(b)),
                    Column::Size => a.size.cmp(&b.size),
                };
                let name = |e: &Entry| name_key(crate::search::leaf(&e.name));
                (b.is_dir.cmp(&a.is_dir))
                    .then(by_column)
                    .then_with(|| name(a).cmp(&name(b)))
            });
            let mut cache = NameKeyCache::default();
            let up = sort_order(&chunks, key(column, true), 1, &mut cache);
            assert!(up == expected, "{column:?}");
            expected.reverse();
            let down = sort_order(&chunks, key(column, false), 1, &mut cache);
            assert!(down == expected, "{column:?}, descending");
        }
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
        assert_eq!(cache.keys.get(0), name_key(&b.name));
    }

    /// Keys made in several goes, and in several pieces, are each entry's own.
    #[test]
    fn keys_stay_with_their_entries() {
        let entries: Vec<Entry> = (0..10_000)
            .map(|i| entry(&format!("{}{i}", "x".repeat(i % 7)), false, 0, 0))
            .collect();
        let entries: Vec<&Entry> = entries.iter().collect();
        let mut cache = NameKeyCache::default();
        for loaded in [1, 2, 5_000, 5_000, 10_000] {
            cache.update(1, &entries[..loaded]);
            assert_eq!(cache.keys.len(), loaded);
        }
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(cache.keys.get(i), name_key(&entry.name));
        }
    }

    #[test]
    fn keys_are_freed_when_no_sort_follows() {
        let chunks: Vec<Arc<[Entry]>> = vec![sample().into()];
        let alive = Arc::new(());
        let req = || SortRequest {
            folder_id: 1,
            generation: 1,
            chunks: chunks.clone(),
            key: SortKey::default(),
            alive: Arc::downgrade(&alive),
        };
        let (requests, waiting) = crossbeam_channel::unbounded();
        let mut cache = NameKeyCache::default();
        let before = sort_order(&chunks, SortKey::default(), 1, &mut cache);

        // A request in time finds the keys still there.
        requests.send(req()).unwrap();
        assert!(next_request(&waiting, &mut cache, Duration::from_secs(60)).is_some());
        assert_eq!(cache.keys.len(), 5);

        // One that comes late does not, and is answered all the same.
        let late = req();
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            requests.send(late).unwrap();
        });
        assert!(next_request(&waiting, &mut cache, Duration::from_millis(1)).is_some());
        assert_eq!((cache.keys.len(), cache.keys.bytes.capacity()), (0, 0));
        let again = sort_order(&chunks, SortKey::default(), 1, &mut cache);
        assert_eq!(again, before);

        // The worker is gone: no waiting for the time to pass.
        sender.join().unwrap();
        assert!(next_request(&waiting, &mut cache, Duration::from_secs(60)).is_none());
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
