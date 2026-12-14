//! Fuzzy name matching: a word's letters must appear in the name in order,
//! not necessarily together ("crwexp" finds "crowbar-explorer"), scored the
//! way fzf's first algorithm does:
//!
//! 1. scan forward for the first place where every letter has appeared;
//! 2. scan back from there for the shortest window that still holds them;
//! 3. score the window: points per letter, more at the start of a word or
//!    of the name and for letters in a row, less for each gap.
//!
//! Works on case-folded WTF-8 bytes (as the index scans them), byte by
//! byte: a non-ASCII letter matches when all its bytes do, in order. The
//! scoring is integer arithmetic only, so the GPU version in the benchmark
//! (`crowbar-bench --fuzzy`) gives the same scores.

/// Points per matched byte.
pub const MATCH: i32 = 16;
/// A letter at the start of a word (after a space, `-`, `_`, `.`, `\`,
/// `/`, `(`, `[`, or a digit after a letter).
pub const WORD_START: i32 = 8;
/// A letter right after the previous matched one.
pub const IN_A_ROW: i32 = 6;
/// The first letter at the very start of the name.
pub const NAME_START: i32 = 8;
/// The first byte of a gap between matched letters, and each byte after.
pub const GAP_OPEN: i32 = 3;
pub const GAP_EXTEND: i32 = 1;

/// A byte that ends a word: the next letter starts one.
pub fn is_separator(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'-' | b'_' | b'.' | b'\\' | b'/' | b'(' | b')' | b'[' | b']' | b','
    )
}

/// Scores `word` (folded) against `name` (folded); `None` if its letters do
/// not all appear in order. Higher is better.
pub fn score(word: &[u8], name: &[u8]) -> Option<i32> {
    let (first, last) = window(word, name)?;
    Some(score_window(word, name, first, last))
}

/// The shortest window `[first, last]` of `name` holding `word`'s bytes in
/// order, found as fzf does: forward to the earliest end, back from it.
pub fn window(word: &[u8], name: &[u8]) -> Option<(usize, usize)> {
    let (&w0, rest) = word.split_first()?;
    // Forward: the earliest end, jumping letter to letter with memchr (most
    // names fail on one of them).
    let mut end = memchr::memchr(w0, name)?;
    for &b in rest {
        end += 1 + memchr::memchr(b, &name[end + 1..])?;
    }
    // Back from the end: the latest start.
    let mut k = word.len();
    let mut first = end;
    for i in (0..=end).rev() {
        if name[i] == word[k - 1] {
            k -= 1;
            if k == 0 {
                first = i;
                break;
            }
        }
    }
    Some((first, end))
}

/// Scores the letters matched greedily inside `[first, last]`.
pub fn score_window(word: &[u8], name: &[u8], first: usize, last: usize) -> i32 {
    let mut score = 0;
    let mut j = 0;
    let mut prev: Option<usize> = None;
    for (i, &b) in name.iter().enumerate().take(last + 1).skip(first) {
        if j == word.len() {
            break;
        }
        if b != word[j] {
            continue;
        }
        score += MATCH;
        let starts_word = i == 0
            || is_separator(name[i - 1])
            || (b.is_ascii_digit() && name[i - 1].is_ascii_alphabetic());
        if starts_word {
            score += WORD_START;
        }
        if i == 0 {
            score += NAME_START;
        }
        match prev {
            Some(p) if p + 1 == i => score += IN_A_ROW,
            Some(p) => score -= GAP_OPEN + (i - p - 2) as i32 * GAP_EXTEND,
            None => {}
        }
        prev = Some(i);
        j += 1;
    }
    score
}

/// All of `words` (folded) must match; the scores add up.
pub fn score_words(words: &[Vec<u8>], name: &[u8]) -> Option<i32> {
    words.iter().map(|w| score(w, name)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_must_be_in_order() {
        assert!(score(b"crwexp", b"crowbar-explorer").is_some());
        assert!(score(b"xe", b"explorer").is_some()); // e after x: "xplorEr"
        assert!(score(b"zx", b"explorer").is_none());
        assert!(score(b"", b"explorer").is_none());
        assert!(score(b"explorers", b"explorer").is_none());
    }

    #[test]
    fn the_window_is_the_shortest_from_the_earliest_end() {
        // Forward ends at the first "c" after "ab"; back finds the last "a".
        assert_eq!(window(b"abc", b"a_a_bc_c"), Some((2, 5)));
        assert_eq!(window(b"e", b"xxe"), Some((2, 2)));
    }

    #[test]
    fn word_starts_and_runs_score_higher() {
        // c and e at word starts beat c and e together mid-word.
        let starts = score(b"ce", b"crowbar-explorer").unwrap();
        let middle = score(b"ce", b"pacemaker").unwrap();
        assert!(starts > middle, "{starts} vs {middle}");
        assert!(score(b"exp", b"explorer").unwrap() > score(b"exp", b"e-x-p").unwrap());
        assert!(score(b"main", b"main.rs").unwrap() > score(b"main", b"my_animation.rs").unwrap());
        // "crawler" has an "e" before "-export": letters taken early inside
        // the window leave a gap.
        assert!(
            score(b"crwexp", b"crowbar-explorer").unwrap()
                > score(b"crwexp", b"crawler-export-pipeline-x").unwrap()
        );
    }

    #[test]
    fn exact_scores_are_fixed() {
        // "exp" at the start of "explorer": 3 letters, word start and name
        // start on the first, two in a row.
        assert_eq!(
            score(b"exp", b"explorer"),
            Some(3 * MATCH + WORD_START + NAME_START + 2 * IN_A_ROW)
        );
        // "ep" in "explorer": e (start), gap of 1 ("x"), p.
        assert_eq!(
            score(b"ep", b"explorer"),
            Some(2 * MATCH + WORD_START + NAME_START - GAP_OPEN)
        );
    }

    #[test]
    fn every_word_must_match() {
        let words = vec![b"win".to_vec(), b"32".to_vec()];
        assert!(score_words(&words, b"system32\\win.ini").is_some());
        assert!(score_words(&words, b"windows").is_none());
    }
}
