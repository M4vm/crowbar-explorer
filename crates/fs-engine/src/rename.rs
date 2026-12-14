//! Batch rename: rules that turn many names into new ones, a preview that
//! says what each becomes and what is wrong with it, and an apply that
//! never overwrites and copes with names that swap or chain.
//!
//! The rules work on the name, the extension or both:
//! - Find, then Replace: plain text, or a regular expression (`$1` in
//!   Replace is its first group); case-sensitive or not; the first match
//!   or every match. An empty Find replaces the whole part.
//! - In Replace, `{n}` is a counter (from `Rules::start`, in the order the
//!   items are given), `{n:3}` the counter padded to 3 digits, and
//!   `{name}` the part's old text.
//! - Then the part's case can change (lower, UPPER, Title).
//!
//! [`preview`] is pure: the app runs it on every change of the rules.
//! [`apply`] touches the disk and blocks: run it on a thread of its own.

use regex::{NoExpand, Regex, RegexBuilder};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

/// Which part of a name the rules change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Part {
    /// The name before the extension (all of a folder's name).
    #[default]
    Name,
    /// The extension, after the last dot (folders have none).
    Extension,
    /// The whole name.
    Both,
}

/// A change of case, after the replacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Case {
    #[default]
    Keep,
    Lower,
    Upper,
    /// Each word's first letter upper, the rest lower.
    Title,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    pub find: String,
    pub replace: String,
    pub regex: bool,
    pub match_case: bool,
    /// Every match, not only the first.
    pub all: bool,
    pub part: Part,
    pub case: Case,
    /// The counter's first value (`{n}`).
    pub start: u64,
}

impl Default for Rules {
    fn default() -> Rules {
        Rules {
            find: String::new(),
            replace: String::new(),
            regex: false,
            match_case: false,
            all: true,
            part: Part::Name,
            case: Case::Keep,
            start: 1,
        }
    }
}

/// An item to rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub path: PathBuf,
    pub is_dir: bool,
}

/// What is wrong with a new name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    Empty,
    /// It holds a character Windows does not allow in names.
    BadCharacter(char),
    /// It ends with a space or a dot, which Windows drops.
    BadEnd,
    /// CON, PRN, AUX, NUL, COM1-9, LPT1-9, with any extension.
    Reserved,
    /// Over 255 characters.
    TooLong,
    /// Another item in the batch gets the same name in the same folder.
    Duplicate,
    /// Something else in the folder has that name already.
    Taken,
    /// The old name is not valid Unicode, so the rules cannot read it.
    NotUnicode,
}

impl Problem {
    pub fn describe(self) -> String {
        match self {
            Problem::Empty => "the name is empty".into(),
            Problem::BadCharacter(c) if c.is_control() => "it holds a control character".into(),
            Problem::BadCharacter(c) => format!("names cannot hold {c}"),
            Problem::BadEnd => "names cannot end with a space or a dot".into(),
            Problem::Reserved => "Windows keeps that name for a device".into(),
            Problem::TooLong => "it is over 255 characters".into(),
            Problem::Duplicate => "another item gets the same name".into(),
            Problem::Taken => "something in the folder has that name".into(),
            Problem::NotUnicode => "the name is not valid Unicode".into(),
        }
    }
}

/// What one item becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// The new name, or `None` when it stays as it is.
    pub new: Option<String>,
    pub problem: Option<Problem>,
}

impl Preview {
    /// It changes, and nothing is wrong.
    pub fn ok(&self) -> bool {
        self.new.is_some() && self.problem.is_none()
    }
}

/// The rules ready to run: the expression compiled once.
pub struct Compiled {
    rules: Rules,
    find: Option<Regex>,
}

impl Rules {
    /// Compiles Find; a bad regular expression is an error to show.
    pub fn compile(&self) -> Result<Compiled, String> {
        let find = if self.find.is_empty() {
            None
        } else {
            let pattern = if self.regex {
                self.find.clone()
            } else {
                regex::escape(&self.find)
            };
            let re = RegexBuilder::new(&pattern)
                .case_insensitive(!self.match_case)
                .size_limit(1 << 20)
                .build()
                .map_err(|e| match e {
                    regex::Error::Syntax(s) => s,
                    other => other.to_string(),
                })?;
            Some(re)
        };
        Ok(Compiled {
            rules: self.clone(),
            find,
        })
    }
}

