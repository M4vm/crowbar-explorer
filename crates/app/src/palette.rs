//! The command palette (Ctrl+P): every command, and the places to go to,
//! found by typing a few letters of their name.
//!
//! Matching is a subsequence match ("nf" finds "New folder") scored like
//! VS Code's: letters at the start of a word and letters in a row count
//! most, a match at the very start more. The list is small (a few hundred
//! entries at most), so it is matched again on every key.

use crate::ui::address::NavCommand;
use crate::ui::command_bar::Ask;
use std::path::PathBuf;

/// What an entry does.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A command bar button.
    Ask(Ask),
    /// Back, Forward, Up, Refresh, or a folder to open.
    Nav(NavCommand),
    /// A file: open its folder and select it.
    Reveal(PathBuf),
    /// "What's eating my disk?", by the drive's root.
    DiskMap(PathBuf),
    /// Focus the search box.
    Search,
    /// Open the quick filter's bar over the list.
    QuickFilter,
    /// Edit the address (Ctrl+L).
    EditAddress,
    /// Light, dark, or as Windows (`None`).
    Theme(Option<egui::Theme>),
    /// Windows' accent colour (true) or Crowbar's signal orange.
    WindowsAccent(bool),
    /// Frame times (F12).
    FrameTimes,
    /// Open a saved search.
    Saved(crate::saved::SavedSearch),
    /// Tabs and panes.
    Tab(TabAction),
    /// Ask GitHub for new versions once a day (true), or never.
    Updates(bool),
    /// The index of this computer's disks, on or off (Linux).
    #[cfg(target_os = "linux")]
    SearchIndex(bool),
    /// Folders opened from other programs: as tabs here, or a window each.
    OneWindow(bool),
    /// Ask GitHub now, and say the answer.
    CheckUpdates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabAction {
    New,
    NewWindow,
    Close,
    Next,
    Split,
    OtherPane,
    /// The selected folders, each in a tab of its own.
    OpenSelected,
}

/// What kind of entry: shown on the right of commands, and orders the list
/// when nothing is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Command,
    Place,
    Recent,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub title: String,
    /// A path or a hint, weak, after the title.
    pub detail: String,
    /// Its keyboard shortcut, if it has one.
    pub keys: &'static str,
    pub group: Group,
    pub enabled: bool,
    pub action: Action,
}

impl Entry {
    pub fn command(title: &str, keys: &'static str, enabled: bool, action: Action) -> Entry {
        Entry {
            title: title.to_owned(),
            detail: String::new(),
            keys,
            group: Group::Command,
            enabled,
            action,
        }
    }
}

/// An entry that matched, with the title's matched characters (char
/// indexes) for highlighting.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub index: usize,
    pub score: i32,
    pub hits: Vec<usize>,
}

/// Scores `query` against `text`: `None` unless every query character
/// appears in order (case ignored). Spaces in the query are skipped.
pub fn score(query: &str, text: &str) -> Option<(i32, Vec<usize>)> {
    let text: Vec<char> = text.chars().collect();
    let lower: Vec<char> = text.iter().map(|c| fold(*c)).collect();
    let wanted: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(fold)
        .collect();
    if wanted.is_empty() {
        return Some((0, Vec::new()));
    }
    // Greedy from the left would miss "nf" -> "New Folder"'s word starts in
    // favour of "New foldEr"-like letters; so each query letter prefers the
    // next word start that still lets the rest match, else the next letter.
    let mut hits = Vec::with_capacity(wanted.len());
    let mut at = 0;
    for (k, &w) in wanted.iter().enumerate() {
        let rest = &wanted[k + 1..];
        let fits = |i: usize| lower[i] == w && is_subsequence(rest, &lower[i + 1..]);
        let start = (at..lower.len()).find(|&i| word_start(&text, i) && fits(i));
        let any = || (at..lower.len()).find(|&i| fits(i));
        let i = start.or_else(any)?;
        hits.push(i);
        at = i + 1;
    }
    let mut score = 0;
    for (n, &i) in hits.iter().enumerate() {
        score += 1;
        if word_start(&text, i) {
            score += 8;
        }
        if n > 0 && hits[n - 1] + 1 == i {
            score += 5;
        }
    }
    if hits.first() == Some(&0) {
        score += 6;
    }
    // Shorter titles first among equals.
    score -= text.len() as i32 / 8;
    Some((score, hits))
}

fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn word_start(text: &[char], i: usize) -> bool {
    i == 0
        || matches!(text[i - 1], ' ' | '\\' | '/' | '-' | '_' | '.' | '(' | ':')
        || (text[i].is_uppercase() && text[i - 1].is_lowercase())
}

fn is_subsequence(wanted: &[char], text: &[char]) -> bool {
    let mut it = text.iter();
    wanted.iter().all(|w| it.any(|c| c == w))
}

/// The entries matching `query`, best first. With nothing typed: commands
/// used lately first (most recent first), then the list's own order.
pub fn rank(entries: &[Entry], query: &str, used: &[String]) -> Vec<Found> {
    let mut found: Vec<Found> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, e)| {
            let (mut score, hits) = score(query, &e.title)
                .or_else(|| score(query, &e.detail).map(|(s, _)| (s - 4, Vec::new())))?;
            if let Some(pos) = used.iter().position(|u| *u == e.title) {
                score += 20 - pos.min(19) as i32;
            }
            if !e.enabled {
                score -= 30;
            }
            Some(Found { index, score, hits })
        })
        .collect();
    if query.trim().is_empty() {
        found.sort_by_key(|f| {
            let e = &entries[f.index];
            let recent = used
                .iter()
                .position(|u| *u == e.title)
                .unwrap_or(usize::MAX);
            (recent, !e.enabled, e.group)
        });
    } else {
        found.sort_by_key(|f| -f.score);
    }
    found
}

/// An entry for the typed text when it looks like a path ("C:\\x",
/// "\\\\server\\share", "~/x", elsewhere than on Windows "/x"; quoted or not):
/// go there.
pub fn path_entry(query: &str) -> Option<Entry> {
    let q = query.trim().trim_matches('"');
    let typed = std::path::Path::new(q);
    let from_home = typed.starts_with("~") && crate::nav::home().is_some();
    let path = if from_home || (cfg!(not(windows)) && typed.is_absolute()) {
        // Read as the address bar does; no relative path gets here.
        crate::nav::parse_typed_path(q, std::path::Path::new(""))?
    } else if q.len() >= 2 && (q.as_bytes()[1] == b':' || q.starts_with(r"\\")) {
        crate::nav::drive_root_if_bare(typed).into_owned()
    } else {
        return None;
    };
    Some(Entry {
        title: format!("Go to {q}"),
        detail: "the typed path".into(),
        keys: "",
        group: Group::Place,
        enabled: true,
        action: Action::Nav(NavCommand::Go(path)),
    })
}

/// The palette's state while it is open.
#[derive(Default)]
pub struct Palette {
    open: bool,
    pub query: String,
    /// The highlighted row in the ranked list.
    pub chosen: usize,
    /// Titles run this session, most recent first.
    used: Vec<String>,
    /// Focus the field on the next frame.
    pub focus: bool,
}

impl Palette {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.chosen = 0;
        self.focus = true;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn used(&self) -> &[String] {
        &self.used
    }

    /// Remembers that `title` ran, for the empty list's order.
    pub fn ran(&mut self, title: &str) {
        self.used.retain(|u| u != title);
        self.used.insert(0, title.to_owned());
        self.used.truncate(20);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(entries: &[Entry], found: &[Found]) -> Vec<String> {
        found
            .iter()
            .map(|f| entries[f.index].title.clone())
            .collect()
    }

    fn list() -> Vec<Entry> {
        let c = |t: &str| Entry::command(t, "", true, Action::Search);
        vec![
            c("New folder"),
            c("Navigation pane"),
            c("Properties"),
            c("Paste"),
            c("Preview pane"),
            c("Refresh"),
            c("Select all"),
        ]
    }

    /// `cargo test --release -p crowbar-app palette_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn palette_timing() {
        let mut e = list();
        for i in 0..93 {
            e.push(Entry::command(
                &format!("Go to Some Folder Number {i}"),
                "",
                true,
                Action::Search,
            ));
        }
        for query in ["", "nf", "folder 42", "zzz"] {
            let t = std::time::Instant::now();
            for _ in 0..1000 {
                std::hint::black_box(rank(&e, query, &[]));
            }
            let each = t.elapsed().as_secs_f64() * 1e6 / 1000.0;
            println!("rank {} entries, {query:?}: {each:.1} us", e.len());
        }
    }

