//! File commands: open, delete, rename, new folder, copy, cut and paste.
//!
//! Everything that touches files goes to the `crowbar-fileops` thread
//! ([`FileOps`]), whose shell dialogs (progress, conflicts, confirmations)
//! belong to our window. The clipboard calls are the UI-thread exception (see
//! [`crate::shell`]). The list updates through the watcher; what an operation
//! created is selected once a refresh shows it.

use super::CrowbarApp;
use crate::archives::{Finished, Purpose, Starter};
use crate::search::{leaf, parent, Scope};
use crate::selection::{find_flat, Mods, Rows, Selection, Stamp};
use crate::shell::clipboard::{self, Effect, Files};
use crate::shell::context_menu::{self, Choice, Request, Target};
use crate::shell::dragdrop::{self, same_path, Zone, ZoneRow};
use crate::ui::address::NavCommand;
use crate::ui::command_bar::Ask;
use crate::ui::context_menu::{Menu as AppMenu, OpenWith, Pick, Shown, NEW_FILES};
use crate::ui::queue::QueueAsk;
use crate::ui::rename::{validate, Rename, RenameEnd};
use crate::ui::status::Notice;
use crate::ui::table::Scroll;
use crate::ui::trash::{Answer, Question, BIN};
use crate::undo::{Action, Ended, Origin, Plan, Track};
use crowbar_fs_engine::{
    archive, CopyKind, CopyOutcome, CopyPhase, FileOps, JobId, JobView, JobWatch, Op, OpEvent, OpId,
};
use egui::{Event, Key, Modifiers};
use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Opening more files than this at once needs a smaller selection (Explorer
/// asks first; a stray Ctrl+A, Enter should not start 100k programs).
const MAX_OPEN: usize = 15;

/// Pinning more folders than this at once takes the first ones.
const MAX_PINS: usize = 50;

/// How long after an operation ends its items may take to show up and still
/// be selected.
const SELECT_WAIT: Duration = Duration::from_secs(3);

/// An operation not finished yet.
pub(super) struct Running {
    op: OpId,
    /// What it is called in messages.
    what: &'static str,
    /// The pane it was started in.
    pane: u64,
    changes: Folders,
}

/// The folders whose items an operation adds, removes or renames.
#[derive(Default)]
pub(super) struct Folders {
    /// As [`dragdrop::plain`] has them.
    all: HashSet<PathBuf>,
    /// The last one added: most items come from one folder.
    last: PathBuf,
}

impl Folders {
    /// The folders `items` are in.
    pub(super) fn with<'a>(items: impl IntoIterator<Item = &'a PathBuf>) -> Folders {
        let mut folders = Folders::default();
        folders.add_all(items);
        folders
    }

    /// Those `op` changes, as far as it says itself.
    fn of(op: &Op) -> Folders {
        let mut folders = Folders::default();
        match op {
            Op::Copy { dest, .. } => folders.add(dest),
            Op::Move { sources, dest } => {
                folders.add_all(sources);
                folders.add(dest);
            }
            Op::Delete { items, .. } | Op::PutBack { items } => folders.add_all(items),
            Op::Rename { item, .. } => folders.add_all([item]),
            Op::NewFolder { parent, .. } | Op::NewFile { parent, .. } => folders.add(parent),
            Op::MoveTo { pairs } | Op::Renames { pairs } => {
                folders.add_all(pairs.iter().map(|(from, _)| from));
                folders.add_all(pairs.iter().map(|(_, to)| to));
            }
            Op::Restore { items } => folders.add_all(items.iter().map(|(_, to)| to)),
            Op::EmptyTrash { folder } => folders.add(folder),
            Op::Open { .. } | Op::OpenWith { .. } | Op::Terminal { .. } | Op::Run { .. } => {}
        }
        folders
    }

    fn add(&mut self, folder: &Path) {
        if self.last.as_os_str() != folder.as_os_str() {
            self.last = folder.to_path_buf();
            let plain = dragdrop::plain(folder);
            if !self.all.contains::<Path>(plain.as_ref()) {
                self.all.insert(plain.to_path_buf());
            }
        }
    }

    fn add_all<'a>(&mut self, items: impl IntoIterator<Item = &'a PathBuf>) {
        for folder in items.into_iter().filter_map(|item| item.parent()) {
            self.add(folder);
        }
    }

    pub(super) fn has(&self, folder: &Path) -> bool {
        self.all.contains::<Path>(dragdrop::plain(folder).as_ref())
    }

    /// Whether a search in `scope` looks in one of them.
    pub(super) fn any_in(&self, scope: &Scope) -> bool {
        match scope {
            Scope::AllDrives => true,
            Scope::Folder(top) => {
                let top = dragdrop::plain(top).to_path_buf();
                self.all.iter().any(|folder| folder.starts_with(&top))
            }
        }
    }
}

/// Items an operation creates, to select once the list shows them.
pub(super) struct WantSelect {
    op: OpId,
    folder: PathBuf,
    names: Vec<OsString>,
    /// Rename the item once it is selected (a new folder), if the pane has
    /// had the keys all the time.
    pub(super) rename: bool,
    /// The quick filter stays, even if it hides them: items the user renamed.
    keep_filter: bool,
    /// Set when the operation ends: stop waiting after this.
    until: Option<Instant>,
    /// The selection when it started: one the user changed since stays.
    unless_touched: Stamp,
}

/// Items made some other way, to select once `folder` lists them.
pub(super) struct SelectAfter {
    pub folder: PathBuf,
    pub names: Vec<OsString>,
    pub until: Instant,
    /// The selection when a job in the background started: one the user
    /// changed since stays.
    pub unless_touched: Option<Stamp>,
}

impl SelectAfter {
    /// Items the user asked to be shown, in a folder that may have to be
    /// listed first.
    pub fn shown(folder: PathBuf, names: Vec<OsString>) -> SelectAfter {
        SelectAfter {
            folder,
            names,
            until: Instant::now() + Duration::from_secs(5),
            unless_touched: None,
        }
    }
}

/// A queue job not ended yet, and what to do when it ends.
pub(super) struct QueueWatch {
    job: JobWatch,
    /// The pane it was started in.
    pane: u64,
    changes: Folders,
    /// Select what it made if that pane still shows this folder, and its
    /// selection is still the one it had.
    select_in: Option<(PathBuf, Stamp)>,
    /// A paste of cut files: the clipboard's sequence, emptied once done.
    clipboard: Option<u32>,
}

/// A right-click menu to show at the start of the next frame, once the
/// selection it is for has been drawn.
pub(super) struct MenuAsk {
    /// Screen pixels.
    at: (i32, i32),
    /// The same place in points, for the app's own menu.
    point: egui::Pos2,
    /// For the selection; otherwise for the folder background.
    items: bool,
    extended: bool,
    /// Frames to wait first: a click is handled after the table is drawn,
    /// so only the next frame shows the new selection.
    wait: u8,
}

/// A drag of the selection out of the window, started next frame (like
/// `MenuAsk`, once the selection it drags is on screen).
pub(super) struct DragAsk {
    wait: u8,
}

/// Items that were cut: dimmed until pasted, or until something else
/// replaces them on the clipboard.
pub(super) struct CutMarks {
    pub items: Selection,
    sequence: u32,
}

impl CrowbarApp {
    /// A text field has the keyboard (address bar or rename): file keys are off.
    pub(super) fn typing(&self) -> bool {
        self.pane.address.is_editing()
            || self.pane.rename.is_some()
            || self.pane.search_box.has_focus()
            || self.pane.filter.has_focus()
            || self.palette.is_open()
            // The app's own right-click menu is open.
            || self.app_menu.is_some()
            || self.dialog_open()
    }

    /// A dialog is over the window and has the keys: none may reach the
    /// list, the tabs or a command. Every dialog belongs here.
    pub(super) fn dialog_open(&self) -> bool {
        self.locks.is_some()
            || self.batch_rename.is_some()
            || self.explorer_switch.asking
            || self.properties_open()
            || self.trash_question.is_some()
            || !self.launches.is_empty()
    }

    /// The selection as the shell takes it: a folder and names in it. Search
    /// results from one folder use that folder; from several, the desktop
    /// (an empty path) with full paths.
    fn shell_items(&self) -> (PathBuf, Vec<OsString>) {
        let entries: Vec<&crowbar_fs_engine::Entry> = self
            .pane
            .selection
            .flats()
            .filter_map(|flat| self.pane.folder.get(flat))
            .collect();
        if !self.pane.folder.is_results() {
            let names = entries.iter().map(|e| e.name.clone()).collect();
            return (self.pane.folder.path().to_path_buf(), names);
        }
        let first = entries.first().map(|e| parent(&e.name));
        let shared =
            first.filter(|dir| !dir.is_empty() && entries.iter().all(|e| parent(&e.name) == *dir));
        match shared {
            Some(dir) => {
                let names = entries.iter().map(|e| leaf(&e.name).to_owned()).collect();
                (PathBuf::from(dir), names)
            }
            None => {
                let names = entries.iter().map(|e| e.name.clone()).collect();
                (PathBuf::new(), names)
            }
        }
    }

    /// A command bar button.
    pub(super) fn command_bar(&mut self, ctx: &egui::Context, ask: Ask) -> Option<NavCommand> {
        // These end in the list: it has to be on screen.
        if matches!(ask, Ask::NewFolder | Ask::Paste | Ask::SelectAll) {
            self.leave_map();
        }
        match ask {
            Ask::Undo => self.undo(),
            Ask::Redo => self.redo(),
            Ask::NewFolder => self.new_folder(),
            Ask::Cut => self.put_on_clipboard(Effect::Move),
            Ask::Copy => self.put_on_clipboard(Effect::Copy),
            Ask::Paste => self.paste(),
            Ask::Rename => self.start_rename(ctx),
            Ask::Delete => self.delete(true),
            Ask::Properties => self.properties(ctx),
            Ask::SelectAll => self.pane.selection.select_rows(&self.pane.folder),
            Ask::Share => self.shell_verb("Windows.ModernShare", "Share"),
            Ask::CopyPath => self.copy_paths(ctx),
            Ask::View(view) => self.set_view(view),
            Ask::NavPane => self.nav_pane = !self.nav_pane,
            Ask::PreviewPane => self.preview = !self.preview,
            Ask::SaveSearch => self.save_search(),
            Ask::WhoUses => self.who_uses(ctx, self.selected_paths()),
            Ask::BatchRename => self.batch_rename(ctx),
            Ask::ExtractAll => self.extract_all(),
            Ask::ToOtherPane { moving } => self.send_to_other_pane(moving),
            Ask::Palette => self.palette.open(),
            Ask::DualPane => self.toggle_split(ctx),
            Ask::MaterialIcons => {
                let on = !self.icons.material_on();
                self.icons.set_material(on);
            }
            // Off at once (it is the way back); on after the question.
            Ask::ExplorerDefault => match self.explorer_switch.on() {
                Some(true) => self.explorer_switch.turn(ctx, false),
                Some(false) => self.explorer_switch.asking = true,
                None => {}
            },
            Ask::OpenInExplorer => self.open_in_explorer(),
            Ask::PutBack => self.put_back(),
            Ask::EmptyTrash => self.ask_empty_trash(None),
        }
        None
    }

