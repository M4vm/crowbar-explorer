//! The Properties window on Linux, which has none of the system's: what the
//! chosen items are and what can be changed about them, on the four tabs
//! KDE's Dolphin has. General (name, type, default program, size, dates),
//! Permissions, Checksums and Details (tags, rating, comment).
//!
//! Everything is read on a thread of its own ("crowbar-properties"), the
//! quick facts first and a folder's total size last; closing the window
//! stops it. Edits stay in the window until OK, which writes them on another
//! thread. The new name is left to the app, whose renames can be undone.
#![allow(clippy::disallowed_methods)] // Disk only on the threads started here.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::apps::{App, FileType};
use crowbar_fs_engine::properties::{self as engine, AccessChange, Account, Notes, Rights, Sum};
use crowbar_fs_engine::{folder_size, FolderSize, StdLister};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    General,
    Permissions,
    Checksums,
    Details,
}

impl Tab {
    pub fn name(self) -> &'static str {
        match self {
            Tab::General => "General",
            Tab::Permissions => "Permissions",
            Tab::Checksums => "Checksums",
            Tab::Details => "Details",
        }
    }
}

/// What one look at the items gives.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub files: u64,
    pub folders: u64,
    /// The folder they are all in.
    pub location: Option<String>,
    /// Where a link leads.
    pub target: Option<String>,
    /// The files' sizes; the folders' come later.
    pub bytes: u64,
    pub on_disk: u64,
    pub created: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    /// One regular file (or a link to one): it can have checksums.
    pub regular: bool,
}

/// What the reading thread found.
enum Found {
    Facts(Facts),
    Access(Access),
    Notes(Option<Notes>),
    Type(FileType),
    /// A picture's width and height.
    Pixels(u32, u32),
    /// The disk a folder is on: its size and what is free.
    Space(u64, u64),
    /// The chosen folders added up.
    Folders(FolderSize),
    Failed(String),
}

/// What an edit's thread did.
struct Applied {
    /// What went wrong; none: all is written.
    problem: Option<String>,
}

/// The default program being chosen.
#[derive(Default)]
pub struct Chooser {
    pub open: bool,
    pub filter: String,
}

/// The open window.
pub struct Properties {
    items: Vec<PathBuf>,
    pub tab: Tab,
    /// "photos", "3 items".
    pub title: String,
    /// The one item is a folder, or a link to one; known once `facts` are,
    /// or `kind`.
    pub is_dir: bool,
    /// The name as edited; none when it cannot be.
    pub name: Option<String>,
    pub facts: Option<Facts>,
    pub kind: Option<FileType>,
    pub pixels: Option<(u32, u32)>,
    pub space: Option<(u64, u64)>,
    pub folders: Option<FolderSize>,
    pub access: Option<Access>,
    /// None: not read yet; `Some(None)`: there can be none.
    pub notes: Option<Option<NotesEdit>>,
    pub chooser: Chooser,
    /// The program picked as the new default.
    pub default: Option<App>,
    pub sums: Sums,
    pub error: Option<String>,
    found: Receiver<Found>,
    applied: Option<Receiver<Applied>>,
    /// Stops the reading.
    stop: Arc<AtomicBool>,
    /// Stops the writing.
    stop_writing: Arc<AtomicBool>,
    ctx: egui::Context,
}

impl Properties {
    /// Starts reading `items`' properties. `can_rename`: the name can be
    /// edited, if it is one item with a name that can be shown exactly.
    pub fn open(items: Vec<PathBuf>, can_rename: bool, ctx: &egui::Context) -> Properties {
        let title = match items.as_slice() {
            [one] => name_of(one),
            many => format!("{} items", crate::format::thousands(many.len() as u64)),
        };
        let name = match items.as_slice() {
            [one] if can_rename => one.file_name().and_then(|n| n.to_str()),
            _ => None,
        };
        let (send, found) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let mut props = Properties {
            tab: Tab::General,
            title,
            is_dir: false,
            name: name.map(str::to_owned),
            facts: None,
            kind: None,
            pixels: None,
            space: None,
            folders: None,
            access: None,
            notes: None,
            chooser: Chooser::default(),
            default: None,
            sums: Sums::new(),
            error: None,
            found,
            applied: None,
            stop: Arc::clone(&stop),
            stop_writing: Arc::default(),
            ctx: ctx.clone(),
            items: items.clone(),
        };
        let repaint = ctx.clone();
        let started = std::thread::Builder::new()
            .name("crowbar-properties".into())
            .spawn(move || {
                read(&items, &stop, &|f: Found| {
                    let _ = send.send(f);
                    repaint.request_repaint();
                });
            });
        if let Err(e) = started {
            props.error = Some(format!("Cannot read the properties: {e}"));
        }
        props
    }

