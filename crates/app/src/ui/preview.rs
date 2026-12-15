//! The preview pane (Alt+P): the focused item's picture, large, and its
//! details. The picture is decoded at the pane's size and not kept in the
//! disk cache; until it arrives, the 256 or 96 px thumbnail stands in.

use crate::folder::FolderModel;
use crate::format;
use crate::icons;
use crate::selection::Selection;
use crate::ui::grid::{self, Look};
use crate::ui::Art;
use crowbar_fs_engine::Entry;
use crowbar_thumbs::Request;
use egui::{Rect, RichText, Sense, Stroke, StrokeKind, TextStyle, Ui, Vec2};

/// The decode size for a picture area of `px` pixels: one of two, so
/// resizing the pane does not decode again on every frame.
pub fn preview_edge(px: f32) -> u32 {
    if px <= 512.0 {
        512
    } else {
        1024
    }
}

/// Draws the pane. Returns the large picture it wants decoded, if any.
pub fn show(
    ui: &mut Ui,
    folder: &FolderModel,
    selection: &Selection,
    art: Art<'_>,
) -> Option<Request> {
    ui.add_space(4.0);
    let count = selection.count();
    let focused = selection
        .focus()
        .filter(|&flat| selection.contains(flat))
        .and_then(|flat| folder.get(flat));
    match (count, focused) {
        (0, _) | (1, None) => {
            let muted = crate::theme::muted(ui.visuals());
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("Nothing selected").color(muted))
            });
            None
        }
        (1, Some(entry)) => one(ui, folder, entry, art),
        (n, _) => {
            many(ui, folder, selection, n);
            None
        }
    }
}

/// The picture's stage: a raised step with a hairline, the picture set in
/// it with room around, as a part is laid on a lit bench.
fn stage(ui: &mut Ui) -> (Rect, Rect) {
    let width = ui.available_width();
    let height = width.min(ui.available_height() * 0.5).max(64.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let visuals = ui.visuals();
    let painter = ui.painter();
    painter.rect_filled(rect, 12.0, crate::theme::raised(visuals));
    painter.rect_stroke(
        rect,
        12.0,
        Stroke::new(1.0, crate::theme::hairline(visuals)),
        StrokeKind::Inside,
    );
    let side = (rect.width().min(rect.height()) - 48.0).max(32.0);
    (
        rect,
        Rect::from_center_size(rect.center(), Vec2::splat(side)),
    )
}

fn one(ui: &mut Ui, folder: &FolderModel, entry: &Entry, art: Art<'_>) -> Option<Request> {
    let (_, square) = stage(ui);
    let side = square.width();
    let ppp = ui.ctx().pixels_per_point();
    let edge = preview_edge(side * ppp);
    let large = grid::request(folder, entry, edge);
    // The large picture, else the best thumbnail already on the GPU.
    let mut thumb = None;
    let mut asked = edge;
    for size in [edge, 256, 96] {
        if let Some(t) = grid::request(folder, entry, size).and_then(|r| art.thumbs.get(&r)) {
            thumb = Some(t);
            asked = size;
            break;
        }
    }
    let icon = match thumb {
        Some(_) => None,
        None => art
            .icons
            .get(folder, entry, icons::Size::for_px(side * ppp)),
    };
    let look = Look {
        thumb,
        icon,
        is_dir: entry.is_dir,
        asked,
        dimmed: false,
    };
    let visuals = ui.visuals().clone();
    grid::paint_picture(ui, square, look, &visuals, false);
    ui.add_space(16.0);
    // Display only: the OsString in `entry` is what commands use.
    let name = crate::search::leaf(&entry.name).to_string_lossy();
    ui.add(egui::Label::new(RichText::new(name).font(crate::ui::semibold(15.0))).wrap());
    ui.add_space(2.0);
    ui.label(RichText::new(format::type_name(entry)).color(visuals.weak_text_color()));
    ui.add_space(16.0);

    // The spec sheet: what the file is, in figures, one fact a line.
    // A folder's size only once the index has added it up.
    let known = !entry.is_dir || (folder.totals().is_some() && !entry.link);
    let bytes = known.then(|| format::total(entry.size));
    // Display only.
    let place = if folder.is_results() {
        crate::search::parent(&entry.name)
            .to_string_lossy()
            .into_owned()
    } else {
        folder.path().display().to_string()
    };
    let mut notes = Vec::new();
    if entry.cloud {
        notes.push("Online only");
    }
    if entry.hidden {
        notes.push("Hidden");
    }
    if entry.link {
        notes.push("Link");
    }
    let mut facts: Vec<(&str, String, bool)> = Vec::new();
    if let Some(b) = bytes {
        facts.push(("Size", b, true));
    }
    facts.push(("Modified", format::modified(entry), true));
    facts.push(("Folder", place, false));
    if !notes.is_empty() {
        facts.push(("Note", notes.join(", "), false));
    }
    spec_sheet(ui, &facts);
    large
}

/// Facts as label and value: muted labels in one column, the values in
/// another, figures in mono so they line up.
fn spec_sheet(ui: &mut Ui, facts: &[(&str, String, bool)]) {
    let visuals = ui.visuals().clone();
    let muted = crate::theme::muted(&visuals);
    let hairline = crate::theme::hairline(&visuals);
    let label_width = 72.0;
    for (i, (label, value, figure)) in facts.iter().enumerate() {
        if i > 0 {
            let y = ui.cursor().top();
            ui.painter()
                .hline(ui.max_rect().x_range(), y, Stroke::new(1.0, hairline));
        }
        ui.add_space(8.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let (rect, _) = ui.allocate_exact_size(Vec2::new(label_width, 18.0), Sense::hover());
            ui.painter().text(
                egui::pos2(rect.left(), rect.center().y),
                egui::Align2::LEFT_CENTER,
                *label,
                TextStyle::Small.resolve(ui.style()),
                muted,
            );
            let text = if *figure {
                RichText::new(value).font(egui::FontId::monospace(12.0))
            } else {
                RichText::new(value)
            };
            ui.add(egui::Label::new(text.color(visuals.text_color())).wrap());
        });
        ui.add_space(8.0);
    }
}

fn many(ui: &mut Ui, folder: &FolderModel, selection: &Selection, n: usize) {
    let (mut files, mut bytes) = (0usize, 0u64);
    for entry in selection.flats().filter_map(|flat| folder.get(flat)) {
        if !entry.is_dir {
            files += 1;
            bytes += entry.size;
        }
    }
    ui.add_space(16.0);
    ui.label(
        RichText::new(format!("{} items selected", format::thousands(n as u64)))
            .font(crate::ui::semibold(15.0)),
    );
    ui.add_space(16.0);
    if files > 0 {
        let facts = [
            ("Files", format::thousands(files as u64), true),
            ("Size", format::total(bytes), true),
        ];
        spec_sheet(ui, &facts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_sizes_come_in_two_steps() {
        assert_eq!(preview_edge(300.0), 512);
        assert_eq!(preview_edge(512.0), 512);
        assert_eq!(preview_edge(513.0), 1024);
        assert_eq!(preview_edge(3000.0), 1024);
    }
}
