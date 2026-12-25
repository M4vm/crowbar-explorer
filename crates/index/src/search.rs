//! Searching an index by name.
//!
//! - Words separated by spaces must all appear in the name, ignoring case.
//! - A word with `*` or `?` is a pattern for the whole name (`*.rs`, `img_????.jpg`).
//! - Matching runs in parallel over slot ranges. Names are case-folded as they
//!   are scanned: storing a folded copy was 4.5 ms faster per search on C:
//!   (2.37M names: 6.6 vs 11.1 ms) but cost 77 MB of memory (docs/BENCHMARKS.md).
//! - A name that lacks a word but has its letters in order still matches,
//!   fuzzily ("crwexp" finds "crowbar-explorer"; [`crate::fuzzy`]).
//! - Results are ranked: exact name, name prefix, word start, anywhere (for
//!   the first plain word), fuzzy (by score); then fewer folders deep; then
//!   shorter names.
//! - At most `limit` results come back, with the total count.
//! - A [`Filter`] narrows a search, or is one by itself. Without a plain word
//!   names say nothing about which are best: the largest come first when
//!   filtering by size, the newest otherwise (folders have no date: by name).

use crate::filter::Filter;
use crate::store::{Slot, VolumeIndex, UNREAD};
use crate::wtf8::{fold_str, fold_wtf8};
use memchr::memmem::Finder;
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Slots per parallel task; cancellation is checked between tasks.
const CHUNK: usize = 32 * 1024;

/// A parsed search: each word folded once, and what else must be true.
#[derive(Debug, Clone)]
pub struct Query {
    words: Vec<Finder<'static>>,
    patterns: Vec<Pattern>,
    /// The words again, for fuzzy matching when one is not in a name.
    fuzzy: Vec<Vec<u8>>,
    /// Whether anything is filtered out: most searches need not ask.
    filters: bool,
    filter: Filter,
}

impl Query {
    /// Splits `text` into words. Blank text matches nothing. Filters in it
    /// are words too: [`crate::filter::parse`] takes them out.
    pub fn parse(text: &str) -> Self {
        let mut words = Vec::new();
        let mut patterns = Vec::new();
        for word in text.split_whitespace().map(fold_str) {
            if word.contains(['*', '?']) {
                patterns.push(Pattern::new(word.into_bytes()));
            } else {
                words.push(Finder::new(word.as_bytes()).into_owned());
            }
        }
        let fuzzy = words.iter().map(|w| w.needle().to_vec()).collect();
        Self {
            words,
            patterns,
            fuzzy,
            filters: false,
            filter: Filter::default(),
        }
    }

