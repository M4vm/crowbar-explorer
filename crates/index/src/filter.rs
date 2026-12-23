//! Search filters: `size:>1gb`, `modified:<7d`, `type:image`, `ext:jpg,png`.
//!
//! - [`parse`] splits what the user typed into plain words (for
//!   [`crate::Query`]) and a [`Filter`]. The app does this, as only it knows the
//!   user's time zone: the filter holds plain numbers and extensions.
//! - Different filters must all match. Commas, and the same `type:` or `ext:`
//!   twice, mean "or"; `size:` or `modified:` twice narrows the range.
//! - `size:`, `modified:` and `ext:` leave folders out, unless `type:folder`
//!   asks for them (`size:` then compares their totals).
//! - A filter still being typed (`size:>`) is ignored; one that cannot be read
//!   (`size:abc`) is reported and not applied.
//! - A word with any other text before its colon is searched for as it is.

use crate::wtf8::{fold_str, fold_wtf8};

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// What `type:` knows, each with the extensions it stands for.
const KINDS: &[(&str, &[&str])] = &[
    (
        "image",
        &[
            "jpg", "jpeg", "jpe", "jfif", "png", "apng", "gif", "webp", "bmp", "dib", "tif",
            "tiff", "ico", "cur", "svg", "heic", "heif", "avif", "jxl", "raw", "cr2", "cr3", "nef",
            "arw", "dng", "orf", "rw2", "psd", "xcf",
        ],
    ),
    (
        "video",
        &[
            "mp4", "m4v", "mkv", "webm", "mov", "avi", "wmv", "asf", "mpg", "mpeg", "3gp", "3g2",
            "3gp2", "3gpp", "flv", "ogv", "vob", "mts", "m2ts",
        ],
    ),
    (
        "audio",
        &[
            "mp3", "flac", "wav", "ogg", "oga", "opus", "m4a", "aac", "wma", "aif", "aiff", "mid",
            "midi", "ape",
        ],
    ),
    (
        "document",
        &[
            "pdf", "doc", "docx", "docm", "odt", "rtf", "txt", "md", "xls", "xlsx", "xlsm", "ods",
            "csv", "ppt", "pptx", "pptm", "odp", "epub", "mobi", "djvu", "xps", "tex",
        ],
    ),
    (
        "archive",
        &[
            "zip", "7z", "rar", "tar", "gz", "tgz", "xz", "txz", "bz2", "tbz2", "zst", "lz4",
            "lzma", "cab", "iso",
        ],
    ),
    (
        "code",
        &[
            "rs", "c", "h", "cc", "cpp", "cxx", "hpp", "cs", "java", "kt", "swift", "go", "py",
            "rb", "php", "pl", "lua", "js", "mjs", "cjs", "jsx", "ts", "tsx", "vue", "svelte",
            "html", "htm", "css", "scss", "less", "json", "xml", "yaml", "yml", "toml", "sql",
            "sh", "bash", "ps1", "psm1", "bat", "cmd", "wgsl", "glsl", "hlsl", "asm", "zig", "hs",
            "dart", "scala",
        ],
    ),
];

/// Which files a filter lets through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Files {
    All,
    /// Those with one of these extensions: lower case, no leading dot, sorted.
    /// Empty: no files at all.
    Extensions(Vec<String>),
}

/// What a file or folder must be to be found, besides its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub folders: bool,
    pub files: Files,
    /// Bytes, both ends included.
    pub size: Option<(u64, u64)>,
    /// When it was last changed: seconds since 1970, the end not included.
    pub modified: Option<(i64, i64)>,
}

impl Default for Filter {
    /// Lets everything through.
    fn default() -> Self {
        Self {
            folders: true,
            files: Files::All,
            size: None,
            modified: None,
        }
    }
}

impl Filter {
    /// Whether everything passes: there is nothing to filter by.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Whether a file or folder passes. `name` is WTF-8 in any case; a size
    /// or date that is asked for but not known does not match.
    pub fn matches(
        &self,
        name: &[u8],
        is_dir: bool,
        size: Option<u64>,
        modified: Option<i64>,
    ) -> bool {
        if is_dir && !self.folders {
            return false;
        }
        if let Some((min, max)) = self.size {
            if !size.is_some_and(|s| (min..=max).contains(&s)) {
                return false;
            }
        }
        if let Some((from, until)) = self.modified {
            if !modified.is_some_and(|m| (from..until).contains(&m)) {
                return false;
            }
        }
        match &self.files {
            Files::Extensions(list) if !is_dir => has_extension(name, list),
            _ => true,
        }
    }
}

