//! The map view ("What's eating my disk?"): opening it, its keys, and doing
//! what is asked of it. The list is not on screen then, so nothing in it
//! stays selected: no key can act on what cannot be seen.

use super::{CrowbarApp, View};
use crate::ui::address::NavCommand;
use crate::ui::disk_map::{MapAsk, MapView};
use egui::{Key, Modifiers};
use std::path::{Path, PathBuf};
use std::time::Instant;

impl CrowbarApp {
    /// The map is what the pane shows (results and archives have none).
    pub(super) fn on_map(&self) -> bool {
        self.pane.view == View::Map && !self.pane.folder.is_results() && !self.in_archive()
    }

    /// The map of drive `root`, in a tab of its own.
    pub(super) fn open_map(&mut self, ctx: &egui::Context, root: PathBuf) {
        if self.insert_tab(ctx, root) {
            self.leave_pane();
            self.focus_on(self.active + 1, 0);
            self.set_view(View::Map);
        }
    }

    /// Back to the view there was before the map.
    pub(super) fn leave_map(&mut self) {
        if self.pane.view == View::Map {
            self.set_view(self.pane.before_map);
        }
    }

    /// Keeps the map current while it is on screen, and lets go of it once
    /// another view is chosen.
    pub(super) fn step_map(&mut self, ctx: &egui::Context, now: Instant, shown: bool) {
        if self.pane.view != View::Map {
            self.pane.map.close();
            return;
        }
        if !self.on_map() {
            return;
        }
        self.pane.selection.clear();
        if shown {
            let folder = self.pane.folder.path();
            self.pane.map.step(folder, &self.searcher, ctx, now);
        }
    }

    /// The map, filling `ui`.
    pub(super) fn map(&mut self, ui: &mut egui::Ui) -> Option<NavCommand> {
        let folder = self.pane.folder.path().to_path_buf();
        let places = self.places.get();
        // The innermost one: a disk may be mounted in another's folder.
        let drive = places
            .drives
            .iter()
            .filter(|d| folder.starts_with(&d.root))
            .max_by_key(|d| d.root.as_os_str().len());
        let pane = &mut self.pane;
        let ask = crate::ui::disk_map::show(ui, &mut pane.map_view, &pane.map, &folder, drive);
        self.map_ask(ui.ctx(), ask?)
    }

    fn map_ask(&mut self, ctx: &egui::Context, ask: MapAsk) -> Option<NavCommand> {
        match ask {
            MapAsk::Zoom(path) => Some(NavCommand::Go(path)),
            MapAsk::Out => Some(NavCommand::Up),
            MapAsk::Show(path) => self.reveal(&path),
            MapAsk::CopyPath(path) => {
                self.copy_these_paths(ctx, &[path]);
                None
            }
            MapAsk::Delete(path) => {
                self.delete_on_map(path);
                None
            }
            MapAsk::Close => {
                self.leave_map();
                None
            }
        }
    }

    /// Always to the trash: a tile is easily mistaken for another.
    fn delete_on_map(&mut self, path: PathBuf) {
        if let Some(op) = self.delete_these(vec![path.clone()], true) {
            self.map_deletes.push((op, path));
        }
    }

    /// An operation ended: what it deleted leaves every pane's map.
    pub(super) fn deleted_on_map(&mut self, op: crowbar_fs_engine::OpId, done: bool) {
        let Some(at) = self.map_deletes.iter().position(|(id, _)| *id == op) else {
            return;
        };
        let (_, path) = self.map_deletes.swap_remove(at);
        if done {
            self.each_pane(|app| app.pane.map.forget(&path));
        }
    }

    /// The keys on the map: arrows, Enter, Del, Esc, and those that need no
    /// list.
    pub(super) fn map_keys(&mut self, ui: &mut egui::Ui) -> Option<NavCommand> {
        let pressed = |mods: Modifiers, key: Key| ui.input_mut(|i| i.consume_key(mods, key));
        let picked = |app: &CrowbarApp| {
            let map = app.pane.map.map()?;
            app.pane.map_view.picked(map)
        };
        if pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
            || pressed(Modifiers::COMMAND, Key::Y)
        {
            self.redo();
        } else if pressed(Modifiers::COMMAND, Key::Z) {
            self.undo();
        } else if pressed(Modifiers::NONE, Key::ArrowDown) {
            self.pane.map_view.step(true);
        } else if pressed(Modifiers::NONE, Key::ArrowUp) {
            self.pane.map_view.step(false);
        } else if pressed(Modifiers::NONE, Key::Escape) {
            if self.pane.map_view.pick.take().is_none() {
                self.leave_map();
            }
        } else if pressed(Modifiers::NONE, Key::Delete) {
            if let Some((path, _)) = picked(self) {
                self.delete_on_map(path);
            }
        } else if pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::C) {
            if let Some((path, _)) = picked(self) {
                self.copy_these_paths(ui.ctx(), &[path]);
            }
        } else if pressed(Modifiers::NONE, Key::Enter) {
            let (path, is_dir) = picked(self)?;
            return if is_dir {
                Some(NavCommand::Go(path))
            } else {
                self.reveal(&path)
            };
        }
        None
    }

    /// A fresh map view of `folder`.
    pub(super) fn begin_map(&mut self) {
        let folder: &Path = self.pane.folder.path();
        self.pane.map_view = MapView::opened(folder.to_path_buf());
    }
}