    /// The tabs there are for these items.
    pub fn tabs(&self) -> Vec<Tab> {
        let mut tabs = vec![Tab::General, Tab::Permissions];
        if self.facts.as_ref().is_some_and(|f| f.regular) {
            tabs.push(Tab::Checksums);
        }
        if self.items.len() == 1 {
            tabs.push(Tab::Details);
        }
        tabs
    }

    /// The one item, if it is one.
    pub fn item(&self) -> Option<&Path> {
        match self.items.as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }

    /// Takes in what the threads found. Call once per frame. True once
    /// everything OK had to write is written.
    pub fn poll(&mut self) -> bool {
        while let Ok(found) = self.found.try_recv() {
            match found {
                Found::Facts(facts) => {
                    self.is_dir = facts.folders == 1 && facts.files == 0;
                    self.facts = Some(facts);
                }
                Found::Access(access) => self.access = Some(access),
                Found::Notes(notes) => self.notes = Some(notes.map(NotesEdit::new)),
                Found::Type(kind) => {
                    // Also a link to one.
                    self.is_dir |= self.items.len() == 1 && kind.mime == "inode/directory";
                    self.kind = Some(kind);
                }
                Found::Pixels(w, h) => self.pixels = Some((w, h)),
                Found::Space(total, free) => self.space = Some((total, free)),
                Found::Folders(size) => self.folders = Some(size),
                Found::Failed(e) => self.error = Some(e),
            }
        }
        self.sums.poll();
        let done = match &self.applied {
            None => return false,
            Some(applied) => match applied.try_recv() {
                Ok(done) => done,
                Err(crossbeam_channel::TryRecvError::Empty) => return false,
                Err(crossbeam_channel::TryRecvError::Disconnected) => Applied {
                    problem: Some("Could not write the changes".to_owned()),
                },
            },
        };
        self.applied = None;
        self.error = done.problem;
        self.error.is_none()
    }

    /// OK was pressed and its changes are being written.
    pub fn applying(&self) -> bool {
        self.applied.is_some()
    }

    /// Stops writing; [`Self::poll`] then says how far it got.
    pub fn stop(&self) {
        self.stop_writing.store(true, Ordering::Relaxed);
    }

    /// Something was edited: a stray click must not throw it away.
    pub fn edited(&self) -> bool {
        self.new_name() != Ok(None)
            || self.default.is_some()
            || self.access.as_ref().is_some_and(|a| a.change().is_some())
            || self
                .notes
                .iter()
                .flatten()
                .any(|n| n.old != n.new || !n.tag.trim().is_empty())
    }

    /// The item and its new name, if that was edited; why it cannot be that.
    fn new_name(&self) -> Result<Option<(PathBuf, OsString)>, String> {
        let (Some(item), Some(name)) = (self.item(), &self.name) else {
            return Ok(None);
        };
        let Some(old) = item.file_name() else {
            return Ok(None);
        };
        let new = crate::ui::rename::validate(name, old)?;
        Ok(new.map(|new| (item.to_path_buf(), new)))
    }

    /// The rename for the app to do once the rest is written.
    pub fn rename(&self) -> Option<(PathBuf, OsString)> {
        self.new_name().ok().flatten()
    }