impl Compiled {
    /// The new name for `name`, the `index`th item (0-based).
    pub fn rename(&self, name: &str, is_dir: bool, index: usize) -> String {
        let (stem, ext) = split(name, is_dir);
        match self.rules.part {
            Part::Name => join(&self.change(stem, index), ext),
            Part::Extension if is_dir => name.to_owned(),
            Part::Extension => join(stem, Some(&self.change(ext.unwrap_or(""), index))),
            Part::Both => self.change(name, index),
        }
    }

    fn change(&self, text: &str, index: usize) -> String {
        let r = &self.rules;
        let counter = r.start.saturating_add(index as u64);
        let changed = match &self.find {
            None if r.replace.is_empty() => text.to_owned(),
            None => tokens(&r.replace, counter, text, false),
            Some(re) if r.regex => {
                let with = tokens(&r.replace, counter, text, true);
                if r.all {
                    re.replace_all(text, with.as_str()).into_owned()
                } else {
                    re.replace(text, with.as_str()).into_owned()
                }
            }
            Some(re) => {
                let with = tokens(&r.replace, counter, text, false);
                if r.all {
                    re.replace_all(text, NoExpand(&with)).into_owned()
                } else {
                    re.replace(text, NoExpand(&with)).into_owned()
                }
            }
        };
        match r.case {
            Case::Keep => changed,
            Case::Lower => changed.to_lowercase(),
            Case::Upper => changed.to_uppercase(),
            Case::Title => title_case(&changed),
        }
    }
}

/// `{n}`, `{n:WIDTH}` and `{name}` filled in. For a regular expression's
/// Replace, `$` in what is filled in is doubled so it stays text.
fn tokens(replace: &str, counter: u64, old: &str, for_regex: bool) -> String {
    let quote = |s: &str| {
        if for_regex {
            s.replace('$', "$$")
        } else {
            s.to_owned()
        }
    };
    let mut out = String::with_capacity(replace.len() + 8);
    let mut rest = replace;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        let token = after.find('}').map(|close| (&after[1..close], close));
        match token {
            Some(("name", close)) => {
                out.push_str(&quote(old));
                rest = &after[close + 1..];
            }
            Some(("n", close)) => {
                out.push_str(&counter.to_string());
                rest = &after[close + 1..];
            }
            Some((t, close))
                if t.strip_prefix("n:")
                    .is_some_and(|w| w.parse::<usize>().is_ok_and(|w| w <= 20)) =>
            {
                let width: usize = t[2..].parse().unwrap_or(0);
                out.push_str(&format!("{counter:0width$}"));
                rest = &after[close + 1..];
            }
            _ => {
                out.push('{');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = true;
    for c in text.chars() {
        if c.is_alphanumeric() || c == '\'' {
            if start {
                out.extend(c.to_uppercase());
            } else {
                out.extend(c.to_lowercase());
            }
            start = false;
        } else {
            out.push(c);
            start = true;
        }
    }
    out
}

/// The name before the last dot, and the extension after it. A folder, a
/// name with no dot, and one whose only dot leads (".gitignore") have no
/// extension.
pub fn split(name: &str, is_dir: bool) -> (&str, Option<&str>) {
    if is_dir {
        return (name, None);
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], Some(&name[dot + 1..])),
        _ => (name, None),
    }
}

fn join(stem: &str, ext: Option<&str>) -> String {
    match ext {
        Some(ext) if !ext.is_empty() => format!("{stem}.{ext}"),
        _ => stem.to_owned(),
    }
}

/// What Windows refuses in a name, if anything.
pub fn check_name(name: &str) -> Option<Problem> {
    if name.is_empty() {
        return Some(Problem::Empty);
    }
    if let Some(c) = name
        .chars()
        .find(|&c| c.is_control() || "<>:\"/\\|?*".contains(c))
    {
        return Some(Problem::BadCharacter(c));
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Some(Problem::BadEnd);
    }
    if name.encode_utf16().count() > 255 {
        return Some(Problem::TooLong);
    }
    let base = name.split('.').next().unwrap_or(name).trim_end();
    let upper = base.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.len() == 4
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0');
    reserved.then_some(Problem::Reserved)
}

