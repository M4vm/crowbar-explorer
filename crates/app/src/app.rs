//! The eframe application: owns the open folder and its history, and draws
//! the window.

use crate::folder::{FolderModel, LoadState};
use crate::nav::History;
use crate::sort::{SortKey, SortWorker};
use crate::ui;
use crate::ui::address::{AddressBar, NavCommand, NavState};
use crowbar_fs_engine::{default_lister, Lister};
use egui::{
    FontData, FontDefinitions, FontFamily, FontId, Key, Modifiers, PointerButton, TextStyle,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

pub struct CrowbarApp {
    lister: Arc<dyn Lister>,
    folder: FolderModel,
    history: History,
    address: AddressBar,
    sort: SortWorker,
    /// Flat index of the selected entry in `folder`.
    selected: Option<usize>,
    /// The table has not been drawn for this folder yet: start at the top.
    fresh_folder: bool,
}

impl CrowbarApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        start: PathBuf,
        ui_font: Option<Vec<u8>>,
    ) -> std::io::Result<Self> {
        install_fonts(&cc.egui_ctx, ui_font);
        let lister: Arc<dyn Lister> = Arc::from(default_lister());
        let ctx = cc.egui_ctx.clone();
        let sort = SortWorker::spawn(move || ctx.request_repaint())?;
        let folder = open_folder(&cc.egui_ctx, &lister, start.clone(), SortKey::default());
        set_title(&cc.egui_ctx, &folder);
        Ok(Self {
            lister,
            folder,
            history: History::new(start),
            address: AddressBar::default(),
            sort,
            selected: None,
            fresh_folder: true,
        })
    }

    fn run(&mut self, ctx: &egui::Context, command: NavCommand) {
        let target = match command {
            NavCommand::Back => self.history.go_back().map(|p| p.to_path_buf()),
            NavCommand::Forward => self.history.go_forward().map(|p| p.to_path_buf()),
            NavCommand::Up => self
                .history
                .parent()
                .filter(|parent| self.history.navigate(parent.clone())),
            NavCommand::Refresh => Some(self.history.current().to_path_buf()),
            // Going to the folder you are in refreshes it, like Explorer.
            NavCommand::Go(path) => {
                self.history.navigate(path);
                Some(self.history.current().to_path_buf())
            }
        };
        if let Some(path) = target {
            self.show_folder(ctx, path);
        }
    }

    /// Replaces the open folder. The old listing is cancelled when its model drops.
    fn show_folder(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.folder = open_folder(ctx, &self.lister, path, self.folder.sort_key());
        self.selected = None;
        self.fresh_folder = true;
        set_title(ctx, &self.folder);
    }

    /// The command for `flat` if it is a folder (files open in Phase 3).
    fn activate(&self, flat: usize) -> Option<NavCommand> {
        let entry = self.folder.get(flat)?;
        entry
            .is_dir
            .then(|| NavCommand::Go(self.folder.path().join(&entry.name)))
    }

    /// Keyboard and mouse shortcuts that work anywhere outside the address field.
    fn shortcut(&mut self, ui: &mut egui::Ui) -> Option<NavCommand> {
        if self.address.is_editing() {
            return None;
        }
        let pressed = |ui: &mut egui::Ui, mods: Modifiers, key: Key| {
            ui.input_mut(|i| i.consume_key(mods, key))
        };
        if pressed(ui, Modifiers::COMMAND, Key::L) || pressed(ui, Modifiers::ALT, Key::D) {
            self.address.start_editing(self.history.current());
            return None;
        }
        let back = pressed(ui, Modifiers::ALT, Key::ArrowLeft)
            || pressed(ui, Modifiers::NONE, Key::Backspace)
            || ui.input(|i| i.pointer.button_pressed(PointerButton::Extra1));
        let forward = pressed(ui, Modifiers::ALT, Key::ArrowRight)
            || ui.input(|i| i.pointer.button_pressed(PointerButton::Extra2));
        if back {
            Some(NavCommand::Back)
        } else if forward {
            Some(NavCommand::Forward)
        } else if pressed(ui, Modifiers::ALT, Key::ArrowUp) {
            Some(NavCommand::Up)
        } else if pressed(ui, Modifiers::NONE, Key::F5) {
            Some(NavCommand::Refresh)
        } else if pressed(ui, Modifiers::NONE, Key::Enter) {
            self.selected.and_then(|flat| self.activate(flat))
        } else {
            None
        }
    }
}

impl eframe::App for CrowbarApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.folder.poll();
        if let Some(result) = self.sort.try_result() {
            self.folder.apply_sort(result);
        }
        let now = Instant::now();
        if let Some(request) = self.folder.take_sort_request(now) {
            self.sort.request(request);
        } else if let Some(due) = self.folder.sort_due_in(now) {
            ctx.request_repaint_after(due);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let mut command = self.shortcut(ui);
        egui::Panel::top("address").show(ui, |ui| {
            ui.add_space(4.0);
            let state = NavState {
                can_back: self.history.can_go_back(),
                can_forward: self.history.can_go_forward(),
                can_up: self.history.parent().is_some(),
            };
            if let Some(c) = self.address.show(ui, self.history.current(), &state) {
                command = Some(c);
            }
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui::status::show(ui, &self.folder, self.selected);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            // Nothing listed at all: say why in the list area, not just the status bar.
            if let (LoadState::Failed(err), 0) = (self.folder.state(), self.folder.len()) {
                ui.centered_and_justified(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                });
                return;
            }
            let fresh = std::mem::take(&mut self.fresh_folder);
            let out = ui::table::show(ui, &self.folder, &mut self.selected, fresh);
            if let Some(column) = out.sort_clicked {
                let key = self.folder.sort_key().clicked(column);
                self.folder.set_sort_key(key);
                // Send the request from `logic` on the next frame.
                ui.ctx().request_repaint();
            }
            if let Some(c) = out.activated.and_then(|flat| self.activate(flat)) {
                command = Some(c);
            }
        });
        if let Some(command) = command {
            self.run(&ctx, command);
        }
    }
}

fn open_folder(
    ctx: &egui::Context,
    lister: &Arc<dyn Lister>,
    path: PathBuf,
    key: SortKey,
) -> FolderModel {
    let ctx = ctx.clone();
    FolderModel::open(path, key, Arc::clone(lister), move || ctx.request_repaint())
}

fn set_title(ctx: &egui::Context, folder: &FolderModel) {
    let name = folder.path().file_name().map_or_else(
        || folder.path().display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
        "{name} - Crowbar Explorer"
    )));
}

/// Segoe UI first when available; egui's own fonts and the system fallback
/// (CJK, Arabic, ...) still cover what it lacks.
fn install_fonts(ctx: &egui::Context, ui_font: Option<Vec<u8>>) {
    let mut fonts = FontDefinitions::default();
    if let Some(bytes) = ui_font {
        fonts
            .font_data
            .insert("Segoe UI".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "Segoe UI".into());
    }
    ctx.set_fonts(fonts);
    ctx.all_styles_mut(|style| {
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(11.0));
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::proportional(18.0));
    });
}