    /// OK: starts writing the edits. [`Self::poll`] tells when it is done.
    pub fn apply(&mut self) {
        if self.applying() {
            return;
        }
        self.error = None;
        if let Err(why) = self.new_name() {
            self.error = Some(why);
            self.tab = Tab::General;
            return;
        }
        if let Some(Some(notes)) = &mut self.notes {
            notes.add_tag();
        }
        let edits = Edits {
            items: self.items.clone(),
            access: self.access.as_ref().and_then(Access::change),
            notes: self
                .notes
                .iter()
                .flatten()
                .find(|n| n.old != n.new)
                .map(|n| (n.old.clone(), n.new.clone())),
            default: self
                .default
                .as_ref()
                .zip(self.kind.as_ref())
                .map(|(app, kind)| (kind.mime.clone(), app.id.clone())),
        };
        let (send, applied) = crossbeam_channel::bounded(1);
        self.stop_writing = Arc::default();
        let (stop, repaint) = (Arc::clone(&self.stop_writing), self.ctx.clone());
        let started = std::thread::Builder::new()
            .name("crowbar-properties-write".into())
            .spawn(move || {
                let problem = edits.write(&stop);
                let _ = send.send(Applied { problem });
                repaint.request_repaint();
            });
        match started {
            Ok(_) => self.applied = Some(applied),
            Err(e) => self.error = Some(format!("Cannot write the changes: {e}")),
        }
    }

    /// Starts making a checksum of the one item.
    pub fn calculate(&mut self, sum: Sum) {
        if let Some(item) = self.item().map(Path::to_path_buf) {
            self.sums.start(item, sum, &self.ctx);
        }
    }
}

impl Drop for Properties {
    fn drop(&mut self) {
        self.stop();
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// What OK writes.
struct Edits {
    items: Vec<PathBuf>,
    access: Option<AccessChange>,
    notes: Option<(Notes, Notes)>,
    /// A MIME type and its new default program's id.
    default: Option<(String, String)>,
}

impl Edits {
    /// Writes them; what could not be, in words.
    fn write(self, stop: &AtomicBool) -> Option<String> {
        let mut problems = Vec::new();
        let notes = |edits: &Edits| match (&edits.notes, edits.items.as_slice()) {
            (Some((old, new)), [item]) => engine::set_notes(item, old, new),
            _ => Ok(()),
        };
        // Before the permissions, which may forbid it from then on; and
        // after them when they had to allow it first.
        let mut noted = notes(&self);
        if let Some(change) = &self.access {
            let failed = engine::change_access(&self.items, change, stop);
            if let Some((path, e)) = failed.first() {
                problems.push(match failed.len() {
                    1 => format!("Cannot change {}: {e}", path.display()),
                    n => format!(
                        "Cannot change {} items, the first {}: {e}",
                        crate::format::thousands(n as u64),
                        path.display()
                    ),
                });
            }
            if stop.load(Ordering::Relaxed) {
                problems.push("Stopped: some items keep their old permissions".to_owned());
            }
            if noted.is_err() {
                noted = notes(&self);
            }
        }
        if let Err(e) = noted {
            problems.push(format!("Cannot save the tags, rating and comment: {e}"));
        }
        if let Some((mime, id)) = &self.default {
            if let Err(e) = crowbar_fs_engine::apps::set_default(mime, id) {
                problems.push(format!("Cannot set the default program: {e}"));
            }
        }
        (!problems.is_empty()).then(|| problems.join("\n"))
    }
}

/// Which items the permissions are of: what they are called depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Of {
    Files,
    Folders,
    Both,
}

/// What a class of users may do, as the three drop-downs say it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Forbidden,
    View,
    Modify,
}

/// The owner, the group, the others: how far their bits are shifted.
pub const CLASSES: [(&str, u32); 3] = [("Owner", 6), ("Group", 3), ("Others", 0)];

/// The items' owner and permissions, as edited.
#[derive(Debug, Clone)]
pub struct Access {
    pub of: Of,
    /// The bits that are the same on every item, and what they are.
    known: u32,
    value: u32,
    was: (u32, u32),
    /// Only links, which have no permissions of their own.
    pub only_links: bool,
    /// There are access rules beyond the three classes.
    pub acl: bool,
    pub rights: Rights,
    /// None: they differ.
    pub user: Option<Account>,
    pub group: Option<Account>,
    owned_by: (Option<u32>, Option<u32>),
    /// Everything in the folders too.
    pub inside: bool,
    /// The table of single permissions is shown.
    pub advanced: bool,
}

