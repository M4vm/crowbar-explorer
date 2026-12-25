//! Saved searches: a search's text and where it looks, listed in the nav
//! pane and opened like folders.
//!
//! Kept in `%LOCALAPPDATA%\Crowbar Explorer\saved-searches.txt`, one per
//! line. The file is read and written on a thread of its own
//! ("crowbar-saved"), never on the UI thread. That thread makes each change
//! in the list the file holds by then, so windows do not undo each other's,
//! and sends the result back.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crossbeam_channel::{Receiver, Sender};

use crate::search::Scope;

/// The file's first line.
const HEADER: &str = "crowbar saved searches 1";
/// Kept at most.
pub const MAX: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSearch {
    pub text: String,
    pub scope: Scope,
}

impl SavedSearch {
    /// What the nav pane shows on the right: the folder's name, or "All
    /// drives".
    pub fn place(&self) -> String {
        match &self.scope {
            Scope::AllDrives => "All drives".to_owned(),
            Scope::Folder(path) => crate::app::folder_name(path),
        }
    }

    /// For a tooltip: "*.dll in C:\Windows" (display only).
    pub fn describe(&self) -> String {
        match &self.scope {
            Scope::AllDrives => format!("{} on all drives", self.text),
            Scope::Folder(path) => format!("{} in {}", self.text, path.display()),
        }
    }
}

/// The saved searches, as last read or changed.
pub struct SavedSearches {
    list: Vec<SavedSearch>,
    /// To and from the file's thread; none when there is no file.
    file: Option<Link>,
}

struct Link {
    changes: Sender<Change>,
    /// Changes sent.
    sent: u64,
    /// The file's list, with that many changes in it.
    lists: Receiver<(u64, Vec<SavedSearch>)>,
}

#[derive(Debug, Clone)]
enum Change {
    Add(SavedSearch),
    Remove(SavedSearch),
}

impl Change {
    /// Makes the change in `list`; false if there is nothing to change.
    fn apply(&self, list: &mut Vec<SavedSearch>) -> bool {
        let before = list.len();
        match self {
            Change::Add(s) if list.len() < MAX && !list.contains(s) => list.push(s.clone()),
            Change::Add(_) => {}
            Change::Remove(s) => list.retain(|kept| kept != s),
        }
        list.len() != before
    }
}

impl SavedSearches {
    /// Reads the user's file on a thread; `notify` wakes the UI when it is in.
    pub fn start(notify: impl Fn() + Send + 'static) -> Self {
        Self::with_file(crate::keep::file_of("saved-searches"), notify)
    }

    /// As [`Self::start`], with this file (none: nothing is kept).
    pub fn with_file(file: Option<PathBuf>, notify: impl Fn() + Send + 'static) -> Self {
        let file = file.and_then(|file| {
            let (changes, asked) = crossbeam_channel::unbounded();
            let (list, lists) = crossbeam_channel::unbounded();
            std::thread::Builder::new()
                .name("crowbar-saved".into())
                .spawn(move || keep(&file, &asked, &list, notify))
                .ok()?;
            Some(Link {
                changes,
                sent: 0,
                lists,
            })
        });
        Self {
            list: Vec::new(),
            file,
        }
    }

    /// Takes the file's list as it is read and after each change, but not
    /// one that lacks a change made here since.
    pub fn poll(&mut self) {
        let Some(link) = &self.file else {
            return;
        };
        for (changes, list) in link.lists.try_iter() {
            if changes == link.sent {
                self.list = list;
            }
        }
    }

    /// Blocks until the file has every change made here (tests only).
    #[cfg(test)]
    fn wait(&mut self) {
        while let Some(link) = &self.file {
            let (changes, list) = link.lists.recv().expect("the thread runs");
            if changes == link.sent {
                self.list = list;
                return;
            }
        }
    }

    pub fn list(&self) -> &[SavedSearch] {
        &self.list
    }

    pub fn contains(&self, search: &SavedSearch) -> bool {
        self.list.contains(search)
    }

    /// Saves `search` at the end; false if it is there already or the list
    /// is full.
    pub fn add(&mut self, mut search: SavedSearch) -> bool {
        // As the file will hold it: it is removed by its text.
        search.text = one_line(&search.text);
        self.change(Change::Add(search))
    }

    /// Forgets the search at `index`.
    pub fn remove(&mut self, index: usize) {
        if let Some(search) = self.list.get(index).cloned() {
            self.change(Change::Remove(search));
        }
    }

    /// Shown at once, then made in the file.
    fn change(&mut self, change: Change) -> bool {
        if !change.apply(&mut self.list) {
            return false;
        }
        if let Some(link) = &mut self.file {
            link.sent += 1;
            let _ = link.changes.send(change);
        }
        true
    }
}