/// Whether `name` ends in a dot and one of `list` (sorted, lower case), which
/// may have dots of their own (`tar.gz`). A dot that starts the name makes it
/// hidden and starts no extension.
fn has_extension(name: &[u8], list: &[String]) -> bool {
    memchr::memrchr_iter(b'.', name)
        .take_while(|&dot| dot > 0)
        .any(|dot| {
            let extension = &name[dot + 1..];
            if extension.is_ascii() {
                let lower = || extension.iter().map(u8::to_ascii_lowercase);
                list.binary_search_by(|e| e.bytes().cmp(lower())).is_ok()
            } else {
                let mut folded = Vec::with_capacity(extension.len());
                fold_wtf8(extension, &mut folded);
                list.binary_search_by(|e| e.as_bytes().cmp(&folded)).is_ok()
            }
        })
}

/// The time, and the user's time zone.
pub struct Clock<'a> {
    /// Seconds since 1970.
    pub now: i64,
    /// How far local time is ahead of UTC at a time (both in seconds).
    pub offset: &'a dyn Fn(i64) -> i64,
}

impl Clock<'_> {
    /// Today's date where the user is, in days since 1970, and the seconds
    /// since its midnight.
    fn today(&self) -> (i64, i64) {
        let local = self.now.saturating_add((self.offset)(self.now));
        (local.div_euclid(DAY), local.rem_euclid(DAY))
    }

    /// When the user's clocks show `local` (seconds since 1970, as if they
    /// were UTC). The first time, if they show it twice; if they skip it, as
    /// long after the change as it is after the skipped hour's start.
    fn instant(&self, local: i64) -> i64 {
        let before = (self.offset)(local - DAY);
        let after = (self.offset)(local + DAY);
        let first = local - before;
        let second = local - after;
        if (self.offset)(first) != before && (self.offset)(second) == after {
            second
        } else {
            first
        }
    }

    fn day_start(&self, day: i64) -> i64 {
        self.instant(day * DAY)
    }
}

/// A filter that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The filter as typed.
    pub word: String,
    /// Why, for the user.
    pub message: String,
}

/// The search box's text, taken apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The words that are no filters, for [`crate::Query::parse`].
    pub words: String,
    pub filter: Filter,
    /// Filters that were not applied because they make no sense.
    pub problems: Vec<Problem>,
}

impl Parsed {
    /// Whether there is nothing to search for (yet).
    pub fn is_blank(&self) -> bool {
        self.words.is_empty() && self.filter.is_empty() && self.problems.is_empty()
    }
}

/// Why a filter's value is not applied.
enum Bad {
    /// It can still become right: ignored.
    Unfinished,
    Wrong(String),
}

fn wrong<T>(message: impl Into<String>) -> Result<T, Bad> {
    Err(Bad::Wrong(message.into()))
}

/// Takes `text` apart (see the module docs).
pub fn parse(text: &str, clock: &Clock<'_>) -> Parsed {
    let mut words = Vec::new();
    let mut problems = Vec::new();
    let mut types: Option<Types> = None;
    let mut extensions: Option<Vec<String>> = None;
    let mut size: Option<(u64, u64)> = None;
    // As typed too: a problem with it can show only at the end.
    let mut modified: Option<(&str, (i64, i64))> = None;
    for word in text.split_whitespace() {
        let Some((key, value)) = word.split_once(':') else {
            words.push(word);
            continue;
        };
        let value = value.to_lowercase();
        let read = match key.to_ascii_lowercase().as_str() {
            "size" => parse_size(&value).map(|(min, max)| {
                let (a, b) = size.unwrap_or((0, u64::MAX));
                size = Some((a.max(min), b.min(max)));
            }),
            "modified" => parse_modified(&value, clock).map(|(from, until)| {
                let (_, (a, b)) = modified.unwrap_or((word, (i64::MIN, i64::MAX)));
                modified = Some((word, (a.max(from), b.min(until))));
            }),
            "type" => parse_types(&value).map(|t| types.get_or_insert_default().add(t)),
            "ext" => {
                parse_extensions(&value).map(|list| extensions.get_or_insert_default().extend(list))
            }
            _ => {
                words.push(word);
                continue;
            }
        };
        if let Err(Bad::Wrong(message)) = read {
            problems.push(Problem {
                word: word.to_owned(),
                message,
            });
        }
    }

    let asked_for_folders = types.as_ref().is_some_and(|t| t.folders);
    if asked_for_folders {
        if let Some((word, _)) = modified.take() {
            problems.push(Problem {
                word: word.to_owned(),
                message: "Folders cannot be searched by date".into(),
            });
        }
    }
    let files_only = size.is_some() || modified.is_some() || extensions.is_some();
    let folders = match &types {
        // No folder has an extension.
        Some(t) => t.folders && extensions.is_none(),
        None => !files_only,
    };
    let of_types = types.and_then(|t| (!t.files).then_some(t.extensions));
    let files = match (of_types, extensions) {
        (None, None) => Files::All,
        (Some(list), None) | (None, Some(list)) => Files::Extensions(list),
        (Some(a), Some(mut b)) => {
            b.retain(|e| a.contains(e));
            Files::Extensions(b)
        }
    };
    let files = match files {
        Files::Extensions(mut list) => {
            list.sort_unstable();
            list.dedup();
            Files::Extensions(list)
        }
        all => all,
    };
    Parsed {
        words: words.join(" "),
        filter: Filter {
            folders,
            files,
            size,
            modified: modified.map(|(_, range)| range),
        },
        problems,
    }
}

