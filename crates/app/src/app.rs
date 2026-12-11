//! The eframe application: owns the open folder and draws the window.

use crate::folder::FolderModel;
use crate::ui;
use crowbar_fs_engine::{default_lister, Lister};
use egui::{FontData, FontDefinitions, FontFamily, FontId, TextStyle};
use std::path::PathBuf;
use std::sync::Arc;

pub struct CrowbarApp {
    lister: Arc<dyn Lister>,
    folder: FolderModel,
    /// Flat index of the selected entry in `folder`.
    selected: Option<usize>,
}

impl CrowbarApp {
    pub fn new(cc: &eframe::CreationContext<'_>, start: PathBuf, ui_font: Option<Vec<u8>>) -> Self {
        install_fonts(&cc.egui_ctx, ui_font);
        let lister: Arc<dyn Lister> = Arc::from(default_lister());
        let folder = open_folder(&cc.egui_ctx, &lister, start);
        set_title(&cc.egui_ctx, &folder);
        Self {
            lister,
            folder,
            selected: None,
        }
    }

    /// Replaces the open folder. The old listing is cancelled when its model drops.
    /// (Navigation in step 2c builds on this.)
    #[allow(dead_code)]
    pub fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.folder = open_folder(ctx, &self.lister, path);
        self.selected = None;
        set_title(ctx, &self.folder);
    }
}

impl eframe::App for CrowbarApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.folder.poll();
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
            ui::table::show(ui, &self.folder, &mut self.selected);
        });
    }
}

fn open_folder(ctx: &egui::Context, lister: &Arc<dyn Lister>, path: PathBuf) -> FolderModel {
    let ctx = ctx.clone();
    FolderModel::open(path, Arc::clone(lister), move || ctx.request_repaint())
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
