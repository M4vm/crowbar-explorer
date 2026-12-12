//! Searching an index by name.
//!
//! - Words separated by spaces must all appear in the name, ignoring case.
//! - A word with `*` or `?` is a pattern for the whole name (`*.rs`, `img_????.jpg`).
//! - Matching runs in parallel over slot ranges. Names are case-folded as they
//!   are scanned: storing a folded copy was 4.5 ms faster per search on C:
//!   (2.37M names: 6.6 vs 11.1 ms) but cost 77 MB of memory (docs/BENCHMARKS.md).
//! - Results are ranked: exact name, name prefix, word start, anywhere (for
//!   the first plain word); then fewer folders deep; then shorter names.
//! - At most `limit` results come back, with the total count.

use crate::store::{Slot, VolumeIndex};
use crate::wtf8::{fold_str, fold_wtf8};
use memchr::memmem::Finder;
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Slots per parallel task; cancellation is checked between tasks.
const CHUNK: usize = 32 * 1024;

/// A parsed search: each word folded once.
#[derive(Debug, Clone)]
pub struct Query {
    words: Vec<Finder<'static>>,
    patterns: Vec<Vec<u8>>,
}

impl Query {
    /// Splits `text` into words. Blank text matches nothing.
    pub fn parse(text: &str) -> Self {
        let mut words = Vec::new();
        let mut patterns = Vec::new();
        for word in text.split_whitespace().map(fold_str) {
            if word.contains(['*', '?']) {
                patterns.push(word.into_bytes());
            } else {
                words.push(Finder::new(word.as_bytes()).into_owned());
            }
        }
        Self { words, patterns }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.patterns.is_empty()
    }

    /// Ranks one WTF-8 name at `depth` folders below the volume root the way
    /// [`search`] ranks index hits (lower is better), or `None` if it does not
    /// match. For searching without the index (walking a folder).
    pub fn rank_name(&self, name: &[u8], depth: usize) -> Option<u64> {
        if self.is_empty() {
            return None;
        }
        let mut folded = Vec::with_capacity(name.len());
        fold_wtf8(name, &mut folded);
        let class = self.rank(&folded)? as u64;
        let depth = depth.min(0xFFF) as u64;
        let name_len = name.len().min(0xFFFF) as u64;
        Some(class << 62 | depth << 48 | name_len << 32)
    }

    /// Whether a case-folded name matches, and how well (lower is better).
    fn rank(&self, folded: &[u8]) -> Option<Class> {
        if self.patterns.iter().any(|p| !wildcard(p, folded)) {
            return None;
        }
        let mut class = Class::Anywhere;
        for (i, word) in self.words.iter().enumerate() {
            let at = word.find(folded)?;
            if i == 0 {
                class = classify(word, folded, at);
            }
        }
        Some(class)
    }
}

/// How a name matches the first plain word. Order is rank order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum Class {
    Exact = 0,
    Prefix = 1,
    WordStart = 2,
    Anywhere = 3,
}

fn classify(word: &Finder<'_>, folded: &[u8], first: usize) -> Class {
    let needle = word.needle();
    if first == 0 {
        return if needle.len() == folded.len() {
            Class::Exact
        } else {
            Class::Prefix
        };
    }
    let starts_word = |at: usize| at == 0 || !is_word_byte(folded[at - 1]);
    if word.find_iter(folded).any(starts_word) {
        Class::WordStart
    } else {
        Class::Anywhere
    }
}

/// Letters, digits and every byte of a non-ASCII character count as word bytes.
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

/// Whole-name wildcard match: `*` is any run of characters, `?` exactly one
/// character (one UTF-8 sequence, not one byte).
fn wildcard(pattern: &[u8], name: &[u8]) -> bool {
    let char_len = |s: &[u8], at: usize| {
        1 + s[at + 1..]
            .iter()
            .take_while(|&&b| b & 0xC0 == 0x80)
            .count()
    };
    let (mut p, mut n) = (0, 0);
    // Where the last `*` was, and how much of the name it has eaten so far.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, n));
            p += 1;
        } else if p < pattern.len() && pattern[p] == b'?' {
            p += 1;
            n += char_len(name, n);
        } else if p < pattern.len() && pattern[p] == name[n] {
            p += 1;
            n += 1;
        } else if let Some((sp, sn)) = star {
            // Let the star eat one more character and try again.
            let next = sn + char_len(name, sn);
            star = Some((sp, next));
            p = sp + 1;
            n = next;
        } else {
            return false;
        }
    }
    pattern[p.min(pattern.len())..].iter().all(|&b| b == b'*')
}

/// One result: its slot and a rank to sort and merge by (lower is better).
/// Ranks from different volumes compare, so "All drives" merges by rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub slot: Slot,
    pub rank: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hits {
    /// Matches in total (within the scope), even beyond `limit`.
    pub total: usize,
    /// The best `limit` matches, best first.
    pub hits: Vec<Hit>,
}