/// What `type:` asks for.
#[derive(Default)]
struct Types {
    folders: bool,
    /// Every file, whatever its extension.
    files: bool,
    extensions: Vec<String>,
}

impl Types {
    fn add(&mut self, other: Types) {
        self.folders |= other.folders;
        self.files |= other.files;
        self.extensions.extend(other.extensions);
    }
}

fn parse_types(value: &str) -> Result<Types, Bad> {
    let mut types = Types::default();
    let mut any = false;
    for name in value.split(',').filter(|n| !n.is_empty()) {
        // "images" is as good as "image".
        let one = name.strip_suffix('s').unwrap_or(name);
        if one == "folder" {
            types.folders = true;
        } else if one == "file" {
            types.files = true;
        } else if let Some((_, list)) = KINDS.iter().find(|(kind, _)| *kind == one) {
            types.extensions.extend(list.iter().map(|&e| e.to_owned()));
        } else if type_names().any(|kind| kind.starts_with(name)) {
            continue; // still being typed
        } else {
            let known: Vec<_> = type_names().collect();
            return wrong(format!(
                "No type is called \"{name}\": use {}",
                known.join(", ")
            ));
        }
        any = true;
    }
    if any {
        Ok(types)
    } else {
        Err(Bad::Unfinished)
    }
}

/// The type (`image`, `video`...) a file's name says it has, if any. `name`
/// is WTF-8 in any case.
pub fn kind_of(name: &[u8]) -> Option<&'static str> {
    let dot = name.iter().rposition(|&b| b == b'.')?;
    let extension = name.get(dot + 1..)?;
    KINDS
        .iter()
        .find(|(_, list)| {
            list.iter()
                .any(|e| e.as_bytes().eq_ignore_ascii_case(extension))
        })
        .map(|(kind, _)| *kind)
}

/// Every name `type:` takes.
pub fn type_names() -> impl Iterator<Item = &'static str> {
    KINDS
        .iter()
        .map(|&(kind, _)| kind)
        .chain(["folder", "file"])
}

fn parse_extensions(value: &str) -> Result<Vec<String>, Bad> {
    let list: Vec<String> = value
        .split(',')
        // ".jpg" and "*.jpg" mean the same.
        .map(|e| e.trim_start_matches('*').trim_start_matches('.'))
        .filter(|e| !e.is_empty())
        .map(fold_str)
        .collect();
    if list.is_empty() {
        return Err(Bad::Unfinished);
    }
    if let Some(e) = list.iter().find(|e| e.contains(['*', '?', '/', '\\'])) {
        return wrong(format!("\"{e}\" is not a file extension"));
    }
    Ok(list)
}

