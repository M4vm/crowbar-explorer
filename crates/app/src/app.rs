//! The eframe application: owns the open folder and draws the window.

use crate::folder::FolderModel;
use crate::sort::{SortKey, SortWorker};
use crate::ui;
use crowbar_fs_engine::{default_lister, Lister};
use egui::{FontData, FontDefinitions, FontFamily, FontId, TextStyle};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

pub struct CrowbarApp {
    lister: Arc<dyn Lister>,
    folder: FolderModel,
    sort: SortWorker,
    /// Flat index of the selected entry in `folder`.
    selected: Option<usize>,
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
        let folder = open_folder(&cc.egui_ctx, &lister, start, SortKey::default());
        set_title(&cc.egui_ctx, &folder);
        Ok(Self {
            lister,
            folder,
            sort,
            selected: None,
        })
    }

    /// Replaces the open folder. The old listing is cancelled when its model drops.
    /// (Navigation in step 2c builds on this.)
    #[allow(dead_code)]
    pub fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.folder = open_folder(ctx, &self.lister, path, self.folder.sort_key());
        self.selected = None;
        set_title(ctx, &self.folder);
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
        egui::Panel::top("address").show(ui, |ui| {
            ui.add_space(4.0);
            // Display only; the PathBuf in the model is what navigation uses.
            ui.label(self.folder.path().display().to_string());
            ui.add_space(2.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui::status::show(ui, &self.folder, self.selected);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(column) = ui::table::show(ui, &self.folder, &mut self.selected) {
                let key = self.folder.sort_key().clicked(column);
                self.folder.set_sort_key(key);
                // Send the request from `logic` on the next frame.
                ui.ctx().request_repaint();
            }
        });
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