/// Searches `ix` for `query`. With a `scope` (a folder's slot), only files
/// and folders below it count. Returns `None` if `cancel` was set meanwhile
/// (the user typed on).
///
/// The best `limit` are chosen by match class and name length first, then
/// ordered by class, depth and name length: depth costs a walk up the parents,
/// so it is computed only for the chosen ones.
pub fn search(
    ix: &VolumeIndex,
    query: &Query,
    scope: Option<Slot>,
    limit: usize,
    cancel: &AtomicBool,
) -> Option<Hits> {
    if query.is_empty() {
        return Some(Hits::default());
    }
    let count = ix.slot_count();
    let chunks: Vec<_> = (0..count.div_ceil(CHUNK))
        .into_par_iter()
        .map(|c| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let (start, end) = (c * CHUNK, ((c + 1) * CHUNK).min(count));
            let mut in_scope = Scope::new(ix, scope);
            let mut found = Vec::new();
            let mut buf = Vec::new();
            for slot in start as Slot..end as Slot {
                let Some(name) = ix.name(slot) else {
                    continue;
                };
                buf.clear();
                fold_wtf8(name, &mut buf);
                let folded = buf.as_slice();
                let Some(class) = query.rank(folded) else {
                    continue;
                };
                if slot == ix.root_slot() || !in_scope.contains(slot) {
                    continue;
                }
                found.push(pre_key(class, folded.len(), slot));
            }
            let total = found.len();
            keep_best(&mut found, limit);
            Some((total, found))
        })
        .collect();
    let mut total = 0;
    let mut best = Vec::new();
    for chunk in chunks {
        let (n, keys) = chunk?;
        total += n;
        best.extend(keys);
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    keep_best(&mut best, limit);
    let mut hits: Vec<Hit> = best
        .into_iter()
        .map(|key| {
            let slot = key as Slot;
            let class = key >> 62;
            let name_len = (key >> 32) & 0xFFFF;
            let depth = ix.depth(slot).min(0xFFF) as u64;
            Hit {
                slot,
                rank: class << 62 | depth << 48 | name_len << 32,
            }
        })
        .collect();
    hits.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| ix.name(a.slot).cmp(&ix.name(b.slot)))
    });
    Some(Hits { total, hits })
}

/// Class, name length and slot packed so that sorting keys sorts results.
fn pre_key(class: Class, name_len: usize, slot: Slot) -> u64 {
    (class as u64) << 62 | (name_len.min(0xFFFF) as u64) << 32 | u64::from(slot)
}

/// Keeps the `limit` smallest keys (unordered).
fn keep_best(keys: &mut Vec<u64>, limit: usize) {
    if keys.len() > limit {
        if limit > 0 {
            keys.select_nth_unstable(limit - 1);
        }
        keys.truncate(limit);
    }
}

/// Answers "is this slot below the scope folder?", remembering the answer for
/// every folder on the way up, so siblings cost one lookup.
struct Scope<'a> {
    ix: &'a VolumeIndex,
    folder: Option<Slot>,
    known: HashMap<Slot, bool>,
}

impl<'a> Scope<'a> {
    fn new(ix: &'a VolumeIndex, folder: Option<Slot>) -> Self {
        Self {
            ix,
            folder,
            known: HashMap::new(),
        }
    }