/// What each of `items` becomes under `rules`. `taken` says whether a name
/// is already used in a folder (by something outside the batch, or by an
/// item of it); a name only freed by the batch itself counts as free.
pub fn preview(
    items: &[Item],
    rules: &Compiled,
    taken: &dyn Fn(&Path, &str) -> bool,
) -> Vec<Preview> {
    let mut out: Vec<Preview> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let Some(name) = item.path.file_name().and_then(OsStr::to_str) else {
                return Preview {
                    new: None,
                    problem: Some(Problem::NotUnicode),
                };
            };
            let new = rules.rename(name, item.is_dir, i);
            if new == name {
                return Preview {
                    new: None,
                    problem: None,
                };
            }
            Preview {
                problem: check_name(&new),
                new: Some(new),
            }
        })
        .collect();
    // Names each item has after the batch, to find duplicates and to know
    // which old names the batch frees; keyed by folder number, as Windows
    // compares names (without case).
    let mut folders: HashMap<&Path, usize> = HashMap::new();
    let folder: Vec<usize> = items
        .iter()
        .map(|item| {
            let dir = item.path.parent().unwrap_or(Path::new(""));
            let next = folders.len();
            *folders.entry(dir).or_insert(next)
        })
        .collect();
    let old_names: Vec<&str> = items
        .iter()
        .map(|item| item.path.file_name().and_then(OsStr::to_str).unwrap_or(""))
        .collect();
    let mut after: HashMap<(usize, String), u32> = HashMap::with_capacity(items.len());
    let mut before: HashSet<(usize, String)> = HashSet::with_capacity(items.len());
    for (i, p) in out.iter().enumerate() {
        let old = old_names[i];
        before.insert((folder[i], old.to_lowercase()));
        let final_name = p
            .new
            .as_deref()
            .filter(|_| p.problem.is_none())
            .unwrap_or(old);
        *after
            .entry((folder[i], final_name.to_lowercase()))
            .or_default() += 1;
    }
    for (i, p) in out.iter_mut().enumerate() {
        let (Some(new), None) = (&p.new, p.problem) else {
            continue;
        };
        let k = (folder[i], new.to_lowercase());
        if after.get(&k).copied().unwrap_or(0) > 1 {
            p.problem = Some(Problem::Duplicate);
            continue;
        }
        // Only the case changes: the same file, never taken.
        let case_only = old_names[i].to_lowercase() == k.1;
        // Held by an item of the batch that moves away: free after it.
        let freed = before.contains(&k);
        let dir = items[i].path.parent().unwrap_or(Path::new(""));
        if !case_only && !freed && taken(dir, new) {
            p.problem = Some(Problem::Taken);
        }
    }
    out
}

/// The names already in folders, each folder listed once, compared as
/// Windows does (without case). Lists on first use: off the UI thread.
#[derive(Default)]
pub struct Taken {
    folders: RefCell<HashMap<PathBuf, HashSet<String>>>,
}

impl Taken {
    /// Whether `dir` holds `name`. A folder that cannot be listed holds
    /// nothing here; renaming into it still never overwrites.
    pub fn has(&self, dir: &Path, name: &str) -> bool {
        let name = name.to_lowercase();
        let mut folders = self.folders.borrow_mut();
        if let Some(names) = folders.get(dir) {
            return names.contains(&name);
        }
        let names = names_in(dir);
        let has = names.contains(&name);
        folders.insert(dir.to_path_buf(), names);
        has
    }

    /// Forgets what was listed: after renaming.
    pub fn forget(&self) {
        self.folders.borrow_mut().clear();
    }
}

// The rename worker's thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn names_in(dir: &Path) -> HashSet<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return HashSet::new();
    };
    entries
        .filter_map(Result::ok)
        // Compared only, never used as a path.
        .map(|e| e.file_name().to_string_lossy().to_lowercase())
        .collect()
}

/// One rename done: undo is `to` back to `from`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub from: PathBuf,
    pub to: PathBuf,
}