    /// The folder shown in File Explorer, the one selected item selected;
    /// for an archive's insides, the archive file itself.
    fn open_in_explorer(&mut self) {
        if self.pane.folder.is_results() {
            return;
        }
        let folder = self.pane.folder.path().to_path_buf();
        let item = match archive::split(&folder).map(|(file, _)| file) {
            Some(file) => Some(file),
            None => {
                let mut selected = self.selected_paths();
                (selected.len() == 1).then(|| selected.remove(0))
            }
        };
        #[cfg(windows)]
        crate::explorer_default::show_in_file_explorer(&folder, item.as_deref());
        #[cfg(not(windows))]
        let _ = item;
    }

    /// Takes `path` off Quick access (the nav pane's menu), on the places
    /// thread; [`Self::pinned`] tells how it went.
    pub(super) fn unpin(&mut self, path: &Path) {
        self.places.pin(vec![path.to_path_buf()], false);
    }

    /// Runs the shell menu's `verb` for the selection, or for the folder
    /// when nothing is selected, without showing the menu.
    fn shell_verb(&mut self, verb: &str, what: &str) {
        if self.read_only(what) || self.refuse_in_trash(what) {
            return;
        }
        let items = self.pane.selection.count() > 0;
        if !items && self.pane.folder.is_results() {
            return;
        }
        let (folder, names) = if items {
            self.shell_items()
        } else {
            (self.pane.folder.path().to_path_buf(), Vec::new())
        };
        // The folder itself: its parent's menu for it (the background menu
        // has no Properties for the folder).
        let (folder, names) = match (items, folder.parent(), folder.file_name()) {
            (false, Some(parent), Some(name)) => (parent.to_path_buf(), vec![name.to_owned()]),
            _ => (folder, names),
        };
        let target = if names.is_empty() {
            Target::Background
        } else {
            Target::Items(&names)
        };
        let request = Request {
            owner: self.hwnd,
            folder: &folder,
            target,
            at: context_menu::cursor_pos(),
            extended: false,
            can_paste: false,
            new_tab: false,
            other_pane: false,
        };
        self.times.skip_frame();
        if let Err(e) = context_menu::run_verb(&request, verb) {
            self.message = Some(match e.kind() {
                io::ErrorKind::NotFound => format!("{what} is not available here"),
                _ => format!("{what}: {e}"),
            });
        }
    }

    /// Ctrl+Shift+C: the selected items' paths, quoted, one per line (as
    /// Explorer's "Copy as path").
    fn copy_paths(&mut self, ctx: &egui::Context) {
        self.copy_these_paths(ctx, &self.selected_paths());
    }

    pub(super) fn copy_these_paths(&mut self, ctx: &egui::Context, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let text: Vec<String> = paths
            .iter()
            .map(|p| format!("\"{}\"", plain_path(p).display()))
            .collect();
        ctx.copy_text(text.join("\r\n"));
        let n = paths.len();
        let note = if n == 1 {
            "Copied the path".to_owned()
        } else {
            format!("Copied {n} paths")
        };
        self.message = None;
        self.notice = Some(Notice::new(note, Instant::now()));
    }

    /// Commands that need a folder say so in search results.
    /// The folder shown is an archive or in one (not search results).
    pub(super) fn in_archive(&self) -> bool {
        !self.pane.folder.is_results() && archive::is_inside(self.pane.folder.path())
    }

    /// Inside an archive nothing changes: says so. True when refused.
    fn read_only(&mut self, what: &str) -> bool {
        if self.in_archive() {
            self.message = Some(format!("{what}: an archive is read-only"));
            return true;
        }
        false
    }

    /// Whether the folder shown is a trash, or in one.
    pub(super) fn in_trash(&self) -> bool {
        bin_of(self.pane.folder.path()).is_some()
    }

    /// Whether the folder shown is a trash itself (not a folder in it).
    pub(super) fn trash_shown(&self) -> bool {
        let folder = self.pane.folder.path();
        !self.pane.folder.is_results() && bin_of(folder) == Some(folder)
    }

    /// Says why `what` cannot be done if the folder shown is in the trash:
    /// each item there has a record that must keep matching it.
    fn refuse_in_trash(&mut self, what: &str) -> bool {
        let refuse = self.in_trash();
        if refuse {
            self.message = Some(format!("{what}: not in the {BIN}; restore items first"));
        }
        refuse
    }

    /// [`Self::refuse_in_trash`] on Windows only, for what would take an item
    /// as it is there: its file has a name of the bin's own, and File Explorer
    /// opens and copies none either.
    fn refuse_in_bin(&mut self, what: &str) -> bool {
        cfg!(windows) && self.refuse_in_trash(what)
    }

    /// Puts the selected items of the trash shown back where they were.
    fn put_back(&mut self) {
        let items = self.selected_paths();
        if self.trash_shown() && !items.is_empty() {
            self.submit(Op::PutBack { items });
        }
    }

    /// Asks before emptying the trash `folder`: else the one shown, else
    /// the home one.
    pub(super) fn ask_empty_trash(&mut self, folder: Option<PathBuf>) {
        let shown = bin_of(self.pane.folder.path()).map(Path::to_path_buf);
        let home = || self.places.get().trash.first().map(|t| t.path.clone());
        match folder.or(shown).or_else(home) {
            Some(folder) => self.trash_question = Some(Question::Empty(folder)),
            None => self.message = Some(format!("The {BIN} cannot be opened")),
        }
    }

    /// Draws the question before deleting for good, if asked, and does it
    /// once answered.
    pub(super) fn show_trash_question(&mut self, ctx: &egui::Context) {
        let Some(question) = &self.trash_question else {
            return;
        };
        let Some(answer) = crate::ui::trash::show(ctx, question) else {
            return;
        };
        match (answer, self.trash_question.take()) {
            (Answer::Delete, Some(Question::Empty(folder))) => {
                self.submit(Op::EmptyTrash { folder });
            }
            (Answer::Delete, Some(Question::Erase(items) | Question::Forever(items))) => {
                self.submit(Op::Delete {
                    items,
                    recycle: false,
                });
            }
            _ => {}
        }
    }

    /// Asks whether to run a program or script that was opened, if one was.
    pub(super) fn show_launch_question(&mut self, ctx: &egui::Context) {
        use crate::ui::launch::Answer;
        let Some(question) = self.launches.front() else {
            return;
        };
        let size = crate::icons::Size::for_px(48.0 * ctx.pixels_per_point());
        let name = question.item.file_name().unwrap_or_default();
        let icon = self.icons.of_name(name, size);
        let Some(answer) = crate::ui::launch::show(ctx, question, icon) else {
            return;
        };
        if let (Some(question), Answer::Do(how)) = (self.launches.pop_front(), answer) {
            let item = question.item;
            self.submit(Op::Run { item, how });
        }
    }

    /// The selected archive files, at most `limit` looked at.
    pub(super) fn selected_archives(&self, limit: usize) -> Vec<PathBuf> {
        self.pane
            .selection
            .flats()
            .take(limit)
            .filter_map(|flat| self.pane.folder.get(flat))
            .filter(|e| !e.is_dir && archive::kind_of(&e.name).is_some())
            .map(|e| self.pane.folder.path().join(&e.name))
            .collect()
    }

    /// Whom a job started now is for.
    fn starter(&self) -> Starter {
        Starter {
            pane: self.pane.id,
            place: self.pane.place(),
            selection: self.pane.selection.stamp(),
        }
    }

    /// Extracts `paths` (in the archive shown) for `purpose`.
    fn extract(&mut self, purpose: Purpose, paths: Vec<PathBuf>) {
        let Some((archive, _)) = archive::split(self.pane.folder.path()) else {
            return;
        };
        let items: Vec<PathBuf> = paths
            .iter()
            .filter_map(|p| p.strip_prefix(&archive).ok().map(Path::to_path_buf))
            .collect();
        let what = match paths.as_slice() {
            // Display only.
            [one] => one
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            many => format!("{} items", crate::format::thousands(many.len() as u64)),
        };
        if !items.is_empty() {
            self.message = None;
            let starter = self.starter();
            self.extractions
                .start(purpose, archive, items, what, starter);
        }
    }

    /// Extract all: the archive shown, or each archive selected, into a new
    /// folder beside it.
    fn extract_all(&mut self) {
        if self.refuse_in_trash("Extract") {
            return;
        }
        let archives = match archive::split(self.pane.folder.path()) {
            Some((archive, _)) if self.in_archive() => vec![archive],
            _ => self.selected_archives(usize::MAX),
        };
        for archive in archives {
            // Display only.
            let what = archive
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let starter = self.starter();
            self.extractions
                .start(Purpose::All, archive, Vec::new(), what, starter);
        }
    }

    /// Acts on a finished extraction: opens, puts on the clipboard, or goes
    /// to the new folder, in the pane that asked for it.
    pub(super) fn extracted(&mut self, ctx: &egui::Context, finished: Finished) {
        let made = match finished.result {
            Ok(made) => made,
            Err(e) if e == "stopped" => return,
            Err(e) => {
                let what = if finished.purpose == Purpose::Compress {
                    "compress"
                } else {
                    "extract"
                };
                self.message = Some(format!("Cannot {what}: {e}"));
                return;
            }
        };
        match finished.purpose {
            Purpose::Open => {
                for item in made {
                    self.submit(Op::Open { item });
                }
            }
            Purpose::Copy if made.is_empty() => {} // all left out
            Purpose::Copy => {
                if let Err(e) = clipboard::put_files(self.hwnd, &made, Effect::Copy) {
                    self.message = Some(format!("Cannot use the clipboard: {e}"));
                }
                self.pane.cut = None;
            }
            Purpose::All => {
                let starter = finished.starter;
                self.changed_by_user(&Folders::with(&made), starter.pane, Instant::now());
                let Some(folder) = made.into_iter().next() else {
                    return;
                };
                let note = format!("Extracted to {}", plain_path(&folder).display());
                let went = self.on_pane(starter.pane, |app| {
                    let still_there = app.pane.place() == starter.place;
                    if still_there {
                        app.run(ctx, NavCommand::Go(folder));
                    }
                    still_there
                });
                // Closed, or the user is somewhere else in it by now.
                if went != Some(true) {
                    self.notice = Some(Notice::new(note, Instant::now()));
                }
            }
            // Selected once the folder shows them.
            Purpose::Here | Purpose::Compress => {
                let pane = finished.starter.pane;
                self.changed_by_user(&Folders::with(&made), pane, Instant::now());
                self.on_pane(pane, |app| {
                    app.select_landed(&made, Some(finished.starter.selection));
                });
            }
        }
    }