impl Access {
    fn read(metas: &[(PathBuf, std::fs::Metadata)]) -> Access {
        use std::os::unix::fs::MetadataExt;
        let own: Vec<_> = metas.iter().filter(|(_, m)| !m.is_symlink()).collect();
        let modes: Vec<u32> = own.iter().map(|(_, m)| m.mode() & 0o7777).collect();
        let (known, value) = common(&modes);
        let folders = own.iter().filter(|(_, m)| m.is_dir()).count();
        let mut owners: Vec<u32> = own.iter().map(|(_, m)| m.uid()).collect();
        let mut groups: Vec<u32> = own.iter().map(|(_, m)| m.gid()).collect();
        for ids in [&mut owners, &mut groups] {
            ids.sort_unstable();
            ids.dedup();
        }
        let user = match owners.as_slice() {
            &[id] => Some(Account {
                id,
                name: engine::user_name(id),
            }),
            _ => None,
        };
        let group = match groups.as_slice() {
            &[id] => Some(Account {
                id,
                name: engine::group_name(id),
            }),
            _ => None,
        };
        Access {
            of: match folders {
                0 => Of::Files,
                n if n == own.len() => Of::Folders,
                _ => Of::Both,
            },
            known,
            value,
            was: (known, value),
            only_links: own.is_empty(),
            acl: own.iter().take(64).any(|(p, _)| engine::has_acl(p)),
            rights: engine::rights(&owners),
            owned_by: (user.as_ref().map(|a| a.id), group.as_ref().map(|a| a.id)),
            user,
            group,
            inside: false,
            advanced: false,
        }
    }

    /// A permission bit; none when the items differ in it.
    pub fn bit(&self, bit: u32) -> Option<bool> {
        (self.known & bit != 0).then_some(self.value & bit != 0)
    }

    pub fn set_bit(&mut self, bit: u32, on: bool) {
        self.known |= bit;
        self.value = if on {
            self.value | bit
        } else {
            self.value & !bit
        };
    }

    /// What the class shifted by `shift` may do; none for a combination
    /// the drop-downs have no word for, or when the items differ.
    pub fn level(&self, shift: u32) -> Option<Level> {
        let folders = self.of == Of::Folders;
        let mask = if folders { 0o7 } else { 0o6 };
        if (self.known >> shift) & mask != mask {
            return None;
        }
        match ((self.value >> shift) & mask, folders) {
            (0, _) => Some(Level::Forbidden),
            (0o4, false) | (0o5, true) => Some(Level::View),
            (0o6, false) | (0o7, true) => Some(Level::Modify),
            _ => None,
        }
    }

    pub fn set_level(&mut self, shift: u32, level: Level) {
        let runs = self.of == Of::Files && self.runs() == Some(true);
        self.set_bit(0o4 << shift, level != Level::Forbidden);
        self.set_bit(0o2 << shift, level == Level::Modify);
        match self.of {
            Of::Folders => self.set_bit(0o1 << shift, level != Level::Forbidden),
            // A program stays one for those who may read it.
            Of::Files if runs => self.set_bit(0o1 << shift, level != Level::Forbidden),
            _ => {}
        }
    }

    /// The classes a program runs for: its owner and those who may read it.
    fn readers(&self) -> u32 {
        0o100 | ((self.known & self.value & 0o444) >> 2)
    }

    /// Whether the files run as programs; none if only for some.
    pub fn runs(&self) -> Option<bool> {
        let readers = self.readers();
        if self.known & 0o111 != 0o111 {
            None
        } else if self.value & 0o111 == 0 {
            Some(false)
        } else if self.value & readers == readers {
            Some(true)
        } else {
            None
        }
    }

    pub fn set_runs(&mut self, on: bool) {
        let readers = self.readers();
        for bit in [0o100, 0o010, 0o001] {
            self.set_bit(bit, on && readers & bit != 0);
        }
    }