/// The renames `(from, to)`, never overwriting. A target that another item
/// of the batch holds now (a swap, a chain: a→b, b→c) is reached through a
/// temporary name. Each result is for the rename at its index.
pub fn apply(renames: &[(PathBuf, PathBuf)]) -> Vec<io::Result<Done>> {
    let lower = |p: &Path| p.as_os_str().to_string_lossy().to_lowercase();
    let sources: HashMap<String, usize> = renames
        .iter()
        .enumerate()
        .map(|(i, (from, _))| (lower(from), i))
        .collect();
    // Renames whose target another item of the batch holds now.
    let blocked: Vec<bool> = renames
        .iter()
        .enumerate()
        .map(|(i, (_, to))| sources.get(&lower(to)).is_some_and(|&j| j != i))
        .collect();
    let mut results: Vec<Option<io::Result<Done>>> = (0..renames.len()).map(|_| None).collect();
    let mut temps: Vec<Option<PathBuf>> = vec![None; renames.len()];
    // 1. The blocked ones step aside to a temporary name.
    for (i, (from, _)) in renames.iter().enumerate() {
        if !blocked[i] {
            continue;
        }
        let temp = temp_name(from, i);
        match crate::queue::rename_no_replace(from, &temp) {
            Ok(()) => temps[i] = Some(temp),
            Err(e) => results[i] = Some(Err(e)),
        }
    }
    // 2. The rest go straight to their names.
    for (i, (from, to)) in renames.iter().enumerate() {
        if blocked[i] {
            continue;
        }
        results[i] = Some(crate::queue::rename_no_replace(from, to).map(|()| Done {
            from: from.clone(),
            to: to.clone(),
        }));
    }
    // 3. The blocked ones, from their temporary names; one that cannot go
    // goes back to its old name.
    for (i, (from, to)) in renames.iter().enumerate() {
        let Some(temp) = temps[i].take() else {
            continue;
        };
        results[i] = Some(match crate::queue::rename_no_replace(&temp, to) {
            Ok(()) => Ok(Done {
                from: from.clone(),
                to: to.clone(),
            }),
            Err(e) => {
                let back = crate::queue::rename_no_replace(&temp, from);
                Err(match back {
                    Ok(()) => e,
                    Err(_) => {
                        io::Error::new(e.kind(), format!("{e}; it is left as {}", temp.display()))
                    }
                })
            }
        });
    }
    results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err(io::Error::other("not run"))))
        .collect()
}

/// Undoes what `apply` did, newest first.
pub fn undo(done: &[Done]) -> Vec<io::Result<Done>> {
    let back: Vec<(PathBuf, PathBuf)> = done
        .iter()
        .map(|d| (d.to.clone(), d.from.clone()))
        .collect();
    apply(&back)
}