    fn needs_folder(&mut self, what: &str) -> bool {
        if self.pane.folder.is_results() {
            self.message = Some(format!("{what} works in a folder, not in search results"));
            return true;
        }
        false
    }

    /// Ctrl+Z, Ctrl+Y (and Ctrl+Shift+Z), Del, Shift+Del, F2, Ctrl+Shift+N,
    /// Ctrl+C/X/V (and Ctrl/Shift+Insert), Enter.
    pub(super) fn file_keys(&mut self, ui: &mut egui::Ui) -> Option<NavCommand> {
        if self.typing() {
            return None;
        }
        if self.on_map() {
            return self.map_keys(ui);
        }
        let pressed = |mods: Modifiers, key: Key| ui.input_mut(|i| i.consume_key(mods, key));
        // Shift+Del before Del: a pattern without Shift also matches with it.
        if pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
            || pressed(Modifiers::COMMAND, Key::Y)
        {
            self.redo();
        } else if pressed(Modifiers::COMMAND, Key::Z) {
            self.undo();
        } else if pressed(Modifiers::SHIFT, Key::Delete) {
            self.delete(false);
        } else if pressed(Modifiers::NONE, Key::Delete) {
            self.delete(true);
        } else if pressed(Modifiers::NONE, Key::F2) {
            self.start_rename(&ui.ctx().clone());
        } else if pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::N) {
            self.new_folder();
        } else if pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::C) {
            self.copy_paths(ui.ctx());
        } else if pressed(Modifiers::ALT, Key::Enter) {
            self.properties(&ui.ctx().clone());
        } else if pressed(Modifiers::COMMAND, Key::C) || pressed(Modifiers::COMMAND, Key::Insert) {
            self.put_on_clipboard(Effect::Copy);
        } else if pressed(Modifiers::COMMAND, Key::X) {
            self.put_on_clipboard(Effect::Move);
        } else if pressed(Modifiers::COMMAND, Key::V) || pressed(Modifiers::SHIFT, Key::Insert) {
            self.paste();
        } else if pressed(Modifiers::COMMAND, Key::Enter) {
            self.open_in_new_tabs(&ui.ctx().clone());
        } else if pressed(Modifiers::NONE, Key::Enter) {
            return self.open_selection();
        } else if pressed(Modifiers::SHIFT, Key::F10) || pressed(Modifiers::NONE, Key::Menu) {
            self.keyboard_menu(ui.ctx());
        }
        None
    }

    /// Right-click on display row `row`: an unselected row becomes the
    /// selection; the menu is for the selection, focused on that row.
    pub(super) fn row_menu(&mut self, ctx: &egui::Context, row: usize, extended: bool) {
        if self.read_only("The right-click menu") {
            return;
        }
        let flat = self.pane.folder.flat(row);
        let mods = if self.pane.selection.contains(flat) {
            Mods {
                ctrl: true,
                shift: false,
            } // focus only
        } else {
            Mods::default()
        };
        self.pane.selection.move_to(&self.pane.folder, row, mods);
        self.pane.type_ahead.reset();
        let at = context_menu::cursor_pos();
        let point = pointer(ctx);
        self.ask_menu(
            ctx,
            MenuAsk {
                at,
                point,
                items: true,
                extended,
                wait: 1,
            },
        );
    }

    /// Right-click on empty space: the folder's own menu.
    pub(super) fn background_menu(&mut self, ctx: &egui::Context, extended: bool) {
        if self.read_only("The right-click menu") {
            return;
        }
        self.pane.selection.clear();
        self.pane.type_ahead.reset();
        let at = context_menu::cursor_pos();
        let point = pointer(ctx);
        self.ask_menu(
            ctx,
            MenuAsk {
                at,
                point,
                items: false,
                extended,
                wait: 1,
            },
        );
    }

    /// Shift+F10 or the menu key: at the focused row for a selection, else at
    /// the top of the list for the folder.
    fn keyboard_menu(&mut self, ctx: &egui::Context) {
        if self.read_only("The right-click menu") {
            return;
        }
        let items = self.pane.selection.count() > 0;
        let point = match (items, self.pane.focus_rect) {
            (true, Some(rect)) => rect.left_bottom() + egui::vec2(24.0, 0.0),
            _ => self.pane.list_origin.unwrap_or_default() + egui::vec2(8.0, 8.0),
        };
        let ppp = ctx.pixels_per_point();
        let at = context_menu::client_to_screen(
            self.hwnd,
            (point.x * ppp) as i32,
            (point.y * ppp) as i32,
        );
        // Handled before the table is drawn, so this frame already shows it.
        self.ask_menu(
            ctx,
            MenuAsk {
                at,
                point,
                items,
                extended: false,
                wait: 0,
            },
        );
    }

    fn ask_menu(&mut self, ctx: &egui::Context, ask: MenuAsk) {
        self.menu = Some(ask);
        ctx.request_repaint();
    }

    /// Shows an asked-for menu (from `logic`, once a frame with the new
    /// selection is on screen) and carries out the choice.
    pub(super) fn show_menu(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(mut ask) = self.menu.take() else {
            return;
        };
        if ask.wait > 0 {
            ask.wait -= 1;
            self.menu = Some(ask);
            ctx.request_repaint();
            return;
        }
        // Search results have no folder of their own to show a menu for.
        if !ask.items && self.pane.folder.is_results() {
            return;
        }
        let (folder, names) = if ask.items {
            self.shell_items()
        } else {
            (self.pane.folder.path().to_path_buf(), Vec::new())
        };
        if ask.items && names.is_empty() {
            return;
        }
        let target = if ask.items {
            Target::Items(&names)
        } else {
            Target::Background
        };
        let request = Request {
            owner: self.hwnd,
            folder: &folder,
            target,
            at: ask.at,
            extended: ask.extended,
            can_paste: clipboard::has_files(),
            new_tab: ask.items && !self.selected_folders(1).is_empty(),
            other_pane: ask.items && self.tab().split(),
        };
        // The menu waits for the user inside this frame.
        self.times.skip_frame();
        self.message = None;
        // The shell's menu is for files, and would call these by the names
        // they have in the Recycle Bin: the app's own has what is for there.
        let menu = if self.in_trash() {
            Err(io::ErrorKind::Unsupported.into())
        } else {
            context_menu::show(&request)
        };
        match menu {
            Ok(outcome) => {
                self.menu_build = Some(outcome.build);
                match outcome.choice {
                    Choice::Nothing => {}
                    Choice::Rename => self.start_rename(ctx),
                    Choice::Copy => self.put_on_clipboard(Effect::Copy),
                    Choice::Cut => self.put_on_clipboard(Effect::Move),
                    Choice::Paste => self.paste(),
                    Choice::Refresh => self.pane.refresh.now(now),
                    // The shell did it (delete, new, send to...): a folder
                    // that is not watched shows the result too.
                    Choice::Ran(_) => {
                        let mut changes = Folders::default();
                        if ask.items {
                            changes.add_all(&self.selected_paths());
                        } else {
                            changes.add(self.pane.folder.path());
                        }
                        self.changed_by_user(&changes, self.pane.id, now);
                        // "Pin to Quick access" and the like show in the
                        // nav pane at once.
                        self.places.refresh();
                    }
                    Choice::WhoUses => self.who_uses(ctx, self.selected_paths()),
                    Choice::OpenInNewTab => self.open_in_new_tabs(ctx),
                    Choice::ToOtherPane { moving } => self.send_to_other_pane(moving),
                }
            }
            // No system menu here (Linux, a trash): the app draws its own.
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                let pinned = self.pin_state(&self.pin_targets(ask.items));
                let real_folder = !self.in_archive() && !self.pane.folder.is_results();
                // A root window starts no programs (fs-engine refuses them).
                let root = crowbar_fs_engine::is_root();
                let desktop = cfg!(not(windows));
                let open_with = if ask.items && !self.in_archive() && !root && desktop {
                    self.look_up_apps(ctx);
                    OpenWith::Loading
                } else {
                    OpenWith::None
                };
                if !ask.items && desktop {
                    self.look_up_templates(ctx);
                }
                self.app_menu = Some(AppMenu {
                    extended: ask.extended,
                    can_paste: request.can_paste,
                    new_tab: request.new_tab,
                    other_pane: request.other_pane,
                    pinned,
                    terminal: !root
                        && !self.in_archive()
                        && (!ask.items || self.first_selected_dir().is_some()),
                    compress: ask.items && real_folder,
                    archives: ask.items && real_folder && !self.selected_archives(64).is_empty(),
                    who_uses: ask.items && !self.in_archive(),
                    open_with,
                    trash: self.in_trash(),
                    put_back: self.trash_shown(),
                    ..AppMenu::new(ask.point, ask.items)
                });
                ctx.request_repaint();
            }
            Err(e) => self.message = Some(format!("Cannot show the menu: {e}")),
        }
    }

    /// Draws the app's own right-click menu, if open, and carries out what
    /// was picked.
    pub(super) fn show_app_menu(&mut self, ctx: &egui::Context) -> Option<NavCommand> {
        let found = self.apps_found.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(apps) = found {
            self.apps_found = None;
            if let Some(menu) = &mut self.app_menu {
                let names = apps.iter().map(|a| (a.name.clone(), a.default)).collect();
                menu.open_with = OpenWith::Ready(names);
            }
            self.menu_apps = apps;
        }
        let found = self.templates_found.as_ref();
        if let Some(files) = found.and_then(|rx| rx.try_recv().ok()) {
            self.templates_found = None;
            if let Some(menu) = &mut self.app_menu {
                let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned());
                menu.templates = files.iter().filter_map(name).collect();
            }
            self.menu_templates = files;
        }
        let can_paste = clipboard::has_files();
        let menu = self.app_menu.as_mut()?;
        // The clipboard check may finish after the menu opened.
        menu.can_paste = can_paste;
        let pick = match crate::ui::context_menu::show(ctx, menu) {
            Shown::Open => return None,
            Shown::Closed => {
                self.app_menu = None;
                return None;
            }
            Shown::Picked(pick) => pick,
        };
        let items = menu.items;
        self.app_menu = None;
        self.message = None;
        match pick {
            Pick::Open => return self.open_selection(),
            Pick::OpenInNewTab => self.open_in_new_tabs(ctx),
            Pick::Cut => self.put_on_clipboard(Effect::Move),
            Pick::Copy => self.put_on_clipboard(Effect::Copy),
            Pick::Paste => self.paste(),
            Pick::CopyPath if items => self.copy_paths(ctx),
            Pick::CopyPath => self.copy_folder_path(ctx),
            Pick::Rename => self.start_rename(ctx),
            Pick::Delete => self.delete(true),
            Pick::DeleteForever => self.delete(false),
            Pick::PutBack => self.put_back(),
            Pick::EmptyTrash => self.ask_empty_trash(None),
            Pick::ToOtherPane { moving } => self.send_to_other_pane(moving),
            Pick::NewFolder => self.new_folder(),
            Pick::NewFile(i) => {
                if let Some((_, name)) = NEW_FILES.get(i) {
                    self.new_file(name.into(), None);
                }
            }
            Pick::FromTemplate(i) => {
                let template = self.menu_templates.get(i).cloned();
                let name = template.as_ref().and_then(|t| t.file_name());
                if let Some(name) = name.map(ToOwned::to_owned) {
                    self.new_file(name, template);
                }
            }
            Pick::Refresh => self.pane.refresh.now(Instant::now()),
            Pick::Pin => self.pin(items, true),
            Pick::Unpin => self.pin(items, false),
            Pick::OpenWith(i) => self.open_with(i),
            Pick::Terminal => self.open_terminal(items),
            Pick::Compress => self.compress(),
            Pick::ExtractHere => self.extract_selected(Purpose::Here),
            Pick::ExtractToFolder => self.extract_selected(Purpose::All),
            Pick::WhoUses => self.who_uses(ctx, self.selected_paths()),
            Pick::Properties => self.open_properties(ctx, items),
        }
        None
    }

    /// Looks up, on a thread, the programs that open the selection, for the
    /// menu's "Open with".
    fn look_up_apps(&mut self, ctx: &egui::Context) {
        let items = self.selected_paths();
        let (send, found) = crossbeam_channel::bounded(1);
        let repaint = ctx.clone();
        let started = std::thread::Builder::new()
            .name("crowbar-apps".into())
            .spawn(move || {
                let _ = send.send(crowbar_fs_engine::apps::apps_for(&items));
                repaint.request_repaint();
            });
        self.menu_apps.clear();
        self.apps_found = started.is_ok().then_some(found);
    }

    /// Looks up, on a thread, the user's templates for the menu's "New file".
    fn look_up_templates(&mut self, ctx: &egui::Context) {
        let (send, found) = crossbeam_channel::bounded(1);
        let repaint = ctx.clone();
        let started = std::thread::Builder::new()
            .name("crowbar-templates".into())
            .spawn(move || {
                let _ = send.send(crowbar_fs_engine::templates::list());
                repaint.request_repaint();
            });
        self.menu_templates.clear();
        self.templates_found = started.is_ok().then_some(found);
    }

    /// "Open with": the selection in the program at `index` in the list.
    fn open_with(&mut self, index: usize) {
        let Some(app) = self.menu_apps.get(index).cloned() else {
            return;
        };
        let items = self.selected_paths();
        if items.len() > MAX_OPEN {
            self.message = Some(format!(
                "{} items selected: select at most {MAX_OPEN} to open them at once",
                items.len()
            ));
            return;
        }
        if !items.is_empty() {
            self.submit(Op::OpenWith { app, items });
        }
    }

    /// The first selected real folder: not an archive, which
    /// `selected_folders` also counts because it opens like one.
    fn first_selected_dir(&self) -> Option<PathBuf> {
        if self.in_archive() {
            return None;
        }
        self.pane
            .selection
            .flats()
            .filter_map(|flat| self.pane.folder.get(flat))
            .find(|entry| entry.is_dir)
            .map(|entry| self.pane.folder.path().join(&entry.name))
    }

    /// The terminal in the first selected folder, or in the folder shown.
    fn open_terminal(&mut self, items: bool) {
        let folder = if items {
            self.first_selected_dir()
        } else {
            (!self.pane.folder.is_results()).then(|| self.pane.folder.path().to_path_buf())
        };
        if let Some(folder) = folder {
            self.submit(Op::Terminal { folder });
        }
    }

    /// The selection packed into a new ZIP in this folder.
    fn compress(&mut self) {
        if self.read_only("Compress") || self.needs_folder("Compress") {
            return;
        }
        let sources = self.selected_paths();
        let what = match sources.as_slice() {
            [] => return,
            // Display only.
            [one] => one
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            many => format!("{} items", crate::format::thousands(many.len() as u64)),
        };
        let folder = self.pane.folder.path().to_path_buf();
        let starter = self.starter();
        self.extractions
            .start(Purpose::Compress, folder, sources, what, starter);
    }

    /// Each selected archive unpacked here, or into a new folder beside it.
    fn extract_selected(&mut self, purpose: Purpose) {
        for archive in self.selected_archives(64) {
            // Display only.
            let what = archive
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let starter = self.starter();
            self.extractions
                .start(purpose, archive, Vec::new(), what, starter);
        }
    }

    /// Alt+Enter, the command bar's Properties: the shell's on Windows.
    fn properties(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        {
            let _ = ctx;
            self.shell_verb("properties", "Properties");
        }
        #[cfg(not(windows))]
        {
            let items = self.pane.selection.count() > 0;
            self.open_properties(ctx, items);
        }
    }

    /// Whether the app's Properties window has the keys.
    pub(super) fn properties_open(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.properties.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Only Linux has the app's own menu and window (Windows shows its own).
    #[cfg(not(target_os = "linux"))]
    fn open_properties(&mut self, _ctx: &egui::Context, _items: bool) {
        self.message = Some("Properties: not on this system".to_owned());
    }

    /// The app's Properties window for the selection, or for the folder.
    #[cfg(target_os = "linux")]
    fn open_properties(&mut self, ctx: &egui::Context, items: bool) {
        if self.in_archive() {
            self.message = Some("Properties: not for items inside an archive".to_owned());
            return;
        }
        let paths = if items {
            self.selected_paths()
        } else if self.pane.folder.is_results() {
            Vec::new()
        } else {
            vec![self.pane.folder.path().to_path_buf()]
        };
        if !paths.is_empty() {
            // Not the folder shown (it would vanish under the list), nor in
            // the trash, whose records name the items.
            let can_rename = items && !self.in_trash();
            self.properties = Some(crate::properties::Properties::open(paths, can_rename, ctx));
        }
    }

    /// Draws the Properties window, and does what it asks.
    #[cfg(target_os = "linux")]
    pub(super) fn show_properties(&mut self, ctx: &egui::Context) {
        use crate::ui::properties::Answer;
        let Some(props) = &mut self.properties else {
            return;
        };
        let written = props.poll();
        let rename = written.then(|| props.rename()).flatten();
        if written {
            self.properties = None;
            if let Some((item, new_name)) = rename {
                let op = self.submit(Op::Rename { item, new_name });
                self.want_select(op, false);
                self.want_keeps_filter();
            }
            return;
        }
        let px = crate::icons::Size::for_px(48.0 * ctx.pixels_per_point());
        let icon = props
            .item()
            .and_then(|item| self.icons.of_item(item, props.is_dir, px));
        match crate::ui::properties::show(ctx, props, icon) {
            Some(Answer::Ok) => props.apply(),
            Some(Answer::Cancel) if props.applying() => props.stop(),
            Some(Answer::Cancel) => self.properties = None,
            None => {}
        }
    }

    /// The folders a menu's pin item is for: the selected folders, or the
    /// shown folder on the background menu. Not inside an archive.
    fn pin_targets(&self, items: bool) -> Vec<PathBuf> {
        if self.in_archive() {
            return Vec::new();
        }
        if !items {
            if self.pane.folder.is_results() {
                return Vec::new();
            }
            return vec![self.pane.folder.path().to_path_buf()];
        }
        let folder = self.pane.folder.path();
        self.pane
            .selection
            .flats()
            .filter_map(|flat| self.pane.folder.get(flat))
            .filter(|entry| entry.is_dir)
            .take(MAX_PINS)
            .map(|entry| folder.join(&entry.name))
            .collect()
    }

    /// None with no folders; true when all of them are pinned already.
    fn pin_state(&mut self, folders: &[PathBuf]) -> Option<bool> {
        if folders.is_empty() {
            return None;
        }
        let places = self.places.get();
        let is_pinned = |path: &PathBuf| {
            places
                .quick
                .iter()
                .any(|place| place.pinned && same_path(&place.path, path))
        };
        Some(folders.iter().all(is_pinned))
    }

    /// Pins (or unpins) the menu's folders to Quick access, on the places
    /// thread; [`Self::pinned`] tells how it went.
    fn pin(&mut self, items: bool, on: bool) {
        let folders = self.pin_targets(items);
        if !folders.is_empty() {
            self.places.pin(folders, on);
        }
    }

    /// A pin or unpin finished: says so in the status bar.
    pub(super) fn pinned(&mut self) {
        let Some(outcome) = self.places.take_pinned() else {
            return;
        };
        if let Some(e) = outcome.error {
            let what = if outcome.on { "Pin to" } else { "Unpin from" };
            self.message = Some(format!("{what} Quick access: {e}"));
        }
        let note = match (outcome.on, outcome.done) {
            (_, 0) => return,
            (true, 1) => "Pinned to Quick access".to_owned(),
            (true, n) => format!("Pinned {n} folders to Quick access"),
            (false, 1) => "Unpinned from Quick access".to_owned(),
            (false, n) => format!("Unpinned {n} folders from Quick access"),
        };
        self.notice = Some(Notice::new(note, Instant::now()));
    }

    /// The shown folder's path, unquoted, on the clipboard.
    fn copy_folder_path(&mut self, ctx: &egui::Context) {
        if self.pane.folder.is_results() {
            return;
        }
        ctx.copy_text(plain_path(self.pane.folder.path()).display().to_string());
        self.notice = Some(Notice::new("Copied the path".to_owned(), Instant::now()));
    }

    /// A drag started on a row: an unselected row becomes the selection,
    /// then the selection is dragged.
    pub(super) fn row_drag(&mut self, ctx: &egui::Context, row: usize) {
        if self.read_only("Dragging out") || self.refuse_in_bin("Dragging out") {
            return;
        }
        let flat = self.pane.folder.flat(row);
        if !self.pane.selection.contains(flat) {
            self.pane
                .selection
                .move_to(&self.pane.folder, row, Mods::default());
            self.pane.type_ahead.reset();
        }
        self.drag = Some(DragAsk { wait: 1 });
        ctx.request_repaint();
    }

    /// Runs an asked-for drag (from `logic`). The drop target does the work.
    pub(super) fn drag_out(&mut self, ctx: &egui::Context) {
        let Some(mut ask) = self.drag.take() else {
            return;
        };
        if ask.wait > 0 {
            ask.wait -= 1;
            self.drag = Some(ask);
            ctx.request_repaint();
            return;
        }
        self.start_drag(ctx);
    }

    #[cfg(not(target_os = "linux"))]
    fn start_drag(&mut self, ctx: &egui::Context) {
        // Let go already (a quick flick): nothing to drag.
        if !dragdrop::left_button_down() {
            return;
        }
        let (folder, names) = self.shell_items();
        if names.is_empty() {
            return;
        }
        // The drag runs inside this frame, like a menu.
        self.times.skip_frame();
        self.message = None;
        if let Err(e) = dragdrop::drag_out(self.hwnd, &folder, &names) {
            self.message = Some(format!("Cannot drag: {e}"));
        }
        // The drag took the button's release: egui still thinks it is down.
        self.release_left = true;
        ctx.request_repaint();
    }

    /// Carries out drops onto the window (sent by the drop target).
    pub(super) fn poll_drops(&mut self) {
        while let Ok(dropped) = self.drops.try_recv() {
            self.take_drop(dropped);
        }
    }

    pub(super) fn take_drop(&mut self, dropped: dragdrop::Dropped) {
        let here = same_path(&dropped.into, self.pane.folder.path());
        self.copy_or_submit(dropped.op, here, None, false);
    }

    /// Tells the drop target where things are, as drawn this frame.
    /// Starts the frame's zone: no pane drawn yet; a drop on none goes into
    /// the focused pane's folder.
    pub(super) fn begin_zone(&self, scale: f32) {
        let Ok(mut zone) = self.zone.lock() else {
            return;
        };
        let zone: &mut Zone = zone.drawing();
        if zone.folder != self.pane.folder.path() {
            zone.folder = self.pane.folder.path().to_path_buf();
        }
        zone.scale = scale;
        zone.panes.clear();
        zone.rows.clear();
    }

    /// Adds the pane just drawn in `area` (and its folder rows) to the zone.
    pub(super) fn update_zone(&self, area: egui::Rect, folder_rows: &[(usize, egui::Rect)]) {
        let Ok(mut zone) = self.zone.lock() else {
            return;
        };
        let zone: &mut Zone = zone.drawing();
        let id = self.pane.id;
        zone.panes
            .push((id, area, self.pane.folder.path().to_path_buf()));
        for &(flat, rect) in folder_rows {
            if let Some(entry) = self.pane.folder.get(flat) {
                zone.rows.push(ZoneRow {
                    pane: id,
                    flat,
                    rect,
                    path: self.pane.folder.path().join(&entry.name),
                });
            }
        }
    }

    /// The folder row a drag over the window would drop into.
    pub(super) fn drop_on(&self) -> Option<usize> {
        let id = self.pane.id;
        self.zone
            .lock()
            .ok()
            .and_then(|zone| zone.hover)
            .filter(|&(pane, _)| pane == id)
            .map(|(_, flat)| flat)
    }

    /// Double-click: a folder opens in place, a file with its program.
    pub(super) fn activate(&mut self, flat: usize) -> Option<NavCommand> {
        let entry = self.pane.folder.get(flat)?;
        let path = self.pane.folder.path().join(&entry.name);
        // An archive opens as a folder (not one inside another archive:
        // that one is extracted and opened with its program).
        let is_archive = archive::kind_of(&entry.name).is_some() && !self.in_archive();
        if entry.is_dir || is_archive {
            return Some(NavCommand::Go(path));
        }
        if self.in_archive() {
            self.extract(Purpose::Open, vec![path]);
            return None;
        }
        if !self.refuse_in_bin("Open") {
            self.submit(Op::Open { item: path });
        }
        None
    }

    /// Enter: opens the selected files; with no file selected, goes into the
    /// focused folder.
    fn open_selection(&mut self) -> Option<NavCommand> {
        let files: Vec<PathBuf> = self
            .pane
            .selection
            .flats()
            .filter_map(|flat| self.pane.folder.get(flat))
            .filter(|entry| !entry.is_dir)
            .map(|entry| self.pane.folder.path().join(&entry.name))
            .collect();
        if files.is_empty() {
            let focus = self.pane.selection.focus();
            let flat = focus.filter(|&flat| self.pane.selection.contains(flat))?;
            return self.activate(flat);
        }
        if files.len() > MAX_OPEN {
            self.message = Some(format!(
                "{} files selected: select at most {MAX_OPEN} to open them at once",
                files.len()
            ));
            return None;
        }
        if self.in_archive() {
            self.extract(Purpose::Open, files);
            return None;
        }
        if self.refuse_in_bin("Open") {
            return None;
        }
        for item in files {
            self.submit(Op::Open { item });
        }
        None
    }

    /// The batch rename window for the selection, in the order shown.
    pub(super) fn batch_rename(&mut self, ctx: &egui::Context) {
        if self.read_only("Rename") || self.refuse_in_trash("Rename") {
            return;
        }
        let mut flats: Vec<usize> = self.pane.selection.flats().collect();
        flats.sort_by_key(|&flat| self.pane.folder.row_of(flat));
        let items: Vec<crowbar_fs_engine::rename::Item> = flats
            .into_iter()
            .filter_map(|flat| self.pane.folder.get(flat))
            .map(|entry| crowbar_fs_engine::rename::Item {
                path: self.pane.folder.path().join(&entry.name),
                is_dir: entry.is_dir,
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.pane.rename = None;
        match crate::batch_rename::BatchRename::open(items, ctx) {
            Ok(batch) => self.batch_rename = Some(batch),
            Err(e) => self.message = Some(format!("Cannot rename: {e}")),
        }
    }

    /// Opens the "Who's using it?" window for `paths`.
    pub(super) fn who_uses(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        if self.read_only("Who's using it") {
            return;
        }
        if !paths.is_empty() {
            self.locks = Some(crate::locks::Locks::open(paths, ctx));
        }
    }

    /// Shift+F5 (or Shift+F6, `moving`): the selection into the other
    /// pane's folder, through the copy queue like a paste.
    pub(super) fn send_to_other_pane(&mut self, moving: bool) {
        let what = if moving {
            "Move to other pane"
        } else {
            "Copy to other pane"
        };
        if moving && self.refuse_in_trash(what) || self.refuse_in_bin(what) {
            return;
        }
        let Some(dest) = self.other_pane_folder() else {
            self.message = Some(format!("{what}: split the view first (F3)"));
            return;
        };
        let dest = match dest {
            Ok(dest) => dest,
            Err(why) => {
                self.message = Some(format!("{what}: {why}"));
                return;
            }
        };
        if self.in_archive() {
            self.message = Some(format!(
                "{what}: copy from an archive with Ctrl+C, then paste in the other pane"
            ));
            return;
        }
        let sources: Vec<PathBuf> = self
            .selected_paths()
            .into_iter()
            .filter(|p| !p.parent().is_some_and(|parent| same_path(parent, &dest)))
            .collect();
        if sources.is_empty() {
            self.message = Some(if self.pane.selection.count() == 0 {
                format!("{what}: select what to send first")
            } else {
                format!("{what}: it is in that folder already")
            });
            return;
        }
        self.message = None;
        let op = if moving {
            Op::Move { sources, dest }
        } else {
            Op::Copy { sources, dest }
        };
        self.copy_or_submit(op, false, None, false);
    }

    /// The other pane's folder, if the view is split (none if not); an
    /// error says why nothing can go there.
    fn other_pane_folder(&self) -> Option<Result<PathBuf, &'static str>> {
        let tab = self.tab();
        if !tab.split() {
            return None;
        }
        let other = tab.panes.get(1 - tab.focus.min(1))?.as_ref()?;
        let folder = other.folder.path();
        Some(if other.folder.is_results() {
            Err("the other pane shows search results; open a folder there first")
        } else if crowbar_fs_engine::archive::is_inside(folder) {
            Err("the other pane is inside an archive, which is read-only")
        } else if bin_of(folder).is_some() {
            Err("the other pane shows deleted items; press Del to put items there")
        } else if same_path(folder, self.pane.folder.path()) {
            Err("both panes show the same folder")
        } else {
            Ok(folder.to_path_buf())
        })
    }

    /// The selected items' full paths.
    pub(super) fn selected_paths(&self) -> Vec<PathBuf> {
        self.pane
            .selection
            .flats()
            .filter_map(|flat| self.pane.folder.get(flat))
            .map(|entry| self.pane.folder.path().join(&entry.name))
            .collect()
    }

    /// Del: to the Recycle Bin. Shift+Del: permanently, after a question
    /// (the shell's on Windows, the app's elsewhere and in the trash).
    fn delete(&mut self, recycle: bool) {
        if self.read_only("Delete") {
            return;
        }
        let items = self.selected_paths();
        self.delete_these(items, recycle);
    }

    /// Deletes `items`, after a question if nothing would bring them back;
    /// the operation, if one started.
    pub(super) fn delete_these(&mut self, items: Vec<PathBuf>, recycle: bool) -> Option<OpId> {
        if items.is_empty() {
            return None;
        }
        if let Some(question) = question_first(&items, recycle, cfg!(windows)) {
            self.trash_question = Some(question(items));
            return None;
        }
        Some(self.submit(Op::Delete { items, recycle }))
    }

    /// F2: edit the focused item's name in place.
    /// F2 with one item: its name in place; with more: the batch rename
    /// window.
    fn start_rename(&mut self, ctx: &egui::Context) {
        if self.read_only("Rename") || self.refuse_in_trash("Rename") {
            return;
        }
        if self.pane.selection.count() > 1 {
            self.batch_rename(ctx);
            return;
        }
        let focus = self.pane.selection.focus();
        let Some(flat) = focus.filter(|&flat| self.pane.selection.contains(flat)) else {
            return;
        };
        self.begin_rename(flat);
    }

    fn begin_rename(&mut self, flat: usize) {
        let Some(entry) = self.pane.folder.get(flat) else {
            return;
        };
        // In search results the field edits the file name, not the full path.
        match Rename::new(flat, leaf(&entry.name), entry.is_dir) {
            Some(mut rename) => {
                rename.key = entry.name.clone();
                self.pane.rename = Some(rename);
                self.pane.scroll = Scroll::Row(self.pane.folder.row_of(flat));
            }
            None => {
                self.message =
                    Some("This name is not valid Unicode, so it can't be edited here".into());
            }
        }
    }

    /// The rename field closed: rename, or reopen it if the name is not allowed.
    pub(super) fn end_rename(&mut self, end: RenameEnd) {
        let Some(mut rename) = self.pane.rename.take() else {
            return;
        };
        let RenameEnd::Commit(text) = end else {
            return;
        };
        match validate(&text, &rename.original) {
            Ok(None) => {}
            Ok(Some(new_name)) => {
                // The full path: the key is a full path in search results.
                let item = self.pane.folder.path().join(&rename.key);
                let op = self.submit(Op::Rename { item, new_name });
                self.want_select(op, false);
                self.want_keeps_filter();
            }
            Err(why) => {
                self.message = Some(why);
                rename.refocus();
                self.pane.rename = Some(rename);
            }
        }
    }

    /// Ctrl+Shift+N: "New folder" (numbered if taken), then rename it.
    fn new_folder(&mut self) {
        if self.read_only("New folder") || self.refuse_in_trash("New folder") {
            return;
        }
        if self.needs_folder("New folder") {
            return;
        }
        let parent = self.pane.folder.path().to_path_buf();
        let op = self.submit(Op::NewFolder {
            parent,
            name: "New folder".into(),
        });
        self.want_select(op, true);
    }

    /// "New file": `name` (numbered if taken), empty or as `template` is,
    /// then rename it.
    fn new_file(&mut self, name: OsString, template: Option<PathBuf>) {
        if self.read_only("New file")
            || self.refuse_in_trash("New file")
            || self.needs_folder("New file")
        {
            return;
        }
        let op = self.submit(Op::NewFile {
            parent: self.pane.folder.path().to_path_buf(),
            name,
            template,
        });
        self.want_select(op, true);
    }

    /// Ctrl+C / Ctrl+X: the selection onto the clipboard, as Explorer puts it.
    fn put_on_clipboard(&mut self, effect: Effect) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        // From an archive: extracted first, then on the clipboard.
        if self.in_archive() {
            if effect == Effect::Move {
                self.read_only("Cut");
            } else {
                self.extract(Purpose::Copy, paths);
            }
            return;
        }
        if effect == Effect::Move && self.refuse_in_trash("Cut") || self.refuse_in_bin("Copy") {
            return;
        }
        self.message = None;
        match clipboard::put_files(self.hwnd, &paths, effect) {
            Ok(sequence) => {
                self.pane.cut = (effect == Effect::Move).then(|| CutMarks {
                    items: self.pane.selection.clone(),
                    sequence,
                });
            }
            Err(e) => self.message = Some(format!("Cannot use the clipboard: {e}")),
        }
    }

    /// Ctrl+V: copies or moves the clipboard's files into this folder.
    fn paste(&mut self) {
        if self.read_only("Paste") || self.refuse_in_trash("Paste") {
            return;
        }
        if self.needs_folder("Paste") {
            return;
        }
        let dest = self.pane.folder.path().to_path_buf();
        #[cfg(windows)]
        match clipboard::files(self.hwnd) {
            Ok(files) => self.paste_files(files, dest, self.pane.id),
            Err(e) => self.message = Some(format!("Cannot use the clipboard: {e}")),
        }
        // The desktop's clipboard is read off the UI thread: the paste
        // goes on in `poll_paste` once it is.
        #[cfg(not(windows))]
        {
            self.paste_wait = Some((clipboard::files_later(self.hwnd), dest, self.pane.id));
        }
    }

    /// A paste whose clipboard read has come back: carries it out.
    pub(super) fn poll_paste(&mut self) {
        let Some((answer, ..)) = &self.paste_wait else {
            return;
        };
        let files = match answer.try_recv() {
            Ok(files) => files,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => None,
        };
        if let Some((_, dest, pane)) = self.paste_wait.take() {
            self.paste_files(files, dest, pane);
        }
    }

    /// Copies or moves `files` (from the clipboard) into `dest`, selecting
    /// them in `pane` if it still shows `dest`.
    fn paste_files(&mut self, files: Option<Files>, dest: PathBuf, pane: u64) {
        let Some(files) = files else {
            return;
        };
        let sequence = clipboard::sequence();
        let Some(op) = paste_op(files, &dest) else {
            return;
        };
        let cut = matches!(op, Op::Move { .. }).then_some(sequence);
        // Closed since: pasted all the same.
        let pane = if self.is_open(pane) {
            pane
        } else {
            self.pane.id
        };
        self.on_pane(pane, |app| {
            let select = same_path(&dest, app.pane.folder.path());
            app.copy_or_submit(op, select, cut, false);
        });
    }

    /// Copies and moves go to the copy queue; anything else (or everything,
    /// if the queue could not start) to Windows' own operations.
    /// `select`: select what it makes once done (this folder only).
    /// `redo`: it does an undone step again.
    fn copy_or_submit(&mut self, op: Op, select: bool, clipboard: Option<u32>, redo: bool) {
        let changes = Folders::of(&op);
        let origin = |plan| {
            if redo {
                Origin::Redo(plan)
            } else {
                Origin::New(plan)
            }
        };
        let job = match (&self.copy_queue, op) {
            (Some(queue), Op::Copy { sources, dest }) => {
                let id = queue.add(CopyKind::Copy, sources, dest.clone());
                self.history
                    .track(Track::Job(id), origin(Plan::job(false, &dest)));
                Some((id, dest))
            }
            (Some(queue), Op::Move { sources, dest }) => {
                let id = queue.add(CopyKind::Move, sources, dest.clone());
                self.history
                    .track(Track::Job(id), origin(Plan::job(true, &dest)));
                Some((id, dest))
            }
            (_, op) => {
                let moving = matches!(op, Op::Move { .. });
                let plan = Plan::of(&op).map(origin);
                let id = self.submit_as(op, plan);
                if select {
                    self.want_select(id, false);
                }
                if let Some(sequence) = clipboard.filter(|_| moving) {
                    self.paste_move = Some((id, sequence));
                }
                None
            }
        };
        if let Some((id, dest)) = job {
            self.message = None;
            // The folded queue line shows it; Show queue opens the list.
            let here = select && !self.pane.folder.is_results();
            let select_in = here.then(|| (dest, self.pane.selection.stamp()));
            self.watch_job(id, changes, select_in, clipboard);
        }
    }

    /// Hears of the end of queue job `id` ([`Self::poll_queue`]), started
    /// in the pane with the keys.
    fn watch_job(
        &mut self,
        id: JobId,
        changes: Folders,
        select_in: Option<(PathBuf, Stamp)>,
        clipboard: Option<u32>,
    ) {
        if let Some(job) = self.copy_queue.as_ref().and_then(|q| q.watch(id)) {
            self.queue_watch.push(QueueWatch {
                job,
                pane: self.pane.id,
                changes,
                select_in,
                clipboard,
            });
        }
    }

    /// Notices queue jobs that ended: refreshes, selects what a paste made,
    /// empties the clipboard after a move. Wakes up while one runs.
    pub(super) fn poll_queue(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(queue) = &self.copy_queue else {
            return;
        };
        let running = queue.busy();
        if self.queue_watch.is_empty() && !running {
            return;
        }
        let watch = std::mem::take(&mut self.queue_watch);
        for w in watch {
            // Also of a job dismissed since the last look.
            match w.job.outcome() {
                None => self.queue_watch.push(w),
                Some(outcome) => self.queue_ended(outcome, w, now),
            }
        }
        if running || !self.queue_watch.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }

    /// Something the user started in `pane` is done, and changed `folders`:
    /// every pane on one of them shows it soon, however busy it is (in a
    /// hidden tab, when it is shown).
    pub(super) fn changed_by_user(&mut self, folders: &Folders, pane: u64, now: Instant) {
        if folders.all.is_empty() {
            return;
        }
        let split = self.tab().panes.iter().flatten();
        let shown: Vec<u64> = split.chain([&self.pane]).map(|p| p.id).collect();
        for p in self.panes_mut() {
            if p.shows_change(folders, p.id == pane, shown.contains(&p.id)) {
                p.refresh.changed_by_user(now);
            }
        }
        // What is told of it later, under another name of the folder.
        self.skip_rests();
    }

    /// The next change in the panes on screen shows without a rest.
    pub(super) fn skip_rests(&mut self) {
        let others = self.tabs[self.active].panes.iter_mut().flatten();
        for pane in others.chain([&mut self.pane]) {
            pane.refresh.skip_rest();
        }
    }

    fn queue_ended(&mut self, outcome: CopyOutcome, watch: QueueWatch, now: Instant) {
        self.changed_by_user(&watch.changes, watch.pane, now);
        let clean = outcome.phase == CopyPhase::Done && outcome.problem_count == 0;
        let select = watch.select_in.map(|(folder, unless_touched)| {
            // An undo may put items back in several folders.
            let names: Vec<OsString> = outcome
                .made
                .iter()
                .filter(|(_, p)| p.parent().is_some_and(|dir| same_path(dir, &folder)))
                .filter_map(|(_, p)| p.file_name().map(OsString::from))
                .collect();
            (folder, unless_touched, names)
        });
        let track = Track::Job(watch.job.id());
        for (from, to) in outcome.made {
            self.history.made(track, Some(from), to);
        }
        let ended = match outcome.phase {
            _ if clean => Ended::Done,
            CopyPhase::Cancelled => Ended::Cancelled,
            _ => Ended::Failed,
        };
        if let Some(note) = self.history.finished(track, ended) {
            self.notice = Some(Notice::new(note, now));
        }
        if let Some(sequence) = watch.clipboard {
            if clean {
                clipboard::clear_if_unchanged(self.hwnd, sequence);
            }
        }
        if let Some((folder, unless_touched, names)) = select {
            let want = WantSelect {
                // Matches no operation of `self.ops`: ids start at 1.
                op: 0,
                folder,
                names,
                rename: false,
                keep_filter: false,
                until: Some(now + SELECT_WAIT),
                unless_touched,
            };
            self.on_pane(watch.pane, |app| {
                let shown = same_path(&want.folder, app.pane.folder.path())
                    && !app.pane.folder.is_results();
                if shown && !want.names.is_empty() {
                    app.pane.want = Some(want);
                    app.try_select(now);
                }
            });
        }
    }

    /// Carries out a click in the queue's panel.
    pub(super) fn queue_ask(&mut self, ctx: &egui::Context, ask: QueueAsk, jobs: &[JobView]) {
        let Some(queue) = &self.copy_queue else {
            return;
        };
        match ask {
            QueueAsk::Pause(id) => queue.set_paused(id, true),
            QueueAsk::Resume(id) => queue.set_paused(id, false),
            QueueAsk::Cancel(id) => queue.cancel(id),
            QueueAsk::Dismiss(id) => queue.dismiss(id),
            QueueAsk::ClearEnded => queue.clear_ended(),
            QueueAsk::Verify(on) => queue.set_verify(on),
            QueueAsk::Hide => self.queue_open = false,
            QueueAsk::Show => self.queue_open = true,
            QueueAsk::WhoUses(id) => {
                let paths: Vec<PathBuf> = jobs
                    .iter()
                    .filter(|j| j.id == id)
                    .flat_map(|j| j.problems.iter().filter(|p| p.in_use))
                    .map(|p| p.path.clone())
                    .collect();
                self.who_uses(ctx, paths);
            }
            QueueAsk::Retry(id) => {
                let Some(job) = jobs.iter().find(|j| j.id == id) else {
                    return;
                };
                let (sources, dest) = (queue.failed_sources(id), job.dest.clone());
                let op = match job.kind {
                    CopyKind::Copy => Op::Copy { sources, dest },
                    CopyKind::Move => Op::Move { sources, dest },
                };
                // Windows' own copy can ask for administrator rights;
                // elsewhere the queue copies what failed again.
                if !cfg!(windows) {
                    if let Some(new) = queue.retry(id) {
                        let plan = Plan::job(job.kind == CopyKind::Move, &job.dest);
                        self.history.track(Track::Job(new), Origin::New(plan));
                        self.watch_job(new, Folders::of(&op), None, None);
                    }
                    return;
                }
                queue.dismiss(id);
                self.submit(op);
            }
        }
    }

    /// Runs `op`; once done, it can be undone (if it can be at all).
    fn submit(&mut self, op: Op) -> OpId {
        let origin = Plan::of(&op).map(Origin::New);
        self.submit_as(op, origin)
    }

    /// Runs `op`, recorded in the undo history as `origin` says.
    fn submit_as(&mut self, op: Op, origin: Option<Origin>) -> OpId {
        self.message = None;
        let what = match &origin {
            Some(Origin::Undo(_)) => "Undo",
            Some(Origin::Redo(_)) => "Redo",
            _ => describe(&op),
        };
        let changes = Folders::of(&op);
        let id = self.ops.submit(op);
        self.running.push(Running {
            op: id,
            what,
            pane: self.pane.id,
            changes,
        });
        if let Some(origin) = origin {
            self.history.track(Track::Op(id), origin);
        }
        id
    }

    /// Ctrl+Z: takes the last file operation back (from any tab).
    pub(super) fn undo(&mut self) {
        let Some(action) = self.history.take_undo() else {
            self.notice = Some(Notice::new("Nothing to undo", Instant::now()));
            return;
        };
        let op = action.undo_op();
        self.back_or_again(op, Some(Origin::Undo(action)));
    }

    /// Runs an undo or a redo, and selects what comes back. Moves go to the
    /// copy queue where the engine only renames (off Windows), which fails
    /// between disks.
    fn back_or_again(&mut self, op: Op, origin: Option<Origin>) {
        let changes = Folders::of(&op);
        match (&self.copy_queue, op, origin) {
            (Some(queue), Op::MoveTo { pairs }, Some(origin)) if !cfg!(windows) => {
                let id = queue.add_exact(CopyKind::Move, pairs);
                self.history.track(Track::Job(id), origin);
                self.message = None;
                let here = !self.pane.folder.is_results();
                let shown = || {
                    let folder = self.pane.folder.path().to_path_buf();
                    (folder, self.pane.selection.stamp())
                };
                let select_in = here.then(shown);
                self.watch_job(id, changes, select_in, None);
            }
            (_, op, origin) => {
                let id = self.submit_as(op, origin);
                self.want_select(id, false);
            }
        }
    }

    /// Ctrl+Y: does the last undone operation again.
    pub(super) fn redo(&mut self) {
        let Some(action) = self.history.take_redo() else {
            self.notice = Some(Notice::new("Nothing to redo", Instant::now()));
            return;
        };
        let op = action.redo_op();
        if matches!(op, Op::Copy { .. }) {
            self.copy_or_submit(op, true, None, true);
            return;
        }
        let origin = Plan::of(&op).map(Origin::Redo);
        self.back_or_again(op, origin);
    }

    /// "rename of “a.txt”": what the palette says Ctrl+Z and Ctrl+Y do.
    pub(super) fn undo_names(&self) -> (Option<String>, Option<String>) {
        (
            self.history.next_undo().map(Action::describe),
            self.history.next_redo().map(Action::describe),
        )
    }

    /// "rename": what the Home menu says Ctrl+Z and Ctrl+Y do.
    pub(super) fn history_verbs(&self) -> (Option<&'static str>, Option<&'static str>) {
        (
            self.history.next_undo().map(Action::verb),
            self.history.next_redo().map(Action::verb),
        )
    }

    /// The items waited for were renamed by the user: the quick filter stays.
    fn want_keeps_filter(&mut self) {
        if let Some(want) = &mut self.pane.want {
            want.keep_filter = true;
        }
    }

    fn want_select(&mut self, op: OpId, rename: bool) {
        // Search results re-run instead; what changed may not match any more.
        if self.pane.folder.is_results() {
            return;
        }
        self.pane.want = Some(WantSelect {
            op,
            folder: self.pane.folder.path().to_path_buf(),
            names: Vec::new(),
            rename,
            keep_filter: false,
            until: None,
            unless_touched: self.pane.selection.stamp(),
        });
    }

    /// Reads the operations' events.
    pub(super) fn poll_ops(&mut self, now: Instant) {
        let events: Vec<OpEvent> = self.ops.events().try_iter().collect();
        for event in events {
            match event {
                OpEvent::Started(_) => {}
                OpEvent::AskRun { item, program } => self
                    .launches
                    .push_back(crate::ui::launch::Question { item, program }),
                // Only items directly in the destination are reported.
                OpEvent::Created { id, from, path } => {
                    if let Some(run) = self.running.iter_mut().find(|r| r.op == id) {
                        // Where it went, if the operation did not say.
                        run.changes.add_all([&path]);
                    }
                    if let (Some(want), Some(name)) = (self.want_of(id), path.file_name()) {
                        // An undo may put items back in several folders.
                        let here = path
                            .parent()
                            .is_some_and(|parent| same_path(parent, &want.folder));
                        if here {
                            want.names.push(name.to_owned());
                        }
                    }
                    self.history.made(Track::Op(id), from, path);
                }
                OpEvent::Recycled { id, from, bin } => {
                    self.history.recycled(Track::Op(id), from, bin);
                }
                OpEvent::Finished { id, result } => {
                    let note = self.history.finished(Track::Op(id), Ended::of(&result));
                    self.finished(id, result, now);
                    if let Some(note) = note {
                        self.notice = Some(Notice::new(note, now));
                    }
                }
            }
        }
        // Cut marks go once something else is put on the clipboard.
        if self
            .pane
            .cut
            .as_ref()
            .is_some_and(|cut| cut.sequence != clipboard::sequence())
        {
            self.pane.cut = None;
        }
    }

    fn finished(&mut self, id: OpId, result: io::Result<()>, now: Instant) {
        let ended = self.running.iter().position(|r| r.op == id);
        let ended = ended.map(|at| self.running.remove(at));
        let what = ended.as_ref().map(|r| r.what);
        self.deleted_on_map(id, result.is_ok());
        match result {
            // The user cancelled in a shell dialog: nothing to report.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                self.message = Some(format!("{} failed: {e}", what.unwrap_or("The operation")))
            }
            Ok(()) => {
                if what == Some(EMPTY_TRASH) {
                    self.notice = Some(Notice::new(format!("The {BIN} is empty"), now));
                }
                // Explorer empties the clipboard once cut files are pasted.
                if let Some((op, sequence)) = self.paste_move {
                    if op == id {
                        clipboard::clear_if_unchanged(self.hwnd, sequence);
                    }
                }
            }
        }
        if self.paste_move.is_some_and(|(op, _)| op == id) {
            self.paste_move = None;
        }
        let Some(ended) = ended else {
            return;
        };
        // A folder that is not watched still shows the result.
        self.changed_by_user(&ended.changes, ended.pane, now);
        if let Some(want) = self.want_of(id) {
            want.until = Some(now + SELECT_WAIT);
            self.on_pane(ended.pane, |app| app.try_select(now));
        }
    }

    /// What operation `id` creates, if the pane it was started in still
    /// waits for it.
    fn want_of(&mut self, id: OpId) -> Option<&mut WantSelect> {
        let mut wants = self.panes_mut().filter_map(|p| p.want.as_mut());
        wants.find(|want| want.op == id)
    }

    /// Selects the file picked in "Recent changes", or the items a batch
    /// rename gave new names, once the folder lists them all (or, when the
    /// wait is over, those it lists).
    pub(super) fn select_waiting(&mut self, now: Instant) {
        let Some(after) = &self.pane.select_after else {
            return;
        };
        let (folder, names) = (&after.folder, &after.names);
        let over = now > after.until;
        if self.pane.folder.path() != folder.as_path() || self.pane.folder.is_results() {
            if over {
                self.pane.select_after = None;
            }
            return;
        }
        let touched = after
            .unless_touched
            .is_some_and(|then| !self.pane.selection.untouched_since(then));
        if touched {
            self.pane.select_after = None;
            return;
        }
        // While it is read, the rows are not in their order yet, and the list
        // would scroll to where the items are not going to be.
        let found = Selection::find_names(&self.pane.folder, names);
        if (found.len() < names.len() || !self.pane.folder.is_settled()) && !over {
            return;
        }
        let background = after.unless_touched.is_some();
        self.pane.select_after = None;
        self.uncover(&found);
        let Some(focus) = found
            .iter()
            .copied()
            .min_by_key(|&f| self.pane.folder.row_of(f))
        else {
            return;
        };
        if background {
            self.pane.selection.select_only(found, focus);
        } else {
            self.pane.selection.choose(found, focus);
        }
        self.pane.scroll = Scroll::Row(self.pane.folder.row_of(focus));
        self.pane.type_ahead.reset();
    }

    /// After a batch rename (or its undo): the items under their names now
    /// are selected once listed, when they are in the folder shown. After a
    /// job in the background, only if the user has not changed the selection
    /// `since` it started.
    pub(super) fn select_landed(&mut self, paths: &[PathBuf], since: Option<Stamp>) {
        if self.pane.folder.is_results() {
            return;
        }
        // Or the wait for them may be over before the folder is listed.
        self.pane.refresh.skip_rest();
        let folder = self.pane.folder.path().to_path_buf();
        let names: Vec<OsString> = paths
            .iter()
            .filter(|p| p.parent() == Some(folder.as_path()))
            .filter_map(|p| p.file_name().map(ToOwned::to_owned))
            .collect();
        if !names.is_empty() {
            self.pane.select_after = Some(SelectAfter {
                folder,
                names,
                until: Instant::now() + SELECT_WAIT,
                unless_touched: since,
            });
        }
    }

    /// What is to be selected may take its time from now on: the refresh
    /// that lists it was held back while the pane was hidden.
    pub(super) fn wait_again(&mut self, now: Instant) {
        let until = now + SELECT_WAIT;
        if let Some(after) = &mut self.pane.select_after {
            after.until = after.until.max(until);
        }
        if let Some(ended) = self.pane.want.as_mut().and_then(|w| w.until.as_mut()) {
            *ended = (*ended).max(until);
        }
    }

    /// Selects what the last operation created, once it ended and the list
    /// shows all of it (or the wait is over). Not when the user has selected
    /// something else since it started: a Del would take the wrong files.
    /// (A new folder is still selected, to be named.)
    pub(super) fn try_select(&mut self, now: Instant) {
        let Some(want) = &self.pane.want else {
            return;
        };
        let Some(until) = want.until else {
            return; // still running
        };
        let touched = !want.rename && !self.pane.selection.untouched_since(want.unless_touched);
        if touched || want.names.is_empty() || want.folder != self.pane.folder.path() {
            self.pane.want = None;
            return;
        }
        let mut found = Selection::find_names(&self.pane.folder, &want.names);
        if found.len() < want.names.len() && now < until {
            return; // the next refresh should have the rest
        }
        let (rename, keep_filter) = (want.rename, want.keep_filter);
        self.pane.want = None;
        if keep_filter {
            found.retain(|&flat| self.pane.folder.shows(flat));
        } else {
            self.uncover(&found);
        }
        let folder = &self.pane.folder;
        let Some(focus) = found
            .iter()
            .copied()
            .min_by_key(|&flat| folder.row_of(flat))
        else {
            return;
        };
        self.pane
            .selection
            .select_only(found.iter().copied(), focus);
        self.pane.scroll = Scroll::Row(self.pane.folder.row_of(focus));
        self.pane.type_ahead.reset();
        if rename && found.len() == 1 {
            self.begin_rename(focus);
        }
    }

    /// A refresh replaced the list: carries the cut marks, the rename and
    /// what a selection box started from over.
    pub(super) fn carry_marks(&mut self, new: &crate::folder::FolderModel) {
        if let Some(cut) = &mut self.pane.cut {
            cut.items = cut.items.carry_over(&self.pane.folder, new);
        }
        if let Some(marquee) = &mut self.pane.marquee {
            marquee.base = marquee.base.carry_over(&self.pane.folder, new);
            marquee.base.keep_shown(new);
        }
        if let Some(rename) = &mut self.pane.rename {
            match find_flat(new, &rename.key, rename.flat) {
                Some(flat) => rename.flat = flat,
                // Renamed or deleted by someone else meanwhile.
                None => self.pane.rename = None,
            }
        }
    }

    /// Once per run, after the first listing: load the shell extensions in
    /// the background with one file's menu, one folder's and the background's.
    pub(super) fn warm_up_menu(&mut self) {
        if self.menu_warmed || *self.pane.folder.state() != crate::folder::LoadState::Done {
            return;
        }
        self.menu_warmed = true;
        let first = |dirs: bool| {
            (0..self.pane.folder.count())
                .filter_map(|flat| self.pane.folder.get(flat))
                .find(|entry| entry.is_dir == dirs)
                .map(|entry| entry.name.clone())
        };
        let names = [first(false), first(true)].into_iter().flatten().collect();
        context_menu::warm_up(self.pane.folder.path().to_path_buf(), names);
    }

    /// Navigating away: what belonged to the old folder goes.
    pub(super) fn reset_commands(&mut self) {
        self.menu = None;
        self.drag = None;
        self.pane.rename = None;
        self.pane.marquee = None;
        self.pane.cut = None;
        self.pane.want = None;
        self.message = None;
    }
}