    /// "rwxr-xr-x (755)".
    pub fn text(&self) -> Option<String> {
        (self.known == 0o7777).then(|| mode_text(self.value))
    }

    /// What was edited; none if nothing.
    pub fn change(&self) -> Option<AccessChange> {
        let (known, value) = self.was;
        let mut touch = self.known & (!known | (self.value ^ value));
        if self.inside {
            // What the window shows, for everything in the folders.
            touch |= self.known & 0o777;
        }
        let id = |now: &Option<Account>, was: Option<u32>| {
            now.as_ref().map(|a| a.id).filter(|&id| Some(id) != was)
        };
        let change = AccessChange {
            touch,
            bits: self.value & touch,
            open_folders: self.of == Of::Both,
            user: id(&self.user, self.owned_by.0),
            group: id(&self.group, self.owned_by.1),
            inside: self.inside,
        };
        (!change.is_empty()).then_some(change)
    }
}

/// The bits all of `modes` agree on, and their values.
fn common(modes: &[u32]) -> (u32, u32) {
    let Some((&first, rest)) = modes.split_first() else {
        return (0, 0);
    };
    let known = rest.iter().fold(0o7777, |known, m| known & !(m ^ first));
    (known, first & known)
}

/// "rwxr-xr-x (755)", for the owner, the group and others.
fn mode_text(mode: u32) -> String {
    let mut text = String::with_capacity(9);
    for (_, shift) in CLASSES {
        let bits = (mode >> shift) & 7;
        text.push(if bits & 4 != 0 { 'r' } else { '-' });
        text.push(if bits & 2 != 0 { 'w' } else { '-' });
        text.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    format!("{text} ({:03o})", mode & 0o7777)
}

/// The tags, rating and comment, as edited.
pub struct NotesEdit {
    old: Notes,
    pub new: Notes,
    /// A tag being typed.
    pub tag: String,
}

impl NotesEdit {
    fn new(notes: Notes) -> NotesEdit {
        NotesEdit {
            new: notes.clone(),
            old: notes,
            tag: String::new(),
        }
    }

    /// Adds the tag typed (or several, separated by commas).
    pub fn add_tag(&mut self) {
        for tag in engine::split_tags(&std::mem::take(&mut self.tag)) {
            if !self.new.tags.contains(&tag) {
                self.new.tags.push(tag);
            }
        }
    }
}

/// One checksum in the making.
pub enum SumState {
    Idle,
    Running { read: Arc<AtomicU64> },
    Done(String),
    Failed(String),
}

/// How the expected checksum compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing to compare with.
    None,
    /// No checksum of a kind there is.
    Invalid,
    Checking,
    Match,
    Differs,
    /// The file could not be read.
    Unread,
}

/// The Checksums tab.
pub struct Sums {
    pub expected: String,
    /// The clipboard's text was asked for, then.
    pub pasting: Option<Instant>,
    states: [SumState; 4],
    send: Sender<(Sum, std::io::Result<String>)>,
    made: Receiver<(Sum, std::io::Result<String>)>,
    stop: Arc<AtomicBool>,
}