/// The "crowbar-saved" thread: sends the file's list, then makes `changes`
/// in it until the app closes. One that could not be written is made again
/// with the next.
fn keep(
    file: &Path,
    changes: &Receiver<Change>,
    lists: &Sender<(u64, Vec<SavedSearch>)>,
    notify: impl Fn(),
) {
    let tell = |e: std::io::Error| eprintln!("saved searches: {}: {e}", file.display());
    match crate::keep::read(file) {
        Ok(text) => {
            let _ = lists.send((0, parse(&text.unwrap_or_default())));
            notify();
        }
        Err(e) => tell(e),
    }
    let mut made = 0;
    let mut owed = Vec::new();
    while let Ok(change) = changes.recv() {
        owed.push(change);
        owed.extend(changes.try_iter());
        let mut now = None;
        let written = crate::keep::update(file, |text| {
            let mut list = parse(text.unwrap_or_default());
            for change in &owed {
                change.apply(&mut list);
            }
            let text = format(&list);
            now = Some(list);
            text
        });
        let count = made + owed.len() as u64;
        // None: the file could not be read. The window keeps what it shows.
        if let Some(list) = now {
            let _ = lists.send((count, list));
            notify();
        }
        match written {
            Ok(()) => {
                made = count;
                owed.clear();
            }
            Err(e) => tell(e),
        }
    }
}