/// The question to ask before deleting `items`, if the app has to. In the
/// trash there is only deleting for good, and the app asks; elsewhere it asks
/// before a permanent delete, unless the shell does (`shell_asks`).
fn question_first(
    items: &[PathBuf],
    recycle: bool,
    shell_asks: bool,
) -> Option<fn(Vec<PathBuf>) -> Question> {
    if items.iter().all(|i| bin_of(i).is_some()) {
        Some(Question::Erase)
    } else if !recycle && !shell_asks {
        Some(Question::Forever)
    } else {
        None
    }
}

/// The mouse pointer, in points.
fn pointer(ctx: &egui::Context) -> egui::Pos2 {
    ctx.input(|i| i.pointer.latest_pos()).unwrap_or_default()
}

/// The operations thread, with its dialogs owned by `hwnd`.
pub(super) fn spawn_ops(ctx: &egui::Context, hwnd: isize) -> io::Result<FileOps> {
    let ctx = ctx.clone();
    let options = crowbar_fs_engine::OpsOptions {
        owner: hwnd,
        quiet: false,
    };
    FileOps::spawn(options, move || ctx.request_repaint())
}

const EMPTY_TRASH: &str = crate::ui::trash::EMPTY;

/// The trash `path` is in, or is: its `files/` folder on Linux, the user's
/// folder in `$Recycle.Bin` on Windows. From the path alone.
pub(crate) fn bin_of(path: &Path) -> Option<&Path> {
    #[cfg(target_os = "linux")]
    {
        crowbar_fs_engine::trash::bin_of(path)
    }
    #[cfg(windows)]
    {
        crowbar_fs_engine::recycle_bin::bin_of(path)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        None
    }
}