    /// The same search, of what `filter` lets through. A blank one then
    /// matches everything that passes.
    pub fn with_filter(self, filter: Filter) -> Self {
        Self {
            filters: !filter.is_empty(),
            filter,
            ..self
        }
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    pub fn is_empty(&self) -> bool {
        !self.filters && !self.has_names()
    }

    /// Whether names are looked at, not only the filter.
    fn has_names(&self) -> bool {
        !self.words.is_empty() || !self.patterns.is_empty()
    }

    fn order(&self) -> Order {
        if !self.words.is_empty() || !self.filters {
            Order::Name
        } else if self.filter.size.is_some() {
            Order::Largest
        } else if self.filter.folders {
            Order::Name
        } else {
            Order::Newest
        }
    }

    /// Whether the item in `slot` passes the filter.
    fn lets_through(&self, ix: &VolumeIndex, slot: Slot, name: &[u8]) -> bool {
        // A folder that could not be read has a total that is not known.
        let known = |attributes: u32| attributes & UNREAD == 0;
        let size = || {
            ix.size(slot)
                .filter(|_| ix.attributes(slot).is_some_and(known))
        };
        self.filter
            .matches(name, ix.is_dir(slot), size(), ix.modified(slot))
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
        let class = self.rank(&folded)?;
        Some(rank_key(class, depth, name.len()))
    }

    /// Whether a WTF-8 name holds every word as typed (and fits every
    /// pattern): no letters-in-order matches. No words match every name. For
    /// narrowing a list on screen, where a loose match looks like a mistake.
    /// `folded` is room to work in, kept between names.
    pub fn holds(&self, name: &[u8], folded: &mut Vec<u8>) -> bool {
        if !self.has_names() {
            return true;
        }
        folded.clear();
        fold_wtf8(name, folded);
        self.patterns.iter().all(|p| p.fits(folded))
            && self.words.iter().all(|w| w.find(folded).is_some())
    }

    /// False if a name, not folded yet, cannot fit every pattern.
    fn may_fit(&self, name: &[u8]) -> bool {
        self.patterns.iter().all(|p| p.may_fit(name))
    }

    /// Whether a case-folded name matches, and how well (lower is better).
    fn rank(&self, folded: &[u8]) -> Option<Class> {
        if self.patterns.iter().any(|p| !p.fits(folded)) {
            return None;
        }
        // Every match has each word's letters in order, and most names fail
        // that on the first letter: checking it first is faster.
        for word in &self.fuzzy {
            crate::fuzzy::window(word, folded)?;
        }
        let mut class = Class::Anywhere;
        for (i, word) in self.words.iter().enumerate() {
            let Some(at) = word.find(folded) else {
                return self.fuzzy(folded);
            };
            if i == 0 {
                class = classify(word, folded, at);
            }
        }
        Some(class)
    }

    /// Every word's letters in order: a fuzzy match, below all the others.
    fn fuzzy(&self, folded: &[u8]) -> Option<Class> {
        let score = crate::fuzzy::score_words(&self.fuzzy, folded)?;
        Some(Class::Fuzzy(score))
    }
}

/// A word with `*` or `?`: a pattern for the whole name.
#[derive(Debug, Clone)]
struct Pattern {
    all: Vec<u8>,
    /// What follows the last `*` or `?`: every match ends with it, which
    /// is quick to see (`*.rs`).
    end: Vec<u8>,
    rest: Rest,
}

/// What is to be looked at besides the end.
#[derive(Debug, Clone)]
enum Rest {
    /// Nothing: `*` and the end.
    Nothing,
    /// `*text*`.
    Within(Box<Finder<'static>>),
    Whole,
}

impl Pattern {
    fn new(all: Vec<u8>) -> Self {
        let is_wild = |b: &u8| matches!(b, b'*' | b'?');
        let wild = all.iter().rposition(is_wild);
        let end = all[wild.map_or(0, |at| at + 1)..].to_vec();
        let rest = match all.as_slice() {
            [b'*', ..] if wild == Some(0) => Rest::Nothing,
            [b'*', text @ .., b'*'] if !text.iter().any(is_wild) => {
                Rest::Within(Box::new(Finder::new(text).into_owned()))
            }
            _ => Rest::Whole,
        };
        Self { all, end, rest }
    }

    /// Whether a case-folded name fits.
    fn fits(&self, folded: &[u8]) -> bool {
        folded.ends_with(&self.end)
            && match &self.rest {
                Rest::Nothing => true,
                Rest::Within(text) => text.find(folded).is_some(),
                Rest::Whole => wildcard(&self.all, folded),
            }
    }

    /// False if a name, not folded yet, cannot fit. Names are folded letter by
    /// letter, so an ASCII end stays the end; what others become is not known.
    fn may_fit(&self, name: &[u8]) -> bool {
        let Some(at) = name.len().checked_sub(self.end.len()) else {
            return true;
        };
        let end = &name[at..];
        end.eq_ignore_ascii_case(&self.end) || !end.is_ascii()
    }
}

/// Which matches come first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    /// How well the name matches.
    Name,
    Largest,
    Newest,
}

/// How a name matches the first plain word, or a fuzzy match's score.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Exact,
    Prefix,
    WordStart,
    Anywhere,
    /// Not every word is in the name, but their letters are, in order.
    Fuzzy(i32),
}

impl Class {
    /// The top bits of a rank: the class, then (fuzzy) the score, best
    /// lowest.
    fn bits(self) -> u64 {
        let (class, penalty) = match self {
            Class::Exact => (0, 0),
            Class::Prefix => (1, 0),
            Class::WordStart => (2, 0),
            Class::Anywhere => (3, 0),
            Class::Fuzzy(score) => (4, MAX_PENALTY - score.clamp(0, MAX_PENALTY as i32) as u64),
        };
        class << CLASS_SHIFT | penalty << PENALTY_SHIFT
    }
}

// A rank, from the top: class (3 bits), fuzzy penalty (10), depth (9), name
// length in bytes (10), and 32 bits left for the slot while choosing.
const CLASS_SHIFT: u32 = 61;
const PENALTY_SHIFT: u32 = 51;
const MAX_PENALTY: u64 = 0x3FF;
const DEPTH_SHIFT: u32 = 42;
const MAX_DEPTH: usize = 0x1FF;
const LEN_SHIFT: u32 = 32;
const MAX_LEN: usize = 0x3FF;

