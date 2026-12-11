//! The details table. Only the visible rows are built each frame.

use crate::folder::FolderModel;
use crate::format;
use crate::sort::{self, SortKey};
use crowbar_fs_engine::Entry;
use egui::{Align, Color32, Layout, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

const COLUMNS: [(sort::Column, &str); 4] = [
    (sort::Column::Name, "Name"),
    (sort::Column::Modified, "Date modified"),
    (sort::Column::Type, "Type"),
    (sort::Column::Size, "Size"),
];

/// What the user did in the table this frame.
#[derive(Default)]
pub struct TableOutput {
    /// A header was clicked.
    pub sort_clicked: Option<sort::Column>,
    /// A row was double-clicked: its flat entry index.
    pub activated: Option<usize>,
}

/// Draws the table for `folder`. `selected` holds a flat entry index.
/// `scroll_to_top` resets the scroll position (a new folder was opened).
pub fn show(
    ui: &mut Ui,
    folder: &FolderModel,
    selected: &mut Option<usize>,
    scroll_to_top: bool,
) -> TableOutput {
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 8.0;
    let icon_color = ui.visuals().widgets.inactive.fg_stroke.color;
    let key = folder.sort_key();
    let mut out = TableOutput::default();
    // Selectable labels would swallow clicks meant for rows and headers.
    ui.style_mut().interaction.selectable_labels = false;
    let mut table = TableBuilder::new(ui);
    if scroll_to_top {
        table = table.vertical_scroll_offset(0.0);
    }
    table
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
            for (column, title) in COLUMNS {
                let (_, response) = header.col(|ui| header_cell(ui, column, title, key));
                if response.clicked() {
                    out.sort_clicked = Some(column);
                }
            }
        })
        .body(|body| {
            body.rows(row_height, folder.len(), |mut row| {
                let Some((flat, entry)) = folder.row(row.index()) else {
                    return;
                };
                row.set_selected(*selected == Some(flat));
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
                let response = row.response();
                if response.clicked() {
                    *selected = Some(flat);
                }
                if response.double_clicked() {
                    *selected = Some(flat);
                    out.activated = Some(flat);
                }
            });
        });
    out
}

/// Header title, right-aligned for Size, with an arrow on the sorted column.
fn header_cell(ui: &mut Ui, column: sort::Column, title: &str, key: SortKey) {
    let layout = if column == sort::Column::Size {
        Layout::right_to_left(Align::Center)
    } else {
        Layout::left_to_right(Align::Center)
    };
    ui.with_layout(layout, |ui| {
        ui.strong(title);
        if key.column == column {
            let size = Vec2::new(10.0, ui.text_style_height(&egui::TextStyle::Body));
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            paint_arrow(ui, rect, key.ascending);
        }
    });
}

/// A small filled triangle: up for ascending, down for descending.
fn paint_arrow(ui: &Ui, rect: Rect, ascending: bool) {
    let c = rect.center();
    let (w, h) = (4.0, 3.0);
    let points = if ascending {
        vec![
            Pos2::new(c.x - w, c.y + h),
            Pos2::new(c.x + w, c.y + h),
            Pos2::new(c.x, c.y - h),
        ]
    } else {
        vec![
            Pos2::new(c.x - w, c.y - h),
            Pos2::new(c.x + w, c.y - h),
            Pos2::new(c.x, c.y + h),
        ]
    };
    let color = ui.visuals().strong_text_color();
    ui.painter()
        .add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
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