fn describe(op: &Op) -> &'static str {
    match op {
        Op::Copy { .. } => "Copy",
        Op::Move { .. } => "Move",
        Op::Delete { .. } => "Delete",
        Op::Rename { .. } => "Rename",
        Op::NewFolder { .. } => "New folder",
        Op::NewFile { .. } => "New file",
        Op::Open { .. } => "Open",
        Op::MoveTo { .. } => "Move",
        Op::Renames { .. } => "Rename",
        Op::Restore { .. } | Op::PutBack { .. } => "Restore",
        Op::EmptyTrash { .. } => EMPTY_TRASH,
        Op::OpenWith { .. } => "Open with",
        Op::Terminal { .. } => "Open terminal",
        Op::Run { .. } => "Open",
    }
}

/// What pasting `files` into `dest` does. Cut items already in `dest` stay
/// where they are (Explorer does the same); copies there get "- Copy" names.
fn paste_op(files: Files, dest: &Path) -> Option<Op> {
    let dest = dest.to_path_buf();
    match files.effect {
        Effect::Copy => Some(Op::Copy {
            sources: files.paths,
            dest,
        }),
        Effect::Move => {
            let sources: Vec<PathBuf> = files
                .paths
                .into_iter()
                .filter(|p| !p.parent().is_some_and(|parent| same_path(parent, &dest)))
                .collect();
            (!sources.is_empty()).then_some(Op::Move { sources, dest })
        }
    }
}