impl Sums {
    fn new() -> Sums {
        let (send, made) = crossbeam_channel::unbounded();
        Sums {
            expected: String::new(),
            pasting: None,
            states: [const { SumState::Idle }; 4],
            send,
            made,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn state(&self, sum: Sum) -> &SumState {
        &self.states[sum as usize]
    }

    fn poll(&mut self) {
        while let Ok((sum, made)) = self.made.try_recv() {
            self.states[sum as usize] = match made {
                Ok(text) => SumState::Done(text),
                Err(e) => SumState::Failed(e.to_string()),
            };
        }
    }

    fn start(&mut self, item: PathBuf, sum: Sum, ctx: &egui::Context) {
        if matches!(self.state(sum), SumState::Running { .. }) {
            return;
        }
        let read = Arc::new(AtomicU64::new(0));
        let (count, stop) = (Arc::clone(&read), Arc::clone(&self.stop));
        let (send, repaint) = (self.send.clone(), ctx.clone());
        let started = std::thread::Builder::new()
            .name("crowbar-checksum".into())
            .spawn(move || {
                let _ = send.send((sum, engine::checksum(&item, sum, &stop, &count)));
                repaint.request_repaint();
            });
        self.states[sum as usize] = match started {
            Ok(_) => SumState::Running { read },
            Err(e) => SumState::Failed(e.to_string()),
        };
    }

    /// The expected checksum: the first word, as `sha256sum` writes the
    /// file's name after it.
    fn wanted(&self) -> Option<&str> {
        self.expected.split_whitespace().next()
    }

    /// The kind of checksum to make for what is expected, if it is to be.
    pub fn to_make(&self) -> Option<Sum> {
        self.wanted()
            .and_then(Sum::of)
            .filter(|&sum| matches!(self.state(sum), SumState::Idle))
    }

    pub fn verdict(&self) -> Verdict {
        let Some(wanted) = self.wanted() else {
            return Verdict::None;
        };
        let Some(sum) = Sum::of(wanted) else {
            return Verdict::Invalid;
        };
        match self.state(sum) {
            SumState::Done(made) if made.eq_ignore_ascii_case(wanted) => Verdict::Match,
            SumState::Done(_) => Verdict::Differs,
            SumState::Failed(_) => Verdict::Unread,
            SumState::Idle | SumState::Running { .. } => Verdict::Checking,
        }
    }
}

impl Drop for Sums {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// "3 files, 1 folder".
pub fn count_text(files: u64, folders: u64) -> String {
    let some = |n: u64, one: &str, more: &str| {
        format!(
            "{} {}",
            crate::format::thousands(n),
            if n == 1 { one } else { more }
        )
    };
    format!(
        "{}, {}",
        some(files, "file", "files"),
        some(folders, "folder", "folders")
    )
}

/// "8.42 GB (9,040,123,456 bytes)".
pub fn bytes_text(bytes: u64) -> String {
    format!(
        "{} ({} bytes)",
        crate::format::total(bytes),
        crate::format::thousands(bytes)
    )
}

/// "Tuesday, 22 December 2026 15:47:15".
pub fn full_date(t: SystemTime) -> String {
    let date = crowbar_fs_engine::long_date(t);
    match date.zip(crowbar_fs_engine::time_of_day(t, true)) {
        Some((date, time)) => format!("{date} {time}"),
        None => crate::format::date_time(t),
    }
}

/// "Just now", "5 minutes ago", "Today at 15:47", "Yesterday at 09:10", or
/// the whole date.
pub fn relative_date(t: SystemTime, now: SystemTime) -> String {
    if let Ok(ago) = now.duration_since(t) {
        match ago.as_secs() / 60 {
            0 => return "Just now".to_owned(),
            1 => return "1 minute ago".to_owned(),
            n if n < 60 => return format!("{n} minutes ago"),
            _ => {}
        }
    }
    let day = |t| crowbar_fs_engine::local_time(t).map(|[y, m, d, ..]| [y, m, d]);
    let Some(time) = crowbar_fs_engine::time_of_day(t, false) else {
        return crate::format::date_time(t);
    };
    if day(t) == day(now) {
        return format!("Today at {time}");
    }
    if now
        .checked_sub(Duration::from_secs(86_400))
        .is_some_and(|before| day(t) == day(before))
    {
        return format!("Yesterday at {time}");
    }
    match crowbar_fs_engine::long_date(t) {
        Some(date) => format!("{date} at {time}"),
        None => crate::format::date_time(t),
    }
}

/// The thread's work: the quick facts, then what takes longer.
fn read(items: &[PathBuf], stop: &AtomicBool, tell: &dyn Fn(Found)) {
    let mut metas = Vec::with_capacity(items.len());
    for item in items {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match std::fs::symlink_metadata(item) {
            Ok(meta) => metas.push((item.clone(), meta)),
            Err(e) => {
                tell(Found::Failed(format!("{}: {e}", name_of(item))));
                return;
            }
        }
    }
    let facts = facts(&metas);
    let regular = facts.regular;
    tell(Found::Facts(facts));
    tell(Found::Access(Access::read(&metas)));
    if let [item] = items {
        tell(Found::Notes(engine::notes(item)));
    }
    let kind = crowbar_fs_engine::apps::file_type(items);
    let picture = regular && kind.mime.starts_with("image/");
    tell(Found::Type(kind));
    if let (true, [item]) = (picture, items) {
        if let Some((w, h)) = crowbar_thumbs::picture_size(item) {
            tell(Found::Pixels(w, h));
        }
    }
    let folders = || metas.iter().filter(|(_, m)| m.is_dir());
    if let ([(item, _)], Some(_)) = (metas.as_slice(), folders().next()) {
        if let Ok((total, free)) = crowbar_fs_engine::disk_space(item) {
            tell(Found::Space(total, free));
        }
    }
    let mut sum = FolderSize::default();
    for (path, _) in folders() {
        match folder_size(&StdLister, path, stop) {
            Ok(size) => {
                sum.bytes += size.bytes;
                sum.files += size.files;
                sum.dirs += size.dirs;
                sum.errors += size.errors;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return,
            Err(_) => sum.errors += 1,
        }
    }
    tell(Found::Folders(sum));
}

fn facts(metas: &[(PathBuf, std::fs::Metadata)]) -> Facts {
    use std::os::unix::fs::MetadataExt;
    let mut facts = Facts::default();
    for (_, meta) in metas {
        if meta.is_dir() {
            facts.folders += 1;
        } else {
            facts.files += 1;
            facts.bytes += meta.len();
            facts.on_disk += meta.blocks() * 512;
        }
    }
    let parent = metas.first().and_then(|(p, _)| p.parent());
    facts.location = parent
        .filter(|dir| metas.iter().all(|(p, _)| p.parent() == Some(dir)))
        .map(|dir| dir.display().to_string());
    if let [(path, meta)] = metas {
        facts.created = meta.created().ok();
        facts.modified = meta.modified().ok();
        facts.accessed = meta.accessed().ok();
        facts.regular = std::fs::metadata(path).is_ok_and(|m| m.is_file());
        facts.target = std::fs::read_link(path)
            .ok()
            .map(|t| t.display().to_string());
    }
    facts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(of: Of, modes: &[u32]) -> Access {
        let (known, value) = common(modes);
        Access {
            of,
            known,
            value,
            was: (known, value),
            only_links: false,
            acl: false,
            rights: Rights::default(),
            user: None,
            group: None,
            owned_by: (None, None),
            inside: false,
            advanced: false,
        }
    }

    #[test]
    fn permissions_read_as_people_say_them() {
        assert_eq!(mode_text(0o644), "rw-r--r-- (644)");
        assert_eq!(mode_text(0o1755), "rwxr-xr-x (1755)");
        let file = access(Of::Files, &[0o640]);
        let levels = CLASSES.map(|(_, shift)| file.level(shift));
        assert_eq!(
            levels,
            [
                Some(Level::Modify),
                Some(Level::View),
                Some(Level::Forbidden)
            ]
        );
        // A folder that can be read but not opened has no word for it.
        assert_eq!(access(Of::Folders, &[0o744]).level(3), None);
        assert_eq!(access(Of::Files, &[0o644, 0o640]).level(0), None);
    }

    #[test]
    fn a_program_runs_for_those_who_may_read_it() {
        let mut file = access(Of::Files, &[0o640]);
        assert_eq!(file.runs(), Some(false));
        assert_eq!(file.change(), None);
        file.set_runs(true);
        let change = file.change().unwrap();
        assert_eq!((change.touch, change.bits), (0o110, 0o110));
        file.set_level(0, Level::View);
        assert_eq!(file.text().unwrap(), "rwxr-xr-x (755)");
        file.set_level(3, Level::Forbidden);
        assert_eq!(file.text().unwrap(), "rwx---r-x (705)");
        file.set_runs(false);
        assert_eq!(file.text().unwrap(), "rw----r-- (604)");
        assert_eq!(access(Of::Files, &[0o744]).runs(), None);
    }

    #[test]
    fn only_what_was_edited_changes() {
        let mut both = access(Of::Files, &[0o644, 0o600]);
        assert_eq!(both.change(), None);
        both.set_level(3, Level::View);
        let change = both.change().unwrap();
        // The others' differ still, and stay as they are.
        assert_eq!((change.touch, change.bits), (0o040, 0o040));
        // Back as it was: nothing to do.
        let mut one = access(Of::Files, &[0o644]);
        one.set_level(0, Level::Forbidden);
        one.set_level(0, Level::View);
        assert_eq!(one.change(), None);
        // Asked for everything inside: all that is shown is set.
        let mut folder = access(Of::Folders, &[0o755]);
        folder.inside = true;
        let change = folder.change().unwrap();
        assert_eq!((change.touch, change.bits), (0o777, 0o755));
    }

    #[test]
    fn an_expected_checksum_is_compared() {
        let mut sums = Sums::new();
        assert_eq!(sums.verdict(), Verdict::None);
        sums.expected = "not one".into();
        assert_eq!((sums.verdict(), sums.to_make()), (Verdict::Invalid, None));
        sums.expected = " 900150983CD24FB0D6963F7D28E17F72  abc.txt\n".into();
        assert_eq!(sums.verdict(), Verdict::Checking);
        assert_eq!(sums.to_make(), Some(Sum::Md5));
        let made = |text: &str| SumState::Done(text.to_owned());
        sums.states[Sum::Md5 as usize] = made("900150983cd24fb0d6963f7d28e17f72");
        assert_eq!((sums.verdict(), sums.to_make()), (Verdict::Match, None));
        sums.states[Sum::Md5 as usize] = made("900150983cd24fb0d6963f7d28e17f73");
        assert_eq!(sums.verdict(), Verdict::Differs);
    }

    #[test]
    fn recent_dates_are_told_by_how_long_ago() {
        let now = SystemTime::now();
        let ago = |secs| relative_date(now - Duration::from_secs(secs), now);
        assert_eq!(ago(5), "Just now");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(59 * 60), "59 minutes ago");
        assert!(ago(86_400).starts_with("Yesterday at "));
        assert!(ago(86_400 * 40).contains(" at "));
        assert_eq!(count_text(1, 3000), "1 file, 3,000 folders");
        assert_eq!(bytes_text(2048), "2 KB (2,048 bytes)");
    }

    /// Reads a folder, edits a file in it and writes that, as the window does.
    #[test]
    fn edits_reach_the_file_on_ok() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("crowbar-props-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("sub").join("a.txt");
        std::fs::write(&file, b"12345").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ctx = egui::Context::default();
        let wait = |props: &mut Properties, until: &dyn Fn(&Properties) -> bool| {
            let start = Instant::now();
            loop {
                let done = props.poll();
                if until(props) {
                    return done;
                }
                assert!(start.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        let mut props = Properties::open(vec![dir.clone()], false, &ctx);
        wait(&mut props, &|p| p.folders.is_some());
        let size = props.folders.as_ref().unwrap();
        assert_eq!((size.bytes, size.files, size.dirs), (5, 1, 1));
        assert!(props.is_dir && props.space.is_some());
        assert!(!props.tabs().contains(&Tab::Checksums));

        let link = dir.join("link");
        std::os::unix::fs::symlink("sub", &link).unwrap();
        let mut props = Properties::open(vec![link], false, &ctx);
        wait(&mut props, &|p| p.kind.is_some());
        assert!(props.is_dir);
        assert_eq!(props.facts.as_ref().unwrap().target.as_deref(), Some("sub"));

        let mut props = Properties::open(vec![file.clone()], true, &ctx);
        wait(&mut props, &|p| p.kind.is_some());
        assert!(props.tabs().contains(&Tab::Checksums));
        assert!(!props.edited());
        props.access.as_mut().unwrap().set_level(3, Level::View);
        props.name = Some("a/b".into());
        assert!(props.edited());
        props.apply();
        assert!(props.error.is_some() && !props.applying());
        props.name = Some("b.txt".into());
        props.apply();
        assert!(wait(&mut props, &|p| !p.applying()));
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert_eq!(props.rename(), Some((file, "b.txt".into())));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
