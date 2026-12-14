//! The tabs, remembered between runs.
//!
//! Kept in `%LOCALAPPDATA%\Crowbar Explorer\tabs.txt`: each tab's panes
//! (folder, view, sort), which pane has the keys and which tab is shown.
//! Read on a thread while the window opens ([`SessionLoad::spawn`]); written
//! on a thread of its own, the newest state only, as it changes
//! ([`SessionSaver`]). The file is plain text, one line a pane:
//!
//! ```text
//! crowbar-tabs 1
//! A<tab>1
//! T<tab>0
//! P<tab>details<tab>name<tab>asc<tab>C:\Users\me
//! T<tab>1
//! P<tab>grid:96<tab>modified<tab>desc<tab>D:\photos
//! P<tab>details<tab>name<tab>asc<tab>D:\
//! ```
//!
//! A path that is not valid Unicode is left out (it could not be written
//! back exactly); a tab left with no pane is left out with it.

use crate::sort::{Column, SortKey};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::path::{Path, PathBuf};
use std::time::Duration;

const HEADER: &str = "crowbar-tabs 1";
/// Changes this close together are written once.
const SETTLE: Duration = Duration::from_millis(500);
/// How long closing the app waits for the last write.
const LAST_WRITE: Duration = Duration::from_secs(1);

/// One pane: where it is and how it shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneState {
    pub folder: PathBuf,
    /// Thumbnail tiles of this many points, or details (none).
    pub grid: Option<f32>,
    pub sort: SortKey,
}

/// One tab: one pane, or two side by side.
#[derive(Debug, Clone, PartialEq)]
pub struct TabState {
    pub panes: Vec<PaneState>,
    /// The pane with the keys.
    pub focus: usize,
}

/// Every tab, and the one shown.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Session {
    pub tabs: Vec<TabState>,
    pub active: usize,
}

impl Session {
    /// The folder the shown tab's focused pane is in.
    pub fn focused_folder(&self) -> Option<&Path> {
        let tab = self.tabs.get(self.active)?;
        Some(tab.panes.get(tab.focus)?.folder.as_path())
    }
}

/// Where the tabs are kept; none without %LOCALAPPDATA%.
pub fn default_file() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|d| PathBuf::from(d).join("Crowbar Explorer").join("tabs.txt"))
}

/// The file being read.
pub struct SessionLoad {
    loaded: Receiver<Option<Session>>,
}

impl SessionLoad {
    /// Starts reading `file` on a thread. Call it first thing, so the read
    /// overlaps opening the window.
    pub fn spawn(file: PathBuf) -> SessionLoad {
        let (send, loaded) = crossbeam_channel::bounded(1);
        let _ = std::thread::Builder::new()
            .name("crowbar-tabs-read".into())
            .spawn(move || {
                let _ = send.send(read(&file));
            });
        SessionLoad { loaded }
    }

    /// The tabs read, waiting at most `wait`; none if the file is missing,
    /// not ours, empty, or not read in time.
    pub fn take(self, wait: Duration) -> Option<Session> {
        self.loaded.recv_timeout(wait).ok().flatten()
    }
}

/// Writes the tabs as they change, on a thread.
pub struct SessionSaver {
    write: Option<Sender<Session>>,
    done: Option<Receiver<()>>,
    last: Option<Session>,
}

