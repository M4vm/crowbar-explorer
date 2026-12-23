//! Search filters offered while typing: "si" offers `size:`, and `size:`
//! offers a few values. Picking one completes the word being typed.

use crowbar_index::filter::type_names;

/// A filter, or a value for one, that the text could go on with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    /// The filter as it would read: `size:>1gb`.
    pub filter: String,
    pub about: &'static str,
    /// The whole search text with it.
    pub text: String,
}

/// Each filter, what else people may type for it, and what it does.
const FILTERS: &[(&str, &[&str], &str)] = &[
    ("size:", &["size", "large", "big"], "how large a file is"),
    ("modified:", &["modified", "date"], "when it was changed"),
    (
        "type:",
        &["type", "kind"],
        "pictures, videos, documents, folders\u{2026}",
    ),
    ("ext:", &["extension"], "file extensions, such as jpg,png"),
];

const SIZES: &[(&str, &str)] = &[
    (">100mb", "over 100 MB"),
    (">1gb", "over 1 GB"),
    ("<1mb", "under 1 MB"),
    ("0", "empty files"),
];

const DATES: &[(&str, &str)] = &[
    ("today", "changed today"),
    ("yesterday", "changed yesterday"),
    ("<7d", "in the last 7 days"),
    ("<1y", "in the last year"),
    (">1y", "over a year ago"),
];

fn about_type(name: &str) -> &'static str {
    match name {
        "image" => "pictures",
        "video" => "videos",
        "audio" => "music and other sound",
        "document" => "PDF, Word, text\u{2026}",
        "archive" => "ZIP, 7z, RAR\u{2026}",
        "code" => "source code",
        "folder" => "only folders",
        "file" => "only files",
        _ => "",
    }
}

/// What the last word of `text` could become; nothing after a space.
pub fn hints(text: &str) -> Vec<Hint> {
    let start = text
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let (before, word) = text.split_at(start);
    let lower = word.to_ascii_lowercase();
    let hint = |filter: String, about, end: &str| Hint {
        text: format!("{before}{filter}{end}"),
        filter,
        about,
    };
    let Some((key, value)) = lower.split_once(':') else {
        // One letter starts too many names to offer filters for.
        if lower.len() < 2 {
            return Vec::new();
        }
        return FILTERS
            .iter()
            .filter(|(_, names, _)| names.iter().any(|n| n.starts_with(&lower)))
            .map(|&(filter, _, about)| hint(filter.to_owned(), about, ""))
            .collect();
    };
    // In a list, the last one is being typed.
    let (done, typed) = match value.rfind(',') {
        Some(comma) if key == "type" => value.split_at(comma + 1),
        _ => ("", value),
    };
    let values: Vec<(&str, &'static str)> = match key {
        "size" => SIZES.to_vec(),
        "modified" => DATES.to_vec(),
        "type" => type_names().map(|n| (n, about_type(n))).collect(),
        _ => Vec::new(),
    };
    values
        .into_iter()
        .filter(|(v, _)| v.starts_with(typed) && *v != typed)
        .filter(|(v, _)| !done.split(',').any(|d| d == *v))
        // The space ends the word: what is typed next is another.
        .map(|(v, about)| hint(format!("{key}:{done}{v}"), about, " "))
        .collect()
}

/// Whether any word is a filter with a value.
pub fn has_filter(text: &str) -> bool {
    text.split_whitespace()
        .any(|word| in_filter(word) && !word.ends_with(':'))
}

/// Whether the last word is a filter: then its hints matter more than names.
pub fn in_filter(text: &str) -> bool {
    let word = text.rsplit(char::is_whitespace).next().unwrap_or_default();
    let key = word.split_once(':').map(|(key, _)| key);
    key.is_some_and(|key| {
        FILTERS
            .iter()
            .any(|(f, ..)| f.trim_end_matches(':').eq_ignore_ascii_case(key))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filters(text: &str) -> Vec<String> {
        hints(text).into_iter().map(|h| h.filter).collect()
    }

    #[test]
    fn a_word_becomes_a_filter() {
        assert_eq!(filters("si"), ["size:"]);
        assert_eq!(filters("report MOD"), ["modified:"]);
        assert_eq!(hints("Report mod")[0].text, "Report modified:");
        assert_eq!(filters("date"), ["modified:"]);
        assert!(filters("s").is_empty() && filters("").is_empty());
        assert!(filters("size ").is_empty() && filters("sizes").is_empty());
    }

    #[test]
    fn a_filter_gets_values() {
        assert_eq!(filters("size:>"), ["size:>100mb", "size:>1gb"]);
        assert_eq!(hints("a size:>1g")[0].text, "a size:>1gb ");
        assert_eq!(filters("modified:t"), ["modified:today"]);
        assert_eq!(filters("type:").len(), type_names().count());
        assert_eq!(filters("type:image,v"), ["type:image,video"]);
        assert!(!filters("type:image,").contains(&"type:image,image".to_owned()));
        assert!(filters("type:image").is_empty(), "nothing to add");
        assert!(filters("ext:").is_empty() && filters("foo:").is_empty());
        assert!(in_filter("a Size:>") && !in_filter("size: a") && !in_filter("foo:"));
    }

    /// Every value offered is one the search takes, with a word about it.
    #[test]
    fn all_values_work() {
        for (filter, ..) in FILTERS {
            for hint in hints(filter) {
                let parsed = crate::search::parse(&hint.text);
                assert_eq!(parsed.problems, [], "{}", hint.filter);
                assert!(!parsed.filter.is_empty(), "{}", hint.filter);
                assert!(!hint.about.is_empty(), "{}", hint.filter);
            }
        }
    }
}