    #[test]
    fn letters_must_come_in_order() {
        assert!(score("nf", "New folder").is_some());
        assert!(score("fn", "New folder").is_none());
        assert!(score("NEW FOL", "New folder").is_some());
        assert!(score("x", "New folder").is_none());
    }

    #[test]
    fn word_starts_are_preferred() {
        let (_, hits) = score("nf", "New folder").unwrap();
        assert_eq!(hits, [0, 4]);
        let (_, hits) = score("pp", "Preview pane").unwrap();
        assert_eq!(hits, [0, 8]);
    }

    #[test]
    fn the_best_match_comes_first() {
        let e = list();
        assert_eq!(titles(&e, &rank(&e, "nf", &[]))[0], "New folder");
        assert_eq!(titles(&e, &rank(&e, "pp", &[]))[0], "Preview pane");
        assert_eq!(titles(&e, &rank(&e, "pa", &[]))[0], "Paste");
        assert_eq!(titles(&e, &rank(&e, "nav", &[]))[0], "Navigation pane");
    }

    #[test]
    fn used_commands_come_first_when_nothing_is_typed() {
        let e = list();
        let used = vec!["Refresh".to_owned(), "Paste".to_owned()];
        let got = titles(&e, &rank(&e, "", &used));
        assert_eq!(&got[..3], ["Refresh", "Paste", "New folder"]);
        assert_eq!(got.len(), e.len());
    }

    #[test]
    fn disabled_entries_sink() {
        let mut e = list();
        e[3].enabled = false; // Paste
        assert_ne!(titles(&e, &rank(&e, "pa", &[]))[0], "Paste");
    }

    #[test]
    fn details_match_too() {
        let mut e = list();
        e.push(Entry {
            title: "Downloads".into(),
            detail: r"C:\Users\me\Downloads".into(),
            keys: "",
            group: Group::Place,
            enabled: true,
            action: Action::Search,
        });
        assert_eq!(titles(&e, &rank(&e, "users", &[])), ["Downloads"]);
    }

    #[test]
    fn typed_paths_become_an_entry() {
        let e = path_entry(r"C:\Windows").unwrap();
        assert_eq!(
            e.action,
            Action::Nav(NavCommand::Go(PathBuf::from(r"C:\Windows")))
        );
        assert!(path_entry(r"\\server\share").is_some());
        assert!(path_entry("\"E:\\project\"").is_some());
        assert!(path_entry("new folder").is_none());
        assert!(path_entry("c").is_none());
        assert!(path_entry("home/me").is_none());
        let goes = |typed: &str| path_entry(typed).map(|e| e.action);
        let to = |path: PathBuf| Some(Action::Nav(NavCommand::Go(path)));
        let home = crate::nav::home().unwrap();
        assert_eq!(goes("~"), to(home.clone()));
        assert_eq!(goes("~/Docs"), to(home.join("Docs")));
        assert_eq!(goes("~x"), None);
        if cfg!(not(windows)) {
            assert_eq!(goes("/"), to(PathBuf::from("/")));
            assert_eq!(goes(" /home/me "), to(PathBuf::from("/home/me")));
            assert_eq!(goes("\"/a b/../c\""), to(PathBuf::from("/c")));
        }
    }

    #[test]
    fn the_palette_remembers_what_ran() {
        let mut p = Palette::default();
        p.ran("A");
        p.ran("B");
        p.ran("A");
        assert_eq!(p.used(), ["A", "B"]);
        p.open();
        assert!(p.is_open() && p.query.is_empty() && p.focus);
    }
}