impl SessionSaver {
    /// Writes to `file` (none: nothing is kept).
    pub fn start(file: Option<PathBuf>) -> SessionSaver {
        let off = SessionSaver {
            write: None,
            done: None,
            last: None,
        };
        let Some(file) = file else {
            return off;
        };
        let (write, writes) = crossbeam_channel::unbounded::<Session>();
        let (done_tx, done) = crossbeam_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("crowbar-tabs-write".into())
            .spawn(move || {
                while let Ok(mut session) = writes.recv() {
                    // Let a burst of changes (a few tabs opened) settle.
                    loop {
                        match writes.recv_timeout(SETTLE) {
                            Ok(newer) => session = newer,
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    if let Err(e) = write_file(&file, &session) {
                        eprintln!("tabs: {}: {e}", file.display());
                    }
                }
                let _ = done_tx.send(());
            });
        match spawned {
            Ok(_) => SessionSaver {
                write: Some(write),
                done: Some(done),
                last: None,
            },
            Err(_) => off,
        }
    }

    /// Whether anything is kept (a file, and a thread writing it).
    pub fn is_on(&self) -> bool {
        self.write.is_some()
    }

    /// Keeps `session` unless it is what was kept last.
    pub fn save(&mut self, session: Session) {
        if self.last.as_ref() == Some(&session) {
            return;
        }
        if let Some(write) = &self.write {
            let _ = write.send(session.clone());
        }
        self.last = Some(session);
    }
}

impl SessionSaver {
    /// Closing: writes the last change now and waits (at most a second)
    /// for it. Nothing is kept after this.
    pub fn finish(&mut self) {
        self.write = None;
        if let Some(done) = self.done.take() {
            let _ = done.recv_timeout(LAST_WRITE);
        }
    }
}

impl Drop for SessionSaver {
    fn drop(&mut self) {
        self.finish();
    }
}

// On the "crowbar-tabs-read" thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn read(file: &Path) -> Option<Session> {
    parse(&std::fs::read_to_string(file).ok()?)
}

// On the "crowbar-tabs-write" thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn write_file(file: &Path, session: &Session) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut temp = file.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    {
        let mut f = std::fs::File::create(&temp)?;
        f.write_all(format(session).as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&temp, file)
}

fn column_name(column: Column) -> &'static str {
    match column {
        Column::Name => "name",
        Column::Folder => "folder",
        Column::Modified => "modified",
        Column::Type => "type",
        Column::Size => "size",
        Column::Relevance => "relevance",
    }
}

fn column_of(name: &str) -> Option<Column> {
    Some(match name {
        "name" => Column::Name,
        "folder" => Column::Folder,
        "modified" => Column::Modified,
        "type" => Column::Type,
        "size" => Column::Size,
        "relevance" => Column::Relevance,
        _ => return None,
    })
}

/// The file's text for `session`.
pub fn format(session: &Session) -> String {
    let mut out = format!("{HEADER}\n");
    let mut kept = Vec::new();
    for (i, tab) in session.tabs.iter().enumerate() {
        let panes: Vec<(usize, &PaneState, &str)> = tab
            .panes
            .iter()
            .enumerate()
            .filter_map(|(j, p)| p.folder.to_str().map(|s| (j, p, s)))
            .filter(|(_, _, s)| !s.contains(['\t', '\n', '\r']))
            .collect();
        if !panes.is_empty() {
            kept.push((i, tab.focus, panes));
        }
    }
    let active = kept
        .iter()
        .position(|(i, ..)| *i == session.active)
        .unwrap_or(0);
    out.push_str(&format!("A\t{active}\n"));
    for (_, focus, panes) in &kept {
        let focus = panes.iter().position(|(j, ..)| j == focus).unwrap_or(0);
        out.push_str(&format!("T\t{focus}\n"));
        for (_, pane, path) in panes {
            let view = match pane.grid {
                Some(edge) => format!("grid:{edge}"),
                None => "details".to_owned(),
            };
            let order = if pane.sort.ascending { "asc" } else { "desc" };
            out.push_str(&format!(
                "P\t{view}\t{}\t{order}\t{path}\n",
                column_name(pane.sort.column)
            ));
        }
    }
    out
}