/// The rank of a match: class, depth, name length.
fn rank_key(class: Class, depth: usize, name_len: usize) -> u64 {
    class.bits()
        | (depth.min(MAX_DEPTH) as u64) << DEPTH_SHIFT
        | (name_len.min(MAX_LEN) as u64) << LEN_SHIFT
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
            // Let the star eat one more character and try again, straight
            // from where the text after it can start.
            let mut next = sn + char_len(name, sn);
            match pattern.get(sp + 1) {
                None => return true,
                Some(b'*' | b'?') => {}
                Some(first) => match name[next..].iter().position(|b| b == first) {
                    Some(at) => next += at,
                    None => return false,
                },
            }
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
///
/// By size or date (see the module docs), the rank is that, turned around.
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
    let order = query.order();
    if order != Order::Name {
        let key = |_, _, slot| {
            let most = match order {
                Order::Newest => ix.modified(slot).and_then(|m| u64::try_from(m).ok()),
                _ => ix.size(slot),
            };
            (u64::MAX - most.unwrap_or(0), slot)
        };
        let (total, best) = scan(ix, query, scope, limit, cancel, key)?;
        let mut hits: Vec<Hit> = best
            .into_iter()
            .map(|(rank, slot)| Hit { slot, rank })
            .collect();
        sort_hits(ix, &mut hits);
        return Some(Hits { total, hits });
    }
    let (total, best) = scan(ix, query, scope, limit, cancel, pre_key)?;
    let mut hits: Vec<Hit> = best
        .into_iter()
        .map(|key| {
            let slot = key as Slot;
            let depth = ix.depth(slot).min(MAX_DEPTH) as u64;
            Hit {
                slot,
                rank: (key & !0xFFFF_FFFF) | depth << DEPTH_SHIFT,
            }
        })
        .collect();
    sort_hits(ix, &mut hits);
    Some(Hits { total, hits })
}

fn sort_hits(ix: &VolumeIndex, hits: &mut [Hit]) {
    hits.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| ix.name(a.slot).cmp(&ix.name(b.slot)))
    });
}

/// Looks at every name, in parallel: how many match, and the `limit` with
/// the smallest `key` (of class, name length and slot), unordered. `None` if
/// `cancel` was set meanwhile.
fn scan<K: Ord + Copy + Send>(
    ix: &VolumeIndex,
    query: &Query,
    scope: Option<Slot>,
    limit: usize,
    cancel: &AtomicBool,
    key: impl Fn(Class, usize, Slot) -> K + Sync,
) -> Option<(usize, Vec<K>)> {
    let names = query.has_names();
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
                if query.filters && !query.lets_through(ix, slot, name) {
                    continue;
                }
                let class = if names {
                    if !query.may_fit(name) {
                        continue;
                    }
                    buf.clear();
                    fold_wtf8(name, &mut buf);
                    match query.rank(&buf) {
                        Some(class) => class,
                        None => continue,
                    }
                } else {
                    Class::Anywhere
                };
                if slot == ix.root_slot() || !in_scope.contains(slot) {
                    continue;
                }
                found.push(key(class, name.len(), slot));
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
    Some((total, best))
}

/// Class, name length and slot packed so that sorting keys sorts results;
/// the depth (zero here) is filled in for the chosen ones.
fn pre_key(class: Class, name_len: usize, slot: Slot) -> u64 {
    rank_key(class, 0, name_len) | u64::from(slot)
}