    fn contains(&mut self, slot: Slot) -> bool {
        let Some(folder) = self.folder else {
            return true;
        };
        let mut walked = Vec::new();
        let mut at = self.ix.parent(slot);
        let answer = loop {
            match at {
                None => break false,
                Some(p) if p == folder => break true,
                Some(p) => {
                    if let Some(&known) = self.known.get(&p) {
                        break known;
                    }
                    if walked.len() > 16_384 {
                        break false; // A parent loop in damaged data.
                    }
                    walked.push(p);
                    at = self.ix.parent(p);
                }
            }
        };
        for p in walked {
            self.known.insert(p, answer);
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Builder, JournalPos};

    const DIR: u32 = 0x10;

    #[test]
    fn single_names_rank_like_index_hits() {
        let q = Query::parse("note");
        assert!(q.rank_name(b"Note", 1) < q.rank_name(b"notes.txt", 1));
        assert!(q.rank_name(b"notes.txt", 1) < q.rank_name(b"notes.txt", 2));
        assert!(q.rank_name(b"my-note", 0) < q.rank_name(b"keynote", 0));
        assert_eq!(q.rank_name(b"other", 0), None);
        assert_eq!(Query::parse("  ").rank_name(b"x", 0), None);
        assert!(Query::parse("*.RS").rank_name(b"main.rs", 3).is_some());
    }

    #[test]
    fn wildcards_match_whole_names() {
        assert!(wildcard(b"*.rs", b"main.rs"));
        assert!(!wildcard(b"*.rs", b"main.rs.bak"));
        assert!(wildcard(b"img_????.jpg", b"img_0042.jpg"));
        assert!(!wildcard(b"img_????.jpg", b"img_042.jpg"));
        assert!(wildcard(b"a*b*c", b"axxbyyc"));
        assert!(!wildcard(b"a*b*c", b"axxbyy"));
        assert!(wildcard(b"*", b""));
        assert!(wildcard(b"**x", b"x"));
        assert!(!wildcard(b"?", b""));
        // `?` is one character, even a multi-byte one.
        assert!(wildcard("caf?".as_bytes(), "café".as_bytes()));
        assert!(wildcard("?.txt".as_bytes(), "🎉.txt".as_bytes()));
        assert!(!wildcard("??.txt".as_bytes(), "🎉.txt".as_bytes()));
    }

    #[test]
    fn queries_fold_and_split() {
        let q = Query::parse("  Report  *.PDF ");
        assert_eq!(q.words.len(), 1);
        assert_eq!(q.patterns, vec![b"*.pdf".to_vec()]);
        assert_eq!(q.rank(b"q3 report.pdf"), Some(Class::WordStart));
        assert_eq!(q.rank(b"q3 report.docx"), None);
        assert!(Query::parse("   ").is_empty());
        assert_eq!(
            Query::parse("ÄBC").rank("xäbc".as_bytes()),
            Some(Class::Anywhere)
        );
    }

    #[test]
    fn classes_rank_exact_prefix_word_anywhere() {
        let q = Query::parse("note");
        assert_eq!(q.rank(b"note"), Some(Class::Exact));
        assert_eq!(q.rank(b"notes.txt"), Some(Class::Prefix));
        assert_eq!(q.rank(b"my-notes.txt"), Some(Class::WordStart));
        assert_eq!(q.rank(b"keynote.txt"), Some(Class::Anywhere));
        // A later occurrence at a word start still counts.
        assert_eq!(q.rank(b"keynote note"), Some(Class::WordStart));
        // Only the first word ranks; the others must just be there.
        let q = Query::parse("note key");
        assert_eq!(q.rank(b"keynote"), Some(Class::Anywhere));
        assert_eq!(q.rank(b"note"), None);
    }

    /// C:\ with Users\Docs\{note.txt, my notes.txt, keynote.txt}, a folder
    /// Note, and Windows\note.
    fn index() -> VolumeIndex {
        let mut b = Builder::new(r"C:\");
        let f = |r: u64| 1 << 48 | r;
        for (frn, parent, attrs, name) in [
            (f(20), 5 | 5 << 48, DIR, "Users"),
            (f(21), f(20), DIR, "Docs"),
            (f(22), f(21), 0, "keynote.txt"),
            (f(23), f(21), 0, "my notes.txt"),
            (f(24), f(21), 0, "Note.TXT"),
            (f(25), 5 | 5 << 48, DIR, "Windows"),
            (f(26), f(25), 0, "note"),
            (f(27), f(21), 0, "unrelated.txt"),
        ] {
            b.add(frn, parent, attrs, name.encode_utf16()).unwrap();
        }
        b.finish(JournalPos::default())
    }

    fn names(ix: &VolumeIndex, hits: &Hits) -> Vec<String> {
        hits.hits
            .iter()
            .map(|h| String::from_utf8(ix.name(h.slot).unwrap().to_vec()).unwrap())
            .collect()
    }

    fn run(ix: &VolumeIndex, text: &str, scope: Option<Slot>, limit: usize) -> Hits {
        search(
            ix,
            &Query::parse(text),
            scope,
            limit,
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    #[test]
    fn results_are_ranked_and_capped() {
        let ix = index();
        let hits = run(&ix, "note", None, 10);
        assert_eq!(hits.total, 4);
        // Exact "note" first; then prefix; then word start; then anywhere.
        assert_eq!(
            names(&ix, &hits),
            ["note", "Note.TXT", "my notes.txt", "keynote.txt"]
        );
        let capped = run(&ix, "note", None, 2);
        assert_eq!(capped.total, 4);
        assert_eq!(names(&ix, &capped), ["note", "Note.TXT"]);
        assert_eq!(run(&ix, "", None, 10), Hits::default());
        assert_eq!(run(&ix, "*.txt note", None, 10).total, 3);
    }

    #[test]
    fn a_scope_keeps_only_what_is_below_it() {
        let ix = index();
        let docs = ix
            .slots()
            .find(|&s| ix.name(s) == Some(&b"Docs"[..]))
            .unwrap();
        let hits = run(&ix, "note", Some(docs), 10);
        assert_eq!(hits.total, 3);
        assert_eq!(
            names(&ix, &hits),
            ["Note.TXT", "my notes.txt", "keynote.txt"]
        );
        // The scope folder itself is not a result of its own search.
        assert_eq!(run(&ix, "docs", Some(docs), 10).total, 0);
        assert_eq!(run(&ix, "docs", None, 10).total, 1);
    }

    #[test]
    fn a_cancelled_search_returns_nothing() {
        let ix = index();
        let cancel = AtomicBool::new(true);
        assert_eq!(search(&ix, &Query::parse("note"), None, 10, &cancel), None);
    }

    #[test]
    fn ranks_merge_across_volumes() {
        let ix = index();
        let hits = run(&ix, "note", None, 10);
        let ranks: Vec<u64> = hits.hits.iter().map(|h| h.rank).collect();
        let mut sorted = ranks.clone();
        sorted.sort();
        assert_eq!(ranks, sorted);
    }
}