/// The box is one line; tabs and line breaks would only split words.
fn one_line(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

/// One search a line: `A<tab>text` (all drives) or `F<tab>path<tab>text`.
fn format(list: &[SavedSearch]) -> String {
    let mut out = String::from(HEADER);
    out.push('\n');
    for s in list {
        let text = one_line(&s.text);
        match &s.scope {
            Scope::AllDrives => out.push_str(&format!("A\t{text}\n")),
            Scope::Folder(path) => out.push_str(&format!("F\t{}\t{text}\n", put_path(path))),
        }
    }
    out
}

/// The searches in `text`; lines that do not read are skipped.
fn parse(text: &str) -> Vec<SavedSearch> {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some(HEADER) {
        return Vec::new();
    }
    let mut list = Vec::new();
    for line in lines {
        let mut parts = line.splitn(3, '\t');
        let search = match (parts.next(), parts.next(), parts.next()) {
            (Some("A"), Some(text), None) => Some(SavedSearch {
                text: text.to_owned(),
                scope: Scope::AllDrives,
            }),
            (Some("F"), Some(path), Some(text)) => get_path(path).map(|p| SavedSearch {
                text: text.to_owned(),
                scope: Scope::Folder(p),
            }),
            _ => None,
        };
        if let Some(s) = search.filter(|s| !s.text.trim().is_empty()) {
            if !list.contains(&s) && list.len() < MAX {
                list.push(s);
            }
        }
    }
    list
}

/// A path as text: itself when it is Unicode and plain, else `~` and its
/// code units in hex (a Windows name can hold a lone surrogate).
fn put_path(path: &Path) -> String {
    match path.to_str() {
        Some(s) if !s.starts_with('~') && !s.contains(['\t', '\n', '\r']) => s.to_owned(),
        _ => {
            let mut out = String::from("~");
            for unit in units(path.as_os_str()) {
                out.push_str(&format!("{unit:04x}"));
            }
            out
        }
    }
}

fn get_path(text: &str) -> Option<PathBuf> {
    let Some(hex) = text.strip_prefix('~') else {
        return (!text.is_empty()).then(|| PathBuf::from(text));
    };
    if hex.is_empty() || hex.len() % 4 != 0 || !hex.is_ascii() {
        return None;
    }
    let units = (0..hex.len())
        .step_by(4)
        .map(|i| u16::from_str_radix(&hex[i..i + 4], 16).ok())
        .collect::<Option<Vec<u16>>>()?;
    from_units(&units).map(PathBuf::from)
}

#[cfg(windows)]
fn units(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().collect()
}

#[cfg(windows)]
fn from_units(units: &[u16]) -> Option<OsString> {
    use std::os::windows::ffi::OsStringExt;
    Some(OsString::from_wide(units))
}

#[cfg(not(windows))]
fn units(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().iter().map(|&b| u16::from(b)).collect()
}

#[cfg(not(windows))]
fn from_units(units: &[u16]) -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;
    let bytes = units
        .iter()
        .map(|&u| u8::try_from(u).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(OsString::from_vec(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str) -> SavedSearch {
        SavedSearch {
            text: text.into(),
            scope: Scope::AllDrives,
        }
    }

    fn below(text: &str, path: &str) -> SavedSearch {
        SavedSearch {
            text: text.into(),
            scope: Scope::Folder(PathBuf::from(path)),
        }
    }

    #[test]
    fn the_file_reads_back_what_was_written() {
        let list = vec![
            all("*.dll"),
            below("report 2026", r"C:\Users\Me\Documents"),
            below("tab\there", r"E:\project"),
            below("x", r"~odd\start"),
        ];
        let back = parse(&format(&list));
        assert_eq!(back.len(), 4);
        assert_eq!(back[..2], list[..2]);
        assert_eq!(back[2].text, "tab here");
        assert_eq!(back[3], list[3]);
    }

    #[cfg(windows)]
    #[test]
    fn a_path_that_is_not_unicode_survives() {
        use std::os::windows::ffi::OsStringExt;
        let odd = PathBuf::from(OsString::from_wide(&[0x43, 0x3A, 0x5C, 0xD800, 0x78]));
        let s = SavedSearch {
            text: "x".into(),
            scope: Scope::Folder(odd),
        };
        assert_eq!(parse(&format(std::slice::from_ref(&s))), vec![s]);
    }

    #[test]
    fn damaged_lines_and_other_files_are_skipped() {
        assert!(parse("").is_empty());
        assert!(parse("something else\nA\tx\n").is_empty());
        let text =
            format!("{HEADER}\nA\tgood\nZ\tbad\nF\t~12\tbad hex\nA\t   \nA\tgood\nF\tnotext\n");
        assert_eq!(parse(&text), vec![all("good")]);
    }

    /// A file in a temporary folder of its own.
    #[allow(clippy::disallowed_methods)] // Test files.
    fn file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-saved-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("saved-searches.txt")
    }

    #[allow(clippy::disallowed_methods)] // Test files.
    fn done(file: &Path) {
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    fn window(file: &Path) -> SavedSearches {
        let mut saved = SavedSearches::with_file(Some(file.to_owned()), || {});
        saved.wait();
        saved
    }

    #[test]
    fn searches_are_kept_on_disk() {
        let file = file("disk");
        let mut saved = window(&file);
        assert!(saved.list().is_empty());
        assert!(saved.add(all("*.rs")));
        assert!(!saved.add(all("*.rs")), "already saved");
        assert!(saved.add(below("to\tdo", r"C:\Work")));
        saved.remove(0);
        saved.wait();
        assert_eq!(window(&file).list(), [below("to do", r"C:\Work")]);
        saved.remove(0);
        saved.wait();
        assert!(window(&file).list().is_empty());
        done(&file);
    }

    #[test]
    fn two_windows_keep_each_others_searches() {
        let file = file("two");
        let mut a = window(&file);
        assert!(a.add(all("old")));
        a.wait();
        let mut b = window(&file);
        assert!(a.add(all("from a")));
        a.wait();
        assert!(b.add(all("from b")));
        b.wait();
        let both = [all("old"), all("from a"), all("from b")];
        assert_eq!(b.list(), both, "the other window's shows up");
        assert_eq!(window(&file).list(), both);
        // One removed in one window does not come back from the other.
        a.remove(0);
        a.wait();
        assert!(b.add(all("more")));
        b.wait();
        assert_eq!(
            window(&file).list(),
            [all("from a"), all("from b"), all("more")]
        );
        done(&file);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // Test files.
    fn a_list_that_cannot_be_read_is_not_replaced() {
        let file = file("unread");
        // A folder in its place: not missing, not readable.
        std::fs::create_dir_all(&file).unwrap();
        let (told, tell) = crossbeam_channel::unbounded();
        let mut saved = SavedSearches::with_file(Some(file.clone()), move || {
            let _ = told.send(());
        });
        assert!(saved.add(all("x")));
        assert!(tell
            .recv_timeout(std::time::Duration::from_millis(200))
            .is_err());
        saved.poll();
        assert_eq!(saved.list(), [all("x")]);
        // Readable again: the change is made with the next.
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, format(&[all("kept")])).unwrap();
        assert!(saved.add(all("y")));
        saved.wait();
        assert_eq!(saved.list(), [all("kept"), all("x"), all("y")]);
        assert_eq!(window(&file).list(), saved.list());
        done(&file);
    }

    #[test]
    fn a_list_from_before_a_change_is_not_shown() {
        let (changes, _asked) = crossbeam_channel::unbounded();
        let (list, lists) = crossbeam_channel::unbounded();
        let mut saved = SavedSearches {
            list: Vec::new(),
            file: Some(Link {
                changes,
                sent: 0,
                lists,
            }),
        };
        assert!(saved.add(all("x")));
        list.send((0, vec![all("kept")])).unwrap();
        saved.poll();
        assert_eq!(saved.list(), [all("x")]);
        list.send((1, vec![all("kept"), all("x")])).unwrap();
        saved.poll();
        assert_eq!(saved.list(), [all("kept"), all("x")]);
    }
}