/// How a value compares: `>1gb`, `<=7d`, `1mb..5mb`.
enum Compare<'a> {
    Is(&'a str),
    Over(&'a str),
    AtLeast(&'a str),
    Under(&'a str),
    AtMost(&'a str),
    /// Either end can be left out (blank), not both.
    Between(&'a str, &'a str),
}

fn comparison(value: &str) -> Result<Compare<'_>, Bad> {
    if let Some((a, b)) = value.split_once("..") {
        if a.is_empty() && b.is_empty() {
            return Err(Bad::Unfinished);
        }
        return Ok(Compare::Between(a, b));
    }
    // "1mb." is on its way to "1mb..5mb".
    if value.ends_with('.') {
        return Err(Bad::Unfinished);
    }
    let (make, rest): (fn(_) -> _, _) = if let Some(rest) = value.strip_prefix(">=") {
        (Compare::AtLeast, rest)
    } else if let Some(rest) = value.strip_prefix("<=") {
        (Compare::AtMost, rest)
    } else if let Some(rest) = value.strip_prefix('>') {
        (Compare::Over, rest)
    } else if let Some(rest) = value.strip_prefix('<') {
        (Compare::Under, rest)
    } else {
        (Compare::Is, value.strip_prefix('=').unwrap_or(value))
    };
    if rest.is_empty() {
        return Err(Bad::Unfinished);
    }
    Ok(make(rest))
}

/// A range that holds nothing.
const NO_SIZE: (u64, u64) = (1, 0);

/// The sizes `value` allows, both ends included.
fn parse_size(value: &str) -> Result<(u64, u64), Bad> {
    Ok(match comparison(value)? {
        // As exact as it was typed: 1gb is up to 2gb, 1.5gb up to 1.6gb.
        Compare::Is(v) => {
            let s = one_size(v, None)?;
            (s.bytes, s.bytes.saturating_add(s.step - 1))
        }
        Compare::Over(v) => match one_size(v, None)?.bytes.checked_add(1) {
            Some(min) => (min, u64::MAX),
            None => NO_SIZE,
        },
        Compare::AtLeast(v) => (one_size(v, None)?.bytes, u64::MAX),
        Compare::Under(v) => match one_size(v, None)?.bytes.checked_sub(1) {
            Some(max) => (0, max),
            None => NO_SIZE,
        },
        Compare::AtMost(v) => (0, one_size(v, None)?.bytes),
        Compare::Between(a, "") => (one_size(a, None)?.bytes, u64::MAX),
        Compare::Between("", b) => (0, one_size(b, None)?.bytes),
        Compare::Between(a, b) => {
            let b = one_size(b, None)?;
            // "1..5mb" starts at 1 MB.
            let a = one_size(a, Some(b.unit))?;
            (a.bytes.min(b.bytes), a.bytes.max(b.bytes))
        }
    })
}

struct Size {
    bytes: u64,
    /// What 1 more in the last digit typed adds.
    step: u64,
    unit: u64,
}

/// `10kb`, `1.5g`, `300` (bytes, or `unit`). 1 KB is 1024 bytes, as in the
/// Size column.
fn one_size(text: &str, unit: Option<u64>) -> Result<Size, Bad> {
    let unclear = || wrong(format!("\"{text}\" is not a size: try 10mb or 1.5gb"));
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(end);
    let unit = match suffix {
        "" => unit.unwrap_or(1),
        "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        "ki" | "mi" | "gi" | "ti" if !number.is_empty() => return Err(Bad::Unfinished),
        _ => return unclear(),
    };
    let (whole, part) = number.split_once(['.', ',']).unwrap_or((number, ""));
    if whole.is_empty() || part.contains(['.', ',']) {
        return unclear();
    }
    // Finer than a byte: the digits past these change nothing.
    let part = &part[..part.len().min(12)];
    let scale = 10u128.pow(part.len() as u32);
    let digits = format!("{whole}{part}").parse::<u128>().ok();
    let bytes = digits
        .and_then(|d| d.checked_mul(u128::from(unit)))
        .and_then(|b| u64::try_from(b / scale).ok());
    let Some(bytes) = bytes else {
        return wrong(format!("\"{text}\" is larger than any file"));
    };
    Ok(Size {
        bytes,
        step: if bytes == 0 {
            1 // 0kb is empty, not up to 1 KB
        } else {
            u64::try_from(u128::from(unit) / scale).unwrap_or(1).max(1)
        },
        unit,
    })
}

/// The times `value` allows, the end not included.
fn parse_modified(value: &str, clock: &Clock<'_>) -> Result<(i64, i64), Bad> {
    use Point::{Age, Date};
    let point = |text| one_time(text, clock);
    Ok(match comparison(value)? {
        Compare::Is(v) => match point(v)? {
            // "7d" is the last 7 days.
            Age(at) => (at, i64::MAX),
            Date(from, until) => (from, until),
        },
        // An age grows into the past: "<7d" is later than 7 days ago.
        Compare::Under(v) => match point(v)? {
            Age(at) => (at.saturating_add(1), i64::MAX),
            Date(from, _) => (i64::MIN, from),
        },
        Compare::AtMost(v) => match point(v)? {
            Age(at) => (at, i64::MAX),
            Date(_, until) => (i64::MIN, until),
        },
        Compare::Over(v) => match point(v)? {
            Age(at) => (i64::MIN, at),
            Date(_, until) => (until, i64::MAX),
        },
        Compare::AtLeast(v) => match point(v)? {
            Age(at) => (i64::MIN, at.saturating_add(1)),
            Date(from, _) => (from, i64::MAX),
        },
        // "7d.." is 7 days or older, "2026.." is 2026 or later.
        Compare::Between(a, "") => match point(a)? {
            Age(at) => (i64::MIN, at.saturating_add(1)),
            Date(from, _) => (from, i64::MAX),
        },
        Compare::Between("", b) => match point(b)? {
            Age(at) => (at, i64::MAX),
            Date(_, until) => (i64::MIN, until),
        },
        Compare::Between(a, b) => {
            let (a, b) = (point(a)?.range(), point(b)?.range());
            (a.0.min(b.0), a.1.max(b.1))
        }
    })
}

/// A time the user can name.
enum Point {
    /// So long ago: the moment that was.
    Age(i64),
    /// A day, month or year: its start and the next one's.
    Date(i64, i64),
}

impl Point {
    fn range(&self) -> (i64, i64) {
        match *self {
            Point::Age(at) => (at, at.saturating_add(1)),
            Point::Date(from, until) => (from, until),
        }
    }
}

/// `today`, `7d`, `2026`, `2026-11`, `2026-11-05`.
fn one_time(text: &str, clock: &Clock<'_>) -> Result<Point, Bad> {
    let (today, time_of_day) = clock.today();
    let days = |from: i64, until: i64| Point::Date(clock.day_start(from), clock.day_start(until));
    match text {
        "today" => return Ok(days(today, today + 1)),
        "yesterday" => return Ok(days(today - 1, today)),
        _ if "today".starts_with(text) || "yesterday".starts_with(text) => {
            return Err(Bad::Unfinished)
        }
        _ => {}
    }
    let unclear = || {
        wrong(format!(
            "\"{text}\" is not a date: try today, 7d or 2026-11-05"
        ))
    };
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, rest) = text.split_at(end);
    if number.is_empty() {
        return unclear();
    }
    if !rest.is_empty() && !rest.starts_with('-') {
        // No file is older than this many of anything.
        let Some(n) = number.parse::<i64>().ok().filter(|&n| n <= 1_000_000) else {
            return wrong(format!("\"{text}\" is too long ago"));
        };
        let months_ago = |months: i64| {
            let (y, m, d) = date_of(today);
            let month = y * 12 + (m - 1) - months;
            let (y, m) = (month.div_euclid(12), month.rem_euclid(12) + 1);
            // A month after 31 January is the end of February.
            let day = days_to(y, m, d.min(days_in(y, m)));
            clock.instant(day * DAY + time_of_day)
        };
        let at = match rest {
            "min" => clock.now - n * MINUTE,
            "h" => clock.now - n * HOUR,
            "d" => clock.now - n * DAY,
            "w" => clock.now - n * 7 * DAY,
            "m" | "mo" => months_ago(n),
            "y" => months_ago(n * 12),
            "mi" => return Err(Bad::Unfinished),
            _ => return unclear(),
        };
        return Ok(Point::Age(at));
    }
    if number.len() < 4 && rest.is_empty() {
        return Err(Bad::Unfinished); // "7" of "7d", "202" of "2026"
    }
    let mut parts = text.split('-');
    let (year, month, day) = (parts.next(), parts.next(), parts.next());
    if parts.next().is_some() || number.len() != 4 {
        return unclear();
    }
    // Whether what is typed is a number; blank: it is yet to be typed.
    let part = |text: Option<&str>| match text {
        None => Ok(None),
        Some("" | "0") => Err(Bad::Unfinished),
        Some(t) if t.len() <= 2 && t.bytes().all(|b| b.is_ascii_digit()) => {
            Ok(t.parse::<i64>().ok())
        }
        Some(_) => unclear().map(|_: Point| None),
    };
    let year = year.and_then(|y| y.parse::<i64>().ok()).unwrap_or(0);
    let (month, day) = (part(month)?, part(day)?);
    if year < 1601 {
        return wrong(format!("\"{text}\" is before any file"));
    }
    Ok(match (month, day) {
        (None, _) => days(days_to(year, 1, 1), days_to(year + 1, 1, 1)),
        (Some(m), _) if !(1..=12).contains(&m) => return wrong(format!("There is no month {m}")),
        (Some(m), None) => {
            let first = days_to(year, m, 1);
            days(first, first + days_in(year, m))
        }
        (Some(m), Some(d)) if !(1..=days_in(year, m)).contains(&d) => {
            return wrong(format!("There is no {year}-{m:02}-{d:02}"))
        }
        (Some(m), Some(d)) => {
            let day = days_to(year, m, d);
            days(day, day + 1)
        }
    })
}

fn days_in(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a date. Howard Hinnant's `days_from_civil`.
pub fn days_to(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// The date (year, month, day) that many days after 1970-01-01. Howard
/// Hinnant's `civil_from_days`.
fn date_of(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, doy - (153 * mp + 2) / 5 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: u64 = 1 << 10;
    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;

    /// Seconds since 1970 of a UTC date and time.
    fn utc(y: i64, m: i64, d: i64, hour: i64, minute: i64) -> i64 {
        days_to(y, m, d) * DAY + hour * HOUR + minute * MINUTE
    }

    /// Central Europe in 2026: summer time from 29 March to 25 October,
    /// both at 01:00 UTC.
    fn berlin(t: i64) -> i64 {
        let summer = utc(2026, 3, 29, 1, 0)..utc(2026, 10, 25, 1, 0);
        if summer.contains(&t) {
            2 * HOUR
        } else {
            HOUR
        }
    }

    /// Tuesday 22 December 2026, 00:30 in Berlin: still the 21st in UTC.
    fn parsed(text: &str) -> Parsed {
        let now = utc(2026, 12, 21, 23, 30);
        parse(
            text,
            &Clock {
                now,
                offset: &berlin,
            },
        )
    }

    /// The filter of a text without problems.
    fn filter(text: &str) -> Filter {
        let p = parsed(text);
        assert_eq!(p.problems, [], "{text}");
        p.filter
    }

    fn size(text: &str) -> (u64, u64) {
        filter(text).size.unwrap_or_else(|| panic!("{text}"))
    }

    fn modified(text: &str) -> (i64, i64) {
        filter(text).modified.unwrap_or_else(|| panic!("{text}"))
    }

    #[test]
    fn words_stay_and_filters_go() {
        let p = parsed("  Report size:>1mb *.pdf TYPE:Document foo:bar C:\\x ");
        assert_eq!(p.words, "Report *.pdf foo:bar C:\\x");
        assert_eq!(p.filter.size, Some((MB + 1, u64::MAX)));
        assert!(!p.filter.is_empty());
        assert!(filter("just words").is_empty());
        assert!(filter("").is_empty());
    }

    #[test]
    fn sizes_have_units_and_ranges() {
        assert_eq!(size("size:>1gb"), (GB + 1, u64::MAX));
        assert_eq!(size("size:>=1g"), (GB, u64::MAX));
        assert_eq!(size("size:<10KB"), (0, 10 * KB - 1));
        assert_eq!(size("size:<=10kib"), (0, 10 * KB));
        assert_eq!(size("size:1mb..50mb"), (MB, 50 * MB));
        assert_eq!(size("size:50mb..1mb"), (MB, 50 * MB));
        assert_eq!(size("size:1..5mb"), (MB, 5 * MB));
        assert_eq!(size("size:1mb.."), (MB, u64::MAX));
        assert_eq!(size("size:..1mb"), (0, MB));
        assert_eq!(size("size:>1.5mb"), (MB + MB / 2 + 1, u64::MAX));
        assert_eq!(size("size:>1,5mb"), size("size:>1.5mb"));
        assert_eq!(size("size:>1mb size:<2mb"), (MB + 1, 2 * MB - 1));
    }

    #[test]
    fn a_plain_size_is_as_exact_as_it_was_typed() {
        assert_eq!(size("size:1gb"), (GB, 2 * GB - 1));
        assert_eq!(size("size:300"), (300, 300));
        assert_eq!(size("size:0"), (0, 0));
        assert_eq!(size("size:0kb"), (0, 0));
        let (min, max) = size("size:1.5gb");
        assert_eq!(min, GB + GB / 2);
        assert!((GB / 10 - 2..GB / 10).contains(&(max - min)));
    }

    #[test]
    fn a_range_of_nothing_matches_nothing() {
        for text in ["size:<0", "size:>5mb size:<1mb"] {
            let f = filter(text);
            for size in [0, 1, MB, 6 * MB, u64::MAX] {
                assert!(!f.matches(b"a", false, Some(size), None), "{text}");
            }
        }
    }

    #[test]
    fn dates_are_local() {
        let midnight = utc(2026, 12, 21, 23, 0);
        assert_eq!(modified("modified:today"), (midnight, midnight + DAY));
        assert_eq!(modified("modified:yesterday"), (midnight - DAY, midnight));
        assert_eq!(
            modified("modified:2026-11"),
            (utc(2026, 10, 31, 23, 0), utc(2026, 11, 30, 23, 0))
        );
        assert_eq!(
            modified("modified:2026"),
            (utc(2025, 12, 31, 23, 0), utc(2026, 12, 31, 23, 0))
        );
        // Summer time.
        assert_eq!(
            modified("modified:2026-7-1"),
            (utc(2026, 6, 30, 22, 0), utc(2026, 7, 1, 22, 0))
        );
    }

    #[test]
    fn days_the_clocks_change_have_23_and_25_hours() {
        let length = |text| {
            let (from, until) = modified(text);
            (until - from) / HOUR
        };
        assert_eq!(length("modified:2026-03-28"), 24);
        assert_eq!(length("modified:2026-03-29"), 23);
        assert_eq!(length("modified:2026-10-25"), 25);
        assert_eq!(length("modified:2026-10-26"), 24);
    }

    /// Where clocks change at midnight, the day starts at 01:00 (skipped) or
    /// at the first of two midnights.
    #[test]
    fn midnights_skipped_or_repeated() {
        // From -3 to -2 at local midnight on 18 October 2026.
        let change = utc(2026, 10, 18, 3, 0);
        let forward = |t| if t < change { -3 * HOUR } else { -2 * HOUR };
        let clock = Clock {
            now: 0,
            offset: &forward,
        };
        assert_eq!(clock.day_start(days_to(2026, 10, 18)), change);
        // From -2 back to -3 at 01:00: 00:00 comes twice.
        let change = utc(2026, 2, 22, 3, 0);
        let back = |t| if t < change { -2 * HOUR } else { -3 * HOUR };
        let clock = Clock {
            now: 0,
            offset: &back,
        };
        let first = utc(2026, 2, 22, 2, 0);
        assert_eq!(clock.day_start(days_to(2026, 2, 22)), first);
    }

    #[test]
    fn dates_compare_whole_days() {
        let (from, until) = modified("modified:2026-01-05");
        assert_eq!(modified("modified:>2026-01-05"), (until, i64::MAX));
        assert_eq!(modified("modified:>=2026-01-05"), (from, i64::MAX));
        assert_eq!(modified("modified:<2026-01-05"), (i64::MIN, from));
        assert_eq!(modified("modified:<=2026-01-05"), (i64::MIN, until));
        assert_eq!(modified("modified:2026-01-05.."), (from, i64::MAX));
        assert_eq!(modified("modified:..2026-01-05"), (i64::MIN, until));
        assert_eq!(
            modified("modified:2026-01..2026-03"),
            (
                modified("modified:2026-01").0,
                modified("modified:2026-03").1
            )
        );
    }

    #[test]
    fn ages_count_back_from_now() {
        let now = utc(2026, 12, 21, 23, 30);
        let recent = filter("modified:<7d");
        let old = filter("modified:>7d");
        for (ago, is_recent) in [(0, true), (7 * DAY - 1, true), (7 * DAY + 1, false)] {
            let at = Some(now - ago);
            assert_eq!(recent.matches(b"a", false, None, at), is_recent, "{ago}");
            assert_eq!(old.matches(b"a", false, None, at), !is_recent, "{ago}");
        }
        assert_eq!(modified("modified:7d").0, now - 7 * DAY);
        assert_eq!(modified("modified:30min").0, now - 30 * MINUTE);
        assert_eq!(modified("modified:2w").0, now - 14 * DAY);
        assert_eq!(
            modified("modified:1w..2w"),
            (now - 14 * DAY, now - 7 * DAY + 1)
        );
        // 00:30 on 22 June is in summer time.
        assert_eq!(modified("modified:6m").0, utc(2026, 6, 21, 22, 30));
        assert_eq!(modified("modified:1y").0, utc(2025, 12, 21, 23, 30));
    }

    #[test]
    fn a_month_ago_stays_in_the_month_before() {
        let clock = Clock {
            now: utc(2026, 3, 31, 12, 0),
            offset: &|_| 0,
        };
        let p = parse("modified:1m", &clock);
        assert_eq!(p.filter.modified.unwrap().0, utc(2026, 2, 28, 12, 0));
        let p = parse("modified:25mo", &clock);
        assert_eq!(p.filter.modified.unwrap().0, utc(2024, 2, 29, 12, 0));
    }

    #[test]
    fn dates_and_days_convert_both_ways() {
        assert_eq!(days_to(1970, 1, 1), 0);
        assert_eq!(days_to(2000, 3, 1), 11_017);
        for day in (-140_000..100_000).step_by(17) {
            let (y, m, d) = date_of(day);
            assert_eq!(days_to(y, m, d), day);
            assert!((1..=days_in(y, m)).contains(&d));
        }
    }

    #[test]
    fn types_and_extensions() {
        let f = filter("type:images,video");
        assert!(f.matches(b"Holiday.JPG", false, None, None));
        assert!(f.matches(b"a.b.mkv", false, None, None));
        assert!(!f.matches(b"a.txt", false, None, None));
        assert!(!f.matches(b"jpg", false, None, None));
        assert!(!f.matches(b".png", false, None, None), "a hidden file");
        assert!(!f.matches(b"folder.png", true, None, None));

        let f = filter("ext:.JPG,*.tar.gz ext:\u{c4}b");
        assert!(f.matches(b"a.jpg", false, None, None));
        assert!(f.matches(b"a.TAR.gz", false, None, None));
        assert!(!f.matches(b"a.gz", false, None, None));
        assert!(f.matches("a.\u{e4}B".as_bytes(), false, None, None));

        // Both must match.
        let both = filter("type:image ext:png,txt");
        assert_eq!(both.files, Files::Extensions(vec!["png".into()]));
        let neither = filter("type:image ext:txt");
        assert!(!neither.matches(b"a.txt", false, None, None));
        assert!(!neither.matches(b"a.png", false, None, None));
    }

    #[test]
    fn folders_come_only_when_asked_for() {
        for text in ["size:>1", "modified:today", "ext:rs", "type:file"] {
            assert!(!filter(text).folders, "{text}");
        }
        let f = filter("type:folder");
        assert!(f.matches(b"src", true, None, None));
        assert!(!f.matches(b"a.rs", false, None, None));
        let f = filter("type:folder size:>1gb");
        assert!(f.matches(b"src", true, Some(2 * GB), None));
        assert!(!f.matches(b"src", true, Some(1), None));
        let f = filter("type:folder,image");
        assert!(f.matches(b"src", true, None, None) && f.matches(b"a.png", false, None, None));
        assert!(!f.matches(b"a.rs", false, None, None));

        let p = parsed("type:folder modified:today");
        assert_eq!(p.problems.len(), 1);
        assert_eq!(p.problems[0].word, "modified:today");
        assert_eq!(p.filter.modified, None);
    }

    #[test]
    fn unknown_sizes_and_dates_do_not_match() {
        assert!(!filter("size:<1gb").matches(b"a", false, None, Some(0)));
        assert!(!filter("modified:>1y").matches(b"a", false, Some(0), None));
    }

    /// Typing a filter never reports it as wrong on the way.
    #[test]
    fn typing_shows_no_problems() {
        for text in [
            "size:>=1.5gib",
            "size:1mb..50mb",
            "modified:yesterday",
            "modified:today",
            "modified:<30min",
            "modified:>=2026-01-05",
            "modified:2026-10..2026-12",
            "type:documents,folder",
            "ext:jpg,png",
        ] {
            for end in 0..=text.len() {
                let typed = &text[..end];
                assert_eq!(parsed(typed).problems, [], "{typed}");
            }
        }
        for text in [
            "size:",
            "size:>",
            "size:..",
            "modified:20",
            "type:im",
            "ext:",
        ] {
            assert!(filter(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn wrong_filters_are_reported_and_not_applied() {
        for text in [
            "size:abc",
            "size:>1zb",
            "size:1.2.3mb",
            "size:-5",
            "size:99999999999999999999",
            "size:>9999999999tb",
            "modified:soon",
            "modified:7x",
            "modified:99999999999999999999d",
            "modified:2026-13",
            "modified:2026-02-30",
            "modified:2026-01-01-01",
            "modified:20260101",
            "modified:1500",
            "type:banana",
            "ext:j*g",
        ] {
            let p = parsed(text);
            assert_eq!(p.problems.len(), 1, "{text}");
            assert_eq!(p.problems[0].word, text);
            assert!(p.filter.is_empty(), "{text}");
            assert_eq!(p.words, "");
        }
        // The others still count.
        let p = parsed("note size:abc ext:md");
        assert_eq!((p.words.as_str(), p.problems.len()), ("note", 1));
        assert!(p.filter.matches(b"note.md", false, None, None));
    }

    /// Nothing typed or pasted can make it panic.
    #[test]
    fn odd_text_is_no_trouble() {
        let values = [
            "",
            ".",
            "..",
            "...",
            "....",
            ">",
            "<=",
            ">..",
            "=",
            "-",
            "--",
            "0",
            "0-0",
            "9999",
            "9999-12-31",
            "1000000y",
            "18446744073709551615",
            "1.",
            ".5",
            ",",
            ",,",
            "é",
            "7é",
            "2026-é",
            "1..é",
            "ß",
            "\u{130}",
            "日本",
            "*",
            "*.",
            "0.0000000000000001tb",
        ];
        for key in ["size", "modified", "type", "ext"] {
            for op in ["", ">", "<", ">=", "<=", "=", "..", "1.."] {
                for value in values {
                    let text = format!("{key}:{op}{value}");
                    let _ = parsed(&text)
                        .filter
                        .matches(b"a.b", false, Some(1), Some(1));
                }
            }
        }
    }
}