/// Keeps the `limit` smallest keys (unordered).
fn keep_best<K: Ord>(keys: &mut Vec<K>, limit: usize) {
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

    /// The plain way: a `*` is nothing, or one character and a `*`.
    fn slowly(pattern: &[char], name: &[char]) -> bool {
        match (pattern, name) {
            ([], _) => name.is_empty(),
            (['*', rest @ ..], _) => {
                slowly(rest, name) || (!name.is_empty() && slowly(pattern, &name[1..]))
            }
            ([p, rest @ ..], [n, left @ ..]) => (*p == '?' || p == n) && slowly(rest, left),
            _ => false,
        }
    }

    /// Every pattern of up to four characters on every name of up to four.
    #[test]
    fn patterns_fit_what_the_plain_way_says() {
        let all = |letters: &[char]| {
            let mut texts = vec![String::new()];
            let mut from = 0;
            for _ in 0..4 {
                let to = texts.len();
                for i in from..to {
                    for c in letters {
                        texts.push(format!("{}{c}", texts[i]));
                    }
                }
                from = to;
            }
            texts
        };
        // K is the Kelvin sign: it folds to an ASCII k. The Turkish I folds to
        // two characters.
        let names: Vec<_> = all(&['a', 'K', 'é', '\u{212A}', 'İ'])
            .into_iter()
            .map(|name| {
                let mut folded = Vec::new();
                fold_wtf8(name.as_bytes(), &mut folded);
                let chars: Vec<char> = std::str::from_utf8(&folded).unwrap().chars().collect();
                (name, folded, chars)
            })
            .collect();
        for text in all(&['*', '?', 'A', 'k', 'é', '\u{307}']) {
            let pattern = Pattern::new(fold_str(&text).into_bytes());
            let plain: Vec<char> = fold_str(&text).chars().collect();
            for (name, folded, chars) in &names {
                let fits = slowly(&plain, chars);
                assert_eq!(pattern.fits(folded), fits, "{text} on {name}");
                assert_eq!(wildcard(&pattern.all, folded), fits, "{text} on {name}");
                assert!(
                    !fits || pattern.may_fit(name.as_bytes()),
                    "{text} on {name}"
                );
            }
        }
    }

    #[test]
    fn queries_fold_and_split() {
        let q = Query::parse("  Report  *.PDF ");
        assert_eq!(q.words.len(), 1);
        assert_eq!(q.patterns.len(), 1);
        assert_eq!(q.patterns[0].all, b"*.pdf");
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

    #[test]
    fn letters_in_order_match_fuzzily_below_the_rest() {
        let q = Query::parse("crwexp");
        assert!(matches!(q.rank(b"crowbar-explorer"), Some(Class::Fuzzy(_))));
        assert_eq!(q.rank(b"explorer"), None);
        // Any word missing makes it fuzzy; every word must still be there
        // fuzzily.
        let q = Query::parse("note mnrs");
        assert!(matches!(q.rank(b"note main.rs"), Some(Class::Fuzzy(_))));
        assert_eq!(q.rank(b"note main.txt"), None);
        // The worst plain match beats the best fuzzy one; better fuzzy
        // scores rank first.
        let q = Query::parse("exp");
        let anywhere = q.rank_name(b"zzzzzzzzzzzzzzzzzzzzzzzzzzzexp", 40);
        let fuzzy = q.rank_name(b"e-x-p", 0);
        assert!(anywhere < fuzzy);
        assert!(q.rank_name(b"ex-p", 0) < q.rank_name(b"e-x-p", 0));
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
        // "nte": no name holds it; the four notes and "uNrelaTEd.txt" hold
        // its letters in order.
        let fuzzy = run(&ix, "nte", None, 10);
        assert_eq!(fuzzy.total, 5);
        assert_eq!(names(&ix, &fuzzy)[0], "note");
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
    fn filters_narrow_a_search_or_are_one() {
        let mut ix = index();
        // Changed that many days after 1970 began.
        let day = |n: i64| (11_644_473_600 + n * 86_400) * 10_000_000;
        ix.set_file_facts(|frn| match frn & 0xFFFF {
            22 => Some((10, day(40))),
            23 => Some((3_000, day(10))),
            24 => Some((2_000, day(20))),
            26 => Some((5_000, day(30))),
            _ => Some((0, 0)),
        });
        let run = |text: &str, limit| {
            let clock = crate::filter::Clock {
                now: 0,
                offset: &|_| 0,
            };
            let parsed = crate::filter::parse(text, &clock);
            assert_eq!(parsed.problems, []);
            let query = Query::parse(&parsed.words).with_filter(parsed.filter);
            let hits = search(&ix, &query, None, limit, &AtomicBool::new(false)).unwrap();
            (hits.total, names(&ix, &hits))
        };
        let all = |names: &[&str]| {
            let names: Vec<_> = names.iter().map(|n| n.to_string()).collect();
            (names.len(), names)
        };
        // With a word, the ranking stays; without, the largest come first.
        assert_eq!(
            run("note size:>=2000", 9),
            all(&["note", "Note.TXT", "my notes.txt"])
        );
        assert_eq!(
            run("size:>1000", 9),
            all(&["note", "my notes.txt", "Note.TXT"])
        );
        assert_eq!(run("size:>1000", 1), (3, vec!["note".to_owned()]));
        assert_eq!(
            run("*.txt size:>0", 9),
            all(&["my notes.txt", "Note.TXT", "keynote.txt"])
        );
        assert_eq!(run("ext:txt", 9).0, 4);
        // The root is no result; Docs' total is part of Users'.
        assert_eq!(run("type:folder", 9).0, 3);
        assert_eq!(run("type:folder size:>5000", 9), all(&["Docs", "Users"]));
        assert_eq!(run("size:>1gb", 9), all(&[]));
        // The newest first; a date that is not known matches none.
        assert_eq!(
            run("modified:1970", 9),
            all(&["keynote.txt", "note", "Note.TXT", "my notes.txt"])
        );
        assert_eq!(run("modified:1970-01", 1), (3, vec!["note".to_owned()]));
        assert_eq!(run("ext:txt", 1).1, ["keynote.txt"]);
        assert_eq!(run("modified:<1970-01-15", 9), all(&["my notes.txt"]));
        assert_eq!(run("note modified:1970", 1).1, ["note"]);
        assert_eq!(run("", 9), all(&[]));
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