/// The tabs in `text`; none unless it is our file with at least one pane.
/// Lines it does not understand are skipped.
pub fn parse(text: &str) -> Option<Session> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != HEADER {
        return None;
    }
    let mut session = Session::default();
    let mut active = 0;
    for line in lines {
        let mut fields = line.split('\t');
        match fields.next() {
            Some("A") => {
                active = fields.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            }
            Some("T") => session.tabs.push(TabState {
                panes: Vec::new(),
                focus: fields.next().and_then(|n| n.parse().ok()).unwrap_or(0),
            }),
            Some("P") => {
                let (Some(view), Some(column), Some(order), Some(path)) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                let grid = match view.strip_prefix("grid:") {
                    Some(edge) => match edge.parse::<f32>() {
                        Ok(edge) if edge.is_finite() && edge > 0.0 => Some(edge),
                        _ => continue,
                    },
                    None if view == "details" => None,
                    None => continue,
                };
                let (Some(column), false) = (column_of(column), path.is_empty()) else {
                    continue;
                };
                let Some(tab) = session.tabs.last_mut() else {
                    continue;
                };
                tab.panes.push(PaneState {
                    folder: PathBuf::from(path),
                    grid,
                    sort: SortKey {
                        column,
                        ascending: order != "desc",
                    },
                });
            }
            _ => {}
        }
    }
    session.tabs.retain(|t| !t.panes.is_empty());
    for tab in &mut session.tabs {
        // Two panes at most; the focus on one of them.
        tab.panes.truncate(2);
        tab.focus = tab.focus.min(tab.panes.len() - 1);
    }
    if session.tabs.is_empty() {
        return None;
    }
    session.active = active.min(session.tabs.len() - 1);
    Some(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(folder: &str, grid: Option<f32>, column: Column, ascending: bool) -> PaneState {
        PaneState {
            folder: PathBuf::from(folder),
            grid,
            sort: SortKey { column, ascending },
        }
    }

    fn sample() -> Session {
        Session {
            tabs: vec![
                TabState {
                    panes: vec![pane(r"C:\Users\me", None, Column::Name, true)],
                    focus: 0,
                },
                TabState {
                    panes: vec![
                        pane(r"D:\photos", Some(96.0), Column::Modified, false),
                        pane(r"D:\", None, Column::Size, true),
                    ],
                    focus: 1,
                },
            ],
            active: 1,
        }
    }

    #[test]
    fn tabs_come_back_as_they_were_kept() {
        let s = sample();
        let text = format(&s);
        assert!(text.starts_with("crowbar-tabs 1\n"));
        assert_eq!(parse(&text), Some(s.clone()));
        assert_eq!(s.focused_folder(), Some(Path::new(r"D:\")));
    }

    #[test]
    fn other_files_and_bad_lines_are_refused_or_skipped() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("something else\nA\t0\n"), None);
        // A header and no pane: nothing to restore.
        assert_eq!(parse("crowbar-tabs 1\nA\t0\nT\t0\n"), None);
        let text = "crowbar-tabs 1\n\
                    A\t9\n\
                    P\tdetails\tname\tasc\tC:\\before-any-tab\n\
                    T\t5\n\
                    P\tgrid:x\tname\tasc\tC:\\bad-view\n\
                    P\tdetails\tcolour\tasc\tC:\\bad-column\n\
                    P\tdetails\tname\tasc\t\n\
                    P\tdetails\tname\n\
                    nonsense\n\
                    P\tdetails\ttype\tdesc\tC:\\kept\n\
                    T\t0\n";
        let s = parse(text).expect("one pane is good");
        assert_eq!(s.tabs.len(), 1, "the empty tab is dropped");
        assert_eq!(
            s.tabs[0].panes,
            vec![pane(r"C:\kept", None, Column::Type, false)]
        );
        assert_eq!(s.tabs[0].focus, 0, "focus clamped to the panes there");
        assert_eq!(s.active, 0, "active clamped to the tabs there");
    }

    #[cfg(windows)]
    #[test]
    fn a_path_that_is_not_unicode_is_left_out() {
        use std::os::windows::ffi::OsStringExt;
        // An unpaired surrogate: valid in a Windows name, not in UTF-8.
        let odd = PathBuf::from(std::ffi::OsString::from_wide(&[
            b'C' as u16,
            b':' as u16,
            b'\\' as u16,
            0xD800,
        ]));
        let mut s = sample();
        s.tabs[0].panes[0].folder = odd;
        let back = parse(&format(&s)).expect("the other tab is kept");
        assert_eq!(back.tabs.len(), 1);
        assert_eq!(back.active, 0, "still the tab that was shown");
        assert_eq!(back.tabs[0], sample().tabs[1]);
    }

    #[test]
    fn the_saver_writes_the_newest_and_the_loader_reads_it() {
        let dir = std::env::temp_dir().join(format!("crowbar-tabs-{}", std::process::id()));
        let file = dir.join("tabs.txt");
        let mut saver = SessionSaver::start(Some(file.clone()));
        let mut first = sample();
        first.active = 0;
        saver.save(first);
        saver.save(sample());
        drop(saver); // waits for the last write
        let loaded = SessionLoad::spawn(file.clone()).take(Duration::from_secs(5));
        assert_eq!(loaded, Some(sample()));
        // A missing file: nothing.
        let missing = SessionLoad::spawn(dir.join("none.txt")).take(Duration::from_secs(5));
        assert_eq!(missing, None);
        #[allow(clippy::disallowed_methods)] // test clean-up
        let _ = std::fs::remove_dir_all(&dir);
    }
}
