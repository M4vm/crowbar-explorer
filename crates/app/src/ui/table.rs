//! The details table. Only the visible rows are built each frame.

use crate::folder::FolderModel;
use crate::format;
use crowbar_fs_engine::Entry;
use egui::{Align, Color32, Layout, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

/// Draws the table for `folder`. `selected` holds a flat entry index.
pub fn show(ui: &mut Ui, folder: &FolderModel, selected: &mut Option<usize>) {
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 8.0;
    let icon_color = ui.visuals().widgets.inactive.fg_stroke.color;
    TableBuilder::new(ui)
        .id_salt("details")
        .striped(true)
        .resizable(true)
        .sense(Sense::click())
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::initial(380.0).at_least(140.0).clip(true))
        .column(Column::initial(150.0).at_least(80.0).clip(true))
        .column(Column::initial(130.0).at_least(60.0).clip(true))
        .column(Column::remainder().at_least(70.0))
        .header(row_height, |mut header| {
            for title in ["Name", "Date modified", "Type"] {
                header.col(|ui| {
                    ui.strong(title);
                });
            }
            header.col(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.strong("Size");
                });
            });
        })
        .body(|body| {
            body.rows(row_height, folder.len(), |mut row| {
                let i = row.index();
                let Some(entry) = folder.get(i) else {
                    return;
                };
                row.set_selected(*selected == Some(i));
                row.col(|ui| name_cell(ui, entry, icon_color));
                row.col(|ui| {
                    ui.label(format::modified(entry));
                });
                row.col(|ui| {
                    ui.label(format::type_name(entry));
                });
                row.col(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(format::size(entry));
                    });
                });
                if row.response().clicked() {
                    *selected = Some(i);
                }
            });
        });
}

fn name_cell(ui: &mut Ui, entry: &Entry, color: Color32) {
    let size = Vec2::splat(ui.text_style_height(&egui::TextStyle::Body));
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    paint_icon(ui, rect, entry.is_dir, color);
    // Display only: the OsString in `entry` is what navigation uses.
    let label = egui::Label::new(entry.name.to_string_lossy()).truncate();
    if entry.hidden {
        ui.add_enabled(false, label);
    } else {
        ui.add(label);
    }
}

/// A small outline folder or page, until real shell icons arrive (Phase 5).
fn paint_icon(ui: &Ui, rect: Rect, is_dir: bool, color: Color32) {
    let p = ui.painter();
    let stroke = Stroke::new(1.2, color);
    let r = rect.shrink(rect.width() * 0.12);
    if is_dir {
        let body = Rect::from_min_max(Pos2::new(r.left(), r.top() + r.height() * 0.22), r.max);
        let tab = Rect::from_min_size(r.min, Vec2::new(r.width() * 0.42, r.height() * 0.3));
        p.rect_stroke(tab, 1.0, stroke, StrokeKind::Inside);
        p.rect_stroke(body, 1.5, stroke, StrokeKind::Inside);
    } else {
        let page = Rect::from_center_size(r.center(), Vec2::new(r.width() * 0.72, r.height()));
        p.rect_stroke(page, 1.0, stroke, StrokeKind::Inside);
    }
}