/// A name next to `path` that nothing else uses.
fn temp_name(path: &Path, i: usize) -> PathBuf {
    let dir = path.parent().unwrap_or(Path::new(""));
    dir.join(format!(
        ".crowbar-rename-{}-{i}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(find: &str, replace: &str) -> Rules {
        Rules {
            find: find.into(),
            replace: replace.into(),
            ..Rules::default()
        }
    }

    fn one(r: &Rules, name: &str) -> String {
        r.compile().unwrap().rename(name, false, 0)
    }

    #[test]
    fn plain_text_replaces_in_the_name_without_case() {
        let r = rules("IMG", "Photo");
        assert_eq!(one(&r, "img_001.jpg"), "Photo_001.jpg");
        // Only the name, not the extension.
        assert_eq!(one(&r, "a.img"), "a.img");
        // Special characters are text, not a pattern.
        assert_eq!(one(&rules("(1)", "-1"), "a (1).txt"), "a -1.txt");
        assert_eq!(one(&rules("a", "$1"), "a.txt"), "$1.txt");
        let mut first = rules("a", "b");
        first.all = false;
        assert_eq!(one(&first, "aaa.txt"), "baa.txt");
        let mut exact = rules("IMG", "x");
        exact.match_case = true;
        assert_eq!(one(&exact, "img.jpg"), "img.jpg");
    }

    #[test]
    fn regular_expressions_use_groups() {
        let mut r = rules(r"(\d{4})-(\d{2})-(\d{2})", "$3.$2.$1");
        r.regex = true;
        assert_eq!(one(&r, "report 2026-12-14.pdf"), "report 14.12.2026.pdf");
        let mut bad = rules("(", "");
        bad.regex = true;
        assert!(bad.compile().is_err());
    }

    #[test]
    fn counters_and_the_old_name_fill_in() {
        let r = rules("", "Trip {n:3} - {name}").compile().unwrap();
        assert_eq!(r.rename("beach.jpg", false, 0), "Trip 001 - beach.jpg");
        assert_eq!(r.rename("sea.jpg", false, 41), "Trip 042 - sea.jpg");
        let mut from = rules("", "{n}");
        from.start = 10;
        assert_eq!(from.compile().unwrap().rename("x.png", false, 2), "12.png");
        // `$` in an old name stays text in a regular expression's Replace.
        let mut re = rules("^", "{name}-");
        re.regex = true;
        re.all = false;
        assert_eq!(one(&re, "$5.txt"), "$5-$5.txt");
        // Not a token: kept as it is.
        assert_eq!(one(&rules("", "{x} {n:abc}"), "a.txt"), "{x} {n:abc}.txt");
    }

    #[test]
    fn parts_and_case() {
        let mut ext = rules("jpeg", "jpg");
        ext.part = Part::Extension;
        assert_eq!(one(&ext, "a.JPEG"), "a.jpg");
        let mut upper = rules("", "");
        upper.part = Part::Extension;
        upper.case = Case::Upper;
        assert_eq!(one(&upper, "a.jpg"), "a.JPG");
        let mut title = rules("", "");
        title.case = Case::Title;
        assert_eq!(
            one(&title, "the quick-brown fox.TXT"),
            "The Quick-Brown Fox.TXT"
        );
        let mut both = rules(".", "_");
        both.part = Part::Both;
        assert_eq!(one(&both, "a.b.c"), "a_b_c");
        // Folders have no extension.
        let r = rules("b", "x").compile().unwrap();
        assert_eq!(r.rename("a.b", true, 0), "a.x");
        assert_eq!(split(".gitignore", false), (".gitignore", None));
        assert_eq!(split("a.tar.gz", false), ("a.tar", Some("gz")));
    }

    #[test]
    fn bad_names_are_found() {
        assert_eq!(check_name(""), Some(Problem::Empty));
        assert_eq!(check_name("a:b"), Some(Problem::BadCharacter(':')));
        assert_eq!(check_name("a."), Some(Problem::BadEnd));
        assert_eq!(check_name("a "), Some(Problem::BadEnd));
        assert_eq!(check_name("CON"), Some(Problem::Reserved));
        assert_eq!(check_name("nul.txt"), Some(Problem::Reserved));
        assert_eq!(check_name("com1.log"), Some(Problem::Reserved));
        assert_eq!(check_name("com0"), None);
        assert_eq!(check_name("console.txt"), None);
        assert_eq!(check_name(&"a".repeat(256)), Some(Problem::TooLong));
        assert_eq!(check_name("fine name.txt"), None);
    }

    fn items(dir: &Path, names: &[&str]) -> Vec<Item> {
        names
            .iter()
            .map(|n| Item {
                path: dir.join(n),
                is_dir: false,
            })
            .collect()
    }

    #[test]
    fn previews_find_duplicates_and_taken_names() {
        let dir = Path::new("/x");
        let all = items(dir, &["a1.txt", "a2.txt", "b.txt"]);
        // Both become "a.txt": duplicates.
        let mut r = rules(r"\d", "");
        r.regex = true;
        let p = preview(&all, &r.compile().unwrap(), &|_, _| false);
        assert_eq!(p[0].problem, Some(Problem::Duplicate));
        assert_eq!(p[1].problem, Some(Problem::Duplicate));
        assert_eq!(
            p[2],
            Preview {
                new: None,
                problem: None
            }
        );
        // A name used outside the batch is taken...
        let r = rules("a1", "c").compile().unwrap();
        let p = preview(&all, &r, &|_, n| n == "c.txt");
        assert_eq!(p[0].problem, Some(Problem::Taken));
        // ...but one the batch frees is not: a1→a2 while a2→a3.
        let chain = rules("", "a{n}");
        let chain = Rules { start: 2, ..chain }.compile().unwrap();
        let both = items(dir, &["a1.txt", "a2.txt"]);
        let p = preview(&both, &chain, &|_, n| n == "a2.txt" || n == "a1.txt");
        assert_eq!(p[0].new.as_deref(), Some("a2.txt"));
        assert!(p[0].ok() && p[1].ok(), "{p:?}");
        let rename_to_other = Rules {
            find: "a1".into(),
            replace: "b".into(),
            ..Rules::default()
        };
        // "b.txt" is held by the batch's third item, which stays: a duplicate.
        let p = preview(&all, &rename_to_other.compile().unwrap(), &|_, n| {
            n == "b.txt"
        });
        assert_eq!(p[0].problem, Some(Problem::Duplicate));
        // Case only: the same file.
        let mut upper = rules("", "");
        upper.case = Case::Upper;
        let p = preview(&all[..1], &upper.compile().unwrap(), &|_, _| true);
        assert!(p[0].ok(), "{:?}", p[0]);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crowbar-rename-{name}-{}", std::process::id()));
        #[allow(clippy::disallowed_methods)] // Test setup.
        {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
        }
        dir
    }

    #[allow(clippy::disallowed_methods)] // Test setup and checks.
    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    #[allow(clippy::disallowed_methods)] // Test checks.
    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[allow(clippy::disallowed_methods)] // Test checks.
    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn swaps_and_chains_rename_without_losing_anything() {
        let dir = scratch("swap");
        write(&dir.join("a.txt"), "A");
        write(&dir.join("b.txt"), "B");
        write(&dir.join("c.txt"), "C");
        // a→b, b→c, c→a: a cycle.
        let renames = vec![
            (dir.join("a.txt"), dir.join("b.txt")),
            (dir.join("b.txt"), dir.join("c.txt")),
            (dir.join("c.txt"), dir.join("a.txt")),
        ];
        let done: Vec<Done> = apply(&renames).into_iter().map(Result::unwrap).collect();
        assert_eq!(read(&dir.join("b.txt")), "A");
        assert_eq!(read(&dir.join("c.txt")), "B");
        assert_eq!(read(&dir.join("a.txt")), "C");
        assert_eq!(names(&dir), ["a.txt", "b.txt", "c.txt"]);
        // Undo puts every name back.
        for r in undo(&done) {
            r.unwrap();
        }
        assert_eq!(read(&dir.join("a.txt")), "A");
        assert_eq!(read(&dir.join("b.txt")), "B");
        assert_eq!(read(&dir.join("c.txt")), "C");
        #[allow(clippy::disallowed_methods)] // Test cleanup.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_is_overwritten() {
        let dir = scratch("taken");
        write(&dir.join("a.txt"), "A");
        write(&dir.join("keep.txt"), "K");
        let r = apply(&[(dir.join("a.txt"), dir.join("keep.txt"))]);
        assert!(r[0].is_err());
        assert_eq!(read(&dir.join("keep.txt")), "K");
        assert_eq!(read(&dir.join("a.txt")), "A");
        // A blocked rename that then fails goes back to its old name.
        write(&dir.join("b.txt"), "B");
        let r = apply(&[
            (dir.join("a.txt"), dir.join("b.txt")),
            (dir.join("b.txt"), dir.join("keep.txt")),
        ]);
        assert!(r[1].is_err());
        assert!(r[0].is_err(), "b.txt is still held");
        assert_eq!(names(&dir), ["a.txt", "b.txt", "keep.txt"]);
        assert_eq!(read(&dir.join("a.txt")), "A");
        assert_eq!(read(&dir.join("b.txt")), "B");
        #[allow(clippy::disallowed_methods)] // Test cleanup.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn taken_names_are_listed_once_without_case() {
        let dir = scratch("names");
        write(&dir.join("Report.TXT"), "");
        let taken = Taken::default();
        assert!(taken.has(&dir, "report.txt"));
        assert!(!taken.has(&dir, "other.txt"));
        // Listed once: a new file is not seen until forgotten.
        write(&dir.join("other.txt"), "");
        assert!(!taken.has(&dir, "other.txt"));
        taken.forget();
        assert!(taken.has(&dir, "OTHER.txt"));
        assert!(!taken.has(&dir.join("missing"), "x"));
        #[allow(clippy::disallowed_methods)] // Test cleanup.
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only the case of a name changes: the same file, renamed in place.
    #[cfg(windows)]
    #[test]
    fn case_only_renames_work() {
        let dir = scratch("case");
        write(&dir.join("a.txt"), "A");
        let r = apply(&[(dir.join("a.txt"), dir.join("A.txt"))]);
        r.into_iter().for_each(|r| {
            r.unwrap();
        });
        assert_eq!(names(&dir), ["A.txt"]);
        #[allow(clippy::disallowed_methods)] // Test cleanup.
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 100,000 names through the rules: what each keystroke costs.
    #[test]
    #[ignore]
    fn preview_timing() {
        let dir = Path::new("C:/x");
        let names: Vec<String> = (0..100_000).map(|i| format!("IMG_{i:06}.jpg")).collect();
        let all: Vec<Item> = names
            .iter()
            .map(|n| Item {
                path: dir.join(n),
                is_dir: false,
            })
            .collect();
        for (what, r) in [
            ("plain", rules("IMG", "Photo")),
            ("counter", rules("", "Trip {n:5}")),
            (
                "regex",
                Rules {
                    find: r"IMG_(\d+)".into(),
                    replace: "$1 photo".into(),
                    regex: true,
                    ..Rules::default()
                },
            ),
        ] {
            let c = r.compile().unwrap();
            let t = std::time::Instant::now();
            let p = preview(&all, &c, &|_, _| false);
            println!("{what}: {:?} for {}", t.elapsed(), p.len());
        }
    }
}
