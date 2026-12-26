//! What the command palette lists, and running what was picked.

use super::pane::TabKey;
use super::{CrowbarApp, View};
use crate::palette::{Action, Entry, Group, TabAction};
use crate::saved::SavedSearch;
use crate::search::Scope;
use crate::ui::address::NavCommand;
use crate::ui::command_bar::{self, Ask};
use crate::ui::grid;
use std::path::Path;

/// Searches worth a command of their own, and a way to learn the filters.
const FILTER_SEARCHES: [(&str, &str); 4] = [
    ("large files (over 100 MB)", "size:>100mb"),
    ("files changed today", "modified:today"),
    ("pictures from the last 7 days", "type:image modified:<7d"),
    ("videos", "type:video"),
];

impl CrowbarApp {
    /// Every entry, enabled as the command bar's buttons are.
    pub(super) fn palette_entries(&mut self) -> Vec<Entry> {
        let state = self.bar_state();
        let ask = |title: &str, keys: &'static str, a: Ask| {
            Entry::command(
                title,
                keys,
                command_bar::enabled(&a, &state),
                Action::Ask(a),
            )
        };
        let nav = |title: &str, keys: &'static str, on: bool, c: NavCommand| {
            Entry::command(title, keys, on, Action::Nav(c))
        };
        let toggle = |on: bool| if on { "Hide" } else { "Show" };
        let (undo, redo) = self.undo_names();
        let undo = undo.map_or("Undo".to_owned(), |what| format!("Undo {what}"));
        let redo = redo.map_or("Redo".to_owned(), |what| format!("Redo {what}"));
        let mut e = vec![
            ask(&undo, "Ctrl+Z", Ask::Undo),
            ask(&redo, "Ctrl+Y", Ask::Redo),
            ask("New folder", "Ctrl+Shift+N", Ask::NewFolder),
            ask("Cut", "Ctrl+X", Ask::Cut),
            ask("Copy", "Ctrl+C", Ask::Copy),
            ask("Paste", "Ctrl+V", Ask::Paste),
            ask("Rename", "F2", Ask::Rename),
            ask(
                "Batch rename (find and replace, regex, numbering)",
                "F2 on many",
                Ask::BatchRename,
            ),
            ask(
                if cfg!(windows) {
                    "Delete (to the Recycle Bin)"
                } else {
                    "Delete (to the Trash)"
                },
                "Del",
                Ask::Delete,
            ),
            ask("Properties", "Alt+Enter", Ask::Properties),
            ask("Select all", "Ctrl+A", Ask::SelectAll),
            #[cfg(windows)]
            ask("Share", "", Ask::Share),
            ask("Copy path", "Ctrl+Shift+C", Ask::CopyPath),
            ask("Who's using it (file in use)", "", Ask::WhoUses),
            ask("Extract all (unzip)", "", Ask::ExtractAll),
            ask(
                "Copy to other pane",
                "Shift+F5",
                Ask::ToOtherPane { moving: false },
            ),
            ask(
                "Move to other pane",
                "Shift+F6",
                Ask::ToOtherPane { moving: true },
            ),
            ask("Save this search", "Ctrl+S", Ask::SaveSearch),
            nav(
                "Back",
                "Alt+Left",
                self.pane.history.can_go_back(),
                NavCommand::Back,
            ),
            nav(
                "Forward",
                "Alt+Right",
                self.pane.history.can_go_forward(),
                NavCommand::Forward,
            ),
            nav(
                "Up to the parent folder",
                "Alt+Up",
                self.pane.history.parent().is_some(),
                NavCommand::Up,
            ),
            nav("Refresh", "F5", true, NavCommand::Refresh),
            Entry::command("Edit the address", "Ctrl+L", true, Action::EditAddress),
            Entry::command("New tab", "Ctrl+T", true, Action::Tab(TabAction::New)),
            Entry::command(
                "New window",
                "Ctrl+N",
                !crowbar_fs_engine::is_root(),
                Action::Tab(TabAction::NewWindow),
            ),
            Entry::command("Close tab", "Ctrl+W", true, Action::Tab(TabAction::Close)),
            Entry::command(
                "Next tab",
                "Ctrl+Tab",
                self.tabs.len() > 1,
                Action::Tab(TabAction::Next),
            ),
            Entry::command(
                "Open in new tab",
                "Ctrl+Enter",
                !self.selected_folders(1).is_empty(),
                Action::Tab(TabAction::OpenSelected),
            ),
            Entry::command(
                if self.tab().split() {
                    "Close the second pane"
                } else {
                    "Split view: two panes side by side"
                },
                "F3",
                true,
                Action::Tab(TabAction::Split),
            ),
            Entry::command(
                "Switch to the other pane",
                "F6",
                self.tab().split(),
                Action::Tab(TabAction::OtherPane),
            ),
            Entry::command("Search", "Ctrl+F", true, Action::Search),
            Entry::command("Filter this list", "/", true, Action::QuickFilter),
            ask(
                "View: Extra large icons",
                "Ctrl+Shift+1",
                Ask::View(View::Grid(grid::EXTRA_LARGE)),
            ),
            ask(
                "View: Large icons",
                "Ctrl+Shift+2",
                Ask::View(View::Grid(grid::LARGE)),
            ),
            ask(
                "View: Medium icons",
                "Ctrl+Shift+3",
                Ask::View(View::Grid(grid::MEDIUM)),
            ),
            ask("View: Details", "Ctrl+Shift+6", Ask::View(View::Details)),
            ask(
                "View: Size map (what's eating this folder?)",
                "Ctrl+Shift+7",
                Ask::View(View::Map),
            ),
            ask(
                &format!("{} the navigation pane", toggle(state.nav_pane)),
                "",
                Ask::NavPane,
            ),
            ask(
                &format!("{} the preview pane", toggle(state.preview_pane)),
                "Alt+P",
                Ask::PreviewPane,
            ),
            ask(
                if state.material_icons {
                    if cfg!(windows) {
                        "Icons: Windows' own"
                    } else {
                        "Icons: The desktop's own"
                    }
                } else {
                    "Icons: Material"
                },
                "",
                Ask::MaterialIcons,
            ),
            Entry::command(
                "Theme: Light",
                "",
                true,
                Action::Theme(Some(egui::Theme::Light)),
            ),
            Entry::command(
                "Theme: Dark",
                "",
                true,
                Action::Theme(Some(egui::Theme::Dark)),
            ),
            Entry::command(
                if cfg!(windows) {
                    "Theme: As Windows"
                } else {
                    "Theme: As the desktop"
                },
                "",
                true,
                Action::Theme(None),
            ),
            Entry::command(
                "Accent: Signal orange",
                "",
                true,
                Action::WindowsAccent(false),
            ),
            Entry::command(
                if cfg!(windows) {
                    "Accent: As Windows"
                } else {
                    "Accent: As the desktop"
                },
                "",
                true,
                Action::WindowsAccent(true),
            ),
            Entry::command("Frame times", "F12", true, Action::FrameTimes),
            ask(
                match state.explorer_default {
                    Some(true) => "Open folders in Crowbar: Turn off",
                    _ => "Open folders in Crowbar: Turn on",
                },
                "",
                Ask::ExplorerDefault,
            ),
            ask("Open in File Explorer", "", Ask::OpenInExplorer),
            Entry::command(
                if self.one_window {
                    "Folders from other programs: Open a window for each"
                } else {
                    "Folders from other programs: Open as tabs in one window"
                },
                "",
                true,
                Action::OneWindow(!self.one_window),
            ),
            Entry::command(
                "Updates: Check for a new version now",
                "",
                true,
                Action::CheckUpdates,
            ),
            Entry::command(
                if self.updates.enabled {
                    "Updates: Turn off the daily check"
                } else {
                    "Updates: Turn on the daily check"
                },
                "",
                true,
                Action::Updates(!self.updates.enabled),
            ),
        ];
        // Not as root: there is none.
        #[cfg(target_os = "linux")]
        if !crowbar_fs_engine::is_root() {
            e.push(Entry::command(
                if self.search_index {
                    "Search index: Turn off and delete it"
                } else {
                    "Search index: Turn on (instant search on all drives)"
                },
                "",
                true,
                Action::SearchIndex(!self.search_index),
            ));
        }
        let places = self.places.get();
        let place = |title: String, path: &Path| Entry {
            title,
            detail: path.display().to_string(),
            keys: "",
            group: Group::Place,
            enabled: true,
            action: Action::Nav(NavCommand::Go(path.to_path_buf())),
        };
        for drive in &places.drives {
            e.push(Entry::command(
                &format!("What's eating {}?", drive.title()),
                "",
                true,
                Action::DiskMap(drive.root.clone()),
            ));
        }
        for p in &places.quick {
            e.push(place(format!("Go to {}", p.name), &p.path));
        }
        for t in &places.trash {
            e.push(place(format!("Go to {}", t.name), &t.path));
        }
        if cfg!(windows) {
            e.push(Entry::command(
                "Go to Recycle Bin",
                "",
                true,
                Action::Ask(Ask::RecycleBin),
            ));
        }
        if state.has_trash {
            e.push(Entry::command(
                "Empty Trash",
                "",
                true,
                Action::Ask(Ask::EmptyTrash),
            ));
            e.push(Entry::command(
                "Restore from the Trash",
                "",
                command_bar::enabled(&Ask::PutBack, &state),
                Action::Ask(Ask::PutBack),
            ));
        }
        for d in &places.drives {
            e.push(place(format!("Go to {}", d.title()), &d.root));
        }
        // Every drive where that is instant, else the open folder.
        let scope = if self.searcher.is_instant() {
            Scope::AllDrives
        } else {
            Scope::Folder(self.pane.history.current().to_path_buf())
        };
        for (what, text) in FILTER_SEARCHES {
            let search = SavedSearch {
                text: text.to_owned(),
                scope: scope.clone(),
            };
            e.push(Entry {
                title: format!("Search: {what}"),
                detail: search.describe(),
                keys: "",
                group: Group::Command,
                enabled: true,
                action: Action::Saved(search),
            });
        }
        for s in self.saved_searches.list() {
            e.push(Entry {
                title: format!("Saved search: {}", s.text),
                detail: s.describe(),
                keys: "",
                group: Group::Place,
                enabled: true,
                action: Action::Saved(s.clone()),
            });
        }
        for r in self.recent.items() {
            let Some(name) = r.path.file_name() else {
                continue;
            };
            e.push(Entry {
                // Display only.
                title: format!("Recent: {}", name.to_string_lossy()),
                detail: r.path.display().to_string(),
                keys: "",
                group: Group::Recent,
                enabled: true,
                action: Action::Reveal(r.path.clone()),
            });
        }
        e
    }

    /// What the command bar's buttons can do now.
    pub(super) fn bar_state(&self) -> command_bar::State {
        command_bar::State {
            selected: self.pane.selection.count(),
            can_paste: crate::shell::clipboard::has_files(),
            in_folder: !self.pane.folder.is_results(),
            view: self.pane.view,
            nav_pane: self.nav_pane,
            preview_pane: self.preview,
            material_icons: self.icons.material_on(),
            searching: self.pane.query.is_some(),
            search_saved: self
                .current_search()
                .is_some_and(|s| self.saved_searches.contains(&s)),
            in_archive: self.in_archive(),
            archive_selected: !self.selected_archives(64).is_empty(),
            split: self.tab().split(),
            undo: self.history_verbs().0,
            redo: self.history_verbs().1,
            explorer_default: self.explorer_switch.on(),
            explorer_busy: self.explorer_switch.busy(),
            in_trash: self.in_trash(),
            trash_shown: self.trash_shown(),
            has_trash: cfg!(target_os = "linux"),
        }
    }

    /// Opens `path`'s folder and selects it once listed.
    pub(super) fn reveal(&mut self, path: &Path) -> Option<NavCommand> {
        let (folder, name) = (path.parent()?, path.file_name()?);
        self.leave_map();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        self.pane.select_after = Some(super::commands::SelectAfter {
            folder: folder.to_path_buf(),
            names: vec![name.to_owned()],
            until,
            unless_touched: None,
        });
        Some(NavCommand::Go(folder.to_path_buf()))
    }

    /// Runs a picked entry.
    pub(super) fn run_palette(
        &mut self,
        ctx: &egui::Context,
        action: Action,
    ) -> Option<NavCommand> {
        match action {
            Action::Ask(ask) => self.command_bar(ctx, ask),
            Action::Nav(command) => Some(command),
            Action::Reveal(path) => self.reveal(&path),
            Action::DiskMap(root) => {
                self.open_map(ctx, root);
                None
            }
            Action::Search => {
                self.pane.search_box.focus();
                None
            }
            Action::QuickFilter => {
                self.open_filter();
                None
            }
            Action::EditAddress => {
                self.pane.address.start_editing(self.pane.history.current());
                None
            }
            Action::WindowsAccent(on) => {
                self.set_windows_accent(ctx, on);
                None
            }
            Action::Theme(theme) => {
                ctx.set_theme(match theme {
                    Some(t) => egui::ThemePreference::from(t),
                    None => egui::ThemePreference::System,
                });
                None
            }
            Action::FrameTimes => {
                self.overlay = !self.overlay;
                None
            }
            Action::Updates(on) => {
                self.updates.enabled = on;
                self.notice = Some(crate::ui::status::Notice::new(
                    if on {
                        "Crowbar will ask GitHub for new versions once a day"
                    } else {
                        "Crowbar will not ask GitHub for new versions"
                    },
                    std::time::Instant::now(),
                ));
                if on {
                    self.updates.start_if_due(ctx);
                }
                None
            }
            #[cfg(target_os = "linux")]
            Action::SearchIndex(on) => {
                self.set_search_index(on);
                None
            }
            Action::OneWindow(on) => {
                self.one_window = on;
                self.notice = Some(crate::ui::status::Notice::new(
                    if on {
                        "Folders opened from other programs come here as tabs"
                    } else {
                        "Folders opened from other programs get a window each"
                    },
                    std::time::Instant::now(),
                ));
                None
            }
            Action::CheckUpdates => {
                self.updates.check_now(ctx);
                None
            }
            Action::Saved(search) => {
                self.open_saved(ctx, search);
                None
            }
            Action::Tab(TabAction::OpenSelected) => {
                self.open_in_new_tabs(ctx);
                None
            }
            Action::Tab(action) => {
                let key = match action {
                    TabAction::New => TabKey::New,
                    TabAction::NewWindow => TabKey::NewWindow,
                    TabAction::Close => TabKey::Close,
                    TabAction::Next => TabKey::Next,
                    TabAction::Split => TabKey::Split,
                    TabAction::OtherPane | TabAction::OpenSelected => TabKey::OtherPane,
                };
                self.tab_command(ctx, key);
                None
            }
        }
    }
}
