//! Saved searches: a search's text and where it looks, listed in the nav
//! pane and opened like folders.
//!
//! Kept in `%LOCALAPPDATA%\Crowbar Explorer\saved-searches.txt`, one per
//! line. The file is read and written on a thread of its own
//! ("crowbar-saved"), never on the UI thread; each change is written whole
//! (to a temporary file, then renamed), the newest list only.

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
    /// The file's list, until it arrives.
    loading: Option<Receiver<Vec<SavedSearch>>>,
    /// To the writer thread; none when there is no file.
    write: Option<Sender<Vec<SavedSearch>>>,
}

impl SavedSearches {
    /// Reads the user's file on a thread; `notify` wakes the UI when it is in.
    pub fn start(notify: impl Fn() + Send + 'static) -> Self {
        let file = std::env::var_os("LOCALAPPDATA").map(|d| {
            PathBuf::from(d)
                .join("Crowbar Explorer")
                .join("saved-searches.txt")
        });
        Self::with_file(file, notify)
    }

    /// As [`Self::start`], with this file (none: nothing is kept).
    pub fn with_file(file: Option<PathBuf>, notify: impl Fn() + Send + 'static) -> Self {
        let Some(file) = file else {
            return Self {
                list: Vec::new(),
                loading: None,
                write: None,
            };
        };
        let (loaded_tx, loaded) = crossbeam_channel::bounded(1);
        let (write, writes) = crossbeam_channel::unbounded::<Vec<SavedSearch>>();
        let spawned = std::thread::Builder::new()
            .name("crowbar-saved".into())
            .spawn(move || {
                let _ = loaded_tx.send(read(&file));
                notify();
                // Only the newest list matters: skip any queued behind it.
                while let Ok(mut list) = writes.recv() {
                    while let Ok(newer) = writes.try_recv() {
                        list = newer;
                    }
                    if let Err(e) = write_file(&file, &list) {
                        eprintln!("saved searches: {}: {e}", file.display());
                    }
                }
            });
        match spawned {
            Ok(_) => Self {
                list: Vec::new(),
                loading: Some(loaded),
                write: Some(write),
            },
            Err(_) => Self {
                list: Vec::new(),
                loading: None,
                write: None,
            },
        }
    }

    /// Takes the file's list once it is read. Searches saved before then
    /// are kept, after the file's.
    pub fn poll(&mut self) {
        let Some(loading) = &self.loading else {
            return;
        };
        let Ok(mut list) = loading.try_recv() else {
            return;
        };
        self.loading = None;
        let added = std::mem::take(&mut self.list);
        let changed = !added.is_empty();
        for s in added {
            if !list.contains(&s) {
                list.push(s);
            }
        }
        list.truncate(MAX);
        self.list = list;
        if changed {
            self.save();
        }
    }

    /// Blocks until the file's list is in (tests only).
    #[cfg(test)]
    fn wait_loaded(&mut self) {
        if let Some(loading) = &self.loading {
            if let Ok(list) = loading.recv() {
                self.loading = None;
                self.list = list;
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
    pub fn add(&mut self, search: SavedSearch) -> bool {
        if self.contains(&search) || self.list.len() >= MAX {
            return false;
        }
        self.list.push(search);
        self.save();
        true
    }

    /// Forgets the search at `index`.
    pub fn remove(&mut self, index: usize) {
        if index < self.list.len() {
            self.list.remove(index);
            self.save();
        }
    }

    fn save(&self) {
        // While loading, the list is merged and written once it is in.
        if self.loading.is_none() {
            if let Some(write) = &self.write {
                let _ = write.send(self.list.clone());
            }
        }
    }
}

/// The file's searches; none when it is missing or not ours.
// On the "crowbar-saved" thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn read(file: &Path) -> Vec<SavedSearch> {
    std::fs::read_to_string(file)
        .map(|text| parse(&text))
        .unwrap_or_default()
}

// On the "crowbar-saved" thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn write_file(file: &Path, list: &[SavedSearch]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut temp = file.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let mut f = std::fs::File::create(&temp)?;
        f.write_all(format(list).as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&temp, file)
}

/// One search a line: `A<tab>text` (all drives) or `F<tab>path<tab>text`.
fn format(list: &[SavedSearch]) -> String {
    let mut out = String::from(HEADER);
    out.push('\n');
    for s in list {
        // The box is one line; tabs and line breaks would only split words.
        let text: String = s
            .text
            .chars()
            .map(|c| {
                if matches!(c, '\t' | '\n' | '\r') {
                    ' '
                } else {
                    c
                }
            })
            .collect();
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

    #[test]
    #[allow(clippy::disallowed_methods)] // Removes its own temporary folder.
    fn searches_are_kept_on_disk() {
        let dir = std::env::temp_dir().join(format!("crowbar-saved-{}", std::process::id()));
        let file = dir.join("saved-searches.txt");
        {
            let mut saved = SavedSearches::with_file(Some(file.clone()), || {});
            saved.wait_loaded();
            assert!(saved.list().is_empty());
            assert!(saved.add(all("*.rs")));
            assert!(!saved.add(all("*.rs")), "already saved");
            assert!(saved.add(below("todo", r"C:\Work")));
            saved.remove(0);
        } // The writer finishes once the store is dropped.
        let mut tries = 0;
        let mut again = SavedSearches::with_file(Some(file.clone()), || {});
        again.wait_loaded();
        while again.list().is_empty() && tries < 100 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            again = SavedSearches::with_file(Some(file.clone()), || {});
            again.wait_loaded();
            tries += 1;
        }
        assert_eq!(again.list(), [below("todo", r"C:\Work")]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn searches_saved_while_loading_are_kept() {
        let mut saved = SavedSearches::with_file(None, || {});
        assert!(saved.add(all("x")));
        saved.poll();
        assert_eq!(saved.list(), [all("x")]);
    }
}