/// egui's own clipboard shortcuts are off (they turn Shift+Del into Cut and
/// ignore a clipboard holding files; see main.rs), so a focused text field
/// gets them from here: Ctrl+C/X/V, Ctrl+Insert, Shift+Del and Shift+Insert
/// become egui's Copy, Cut and Paste events. `paste_text` is read only for a paste.
pub(super) fn text_field_clipboard(
    events: &mut [Event],
    mut paste_text: impl FnMut() -> Option<String>,
) {
    for event in events.iter_mut() {
        let Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = *event
        else {
            continue;
        };
        let cmd = modifiers.command_only();
        let replacement = match key {
            Key::C if cmd => Event::Copy,
            Key::Insert if modifiers.ctrl && !modifiers.shift => Event::Copy,
            Key::X if cmd => Event::Cut,
            Key::Delete if modifiers.shift && !modifiers.ctrl => Event::Cut,
            Key::V if cmd => Event::Paste(paste_text().unwrap_or_default().replace("\r\n", "\n")),
            Key::Insert if modifiers.shift && !modifiers.ctrl => {
                Event::Paste(paste_text().unwrap_or_default().replace("\r\n", "\n"))
            }
            _ => continue,
        };
        *event = replacement;
    }
}

/// `path` without the `\\?\` prefix, as people write paths.
fn plain_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        crowbar_fs_engine::shell_path(path)
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: Key, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn only_deleting_for_good_asks() {
        let items = vec![PathBuf::from("/home/me/a"), PathBuf::from("/home/me/b")];
        let ask = |items: &[PathBuf], recycle, shell_asks| {
            question_first(items, recycle, shell_asks).map(|q| q(items.to_vec()))
        };
        assert_eq!(ask(&items, true, false), None);
        assert_eq!(
            ask(&items, false, false),
            Some(Question::Forever(items.clone()))
        );
        assert_eq!(ask(&items, false, true), None, "Windows' own question");
    }

    #[test]
    fn an_operation_changes_the_folders_of_its_items() {
        let path = |p: &str| std::env::temp_dir().join(p);
        let folders = Folders::of(&Op::Move {
            sources: vec![path("a/1"), path("a/2"), path("b/3")],
            dest: path("c/d"),
        });
        assert_eq!(folders.all.len(), 3);
        for folder in ["a", "b", "c/d"] {
            assert!(folders.has(&path(folder)), "{folder}");
        }
        assert!(!folders.has(&path("c")));
        // A search looks in the folders below its own.
        assert!(folders.any_in(&Scope::AllDrives));
        assert!(folders.any_in(&Scope::Folder(path("c"))));
        assert!(!folders.any_in(&Scope::Folder(path("a/1"))));

        // A copy leaves its sources as they were; opening changes nothing.
        let copy = Folders::of(&Op::Copy {
            sources: vec![path("a/1")],
            dest: path("c"),
        });
        assert!(copy.has(&path("c")) && !copy.has(&path("a")));
        assert!(Folders::of(&Op::Open { item: path("a/1") }).all.is_empty());
    }

    #[test]
    fn text_fields_get_clipboard_events() {
        let mut events = vec![
            key(Key::C, Modifiers::COMMAND),
            key(Key::X, Modifiers::COMMAND),
            key(Key::V, Modifiers::COMMAND),
            key(Key::Delete, Modifiers::SHIFT),
            key(Key::Insert, Modifiers::SHIFT),
            key(Key::Delete, Modifiers::NONE),
            key(Key::A, Modifiers::COMMAND),
        ];
        let mut reads = 0;
        text_field_clipboard(&mut events, || {
            reads += 1;
            Some("line\r\nnext".into())
        });
        assert_eq!(reads, 2, "the clipboard is read only to paste");
        let pasted = Event::Paste("line\nnext".into());
        assert_eq!(
            events[..5],
            [Event::Copy, Event::Cut, pasted.clone(), Event::Cut, pasted]
        );
        assert_eq!(events[5], key(Key::Delete, Modifiers::NONE));
        assert_eq!(events[6], key(Key::A, Modifiers::COMMAND));
    }

    #[cfg(windows)]
    #[test]
    fn pasting_cut_items_into_their_own_folder_leaves_them() {
        let dest = Path::new(r"C:\Work");
        let files = |effect, paths: &[&str]| Files {
            paths: paths.iter().map(PathBuf::from).collect(),
            effect,
        };
        let here = [r"C:\Work\a.txt", r"c:\work\b.txt"];
        assert_eq!(paste_op(files(Effect::Move, &here), dest), None);
        assert_eq!(
            paste_op(files(Effect::Move, &[r"C:\Work\a.txt", r"D:\x.txt"]), dest),
            Some(Op::Move {
                sources: vec![PathBuf::from(r"D:\x.txt")],
                dest: dest.to_path_buf()
            })
        );
        // Copies into the same folder are kept: the shell names them "- Copy".
        assert!(matches!(
            paste_op(files(Effect::Copy, &here), dest),
            Some(Op::Copy { sources, .. }) if sources.len() == 2
        ));
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_and_plain_paths_are_the_same_folder() {
        assert!(same_path(Path::new(r"\\?\C:\Work"), Path::new(r"c:\work")));
        assert!(!same_path(Path::new(r"C:\Work"), Path::new(r"C:\Work2")));
    }
}
