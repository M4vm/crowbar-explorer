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
use egui::{Rect, RichText, Sense, TextStyle, Ui, Vec2};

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
    ui.add_space(8.0);
    let count = selection.count();
    let focused = selection
        .focus()
        .filter(|&flat| selection.contains(flat))
        .and_then(|flat| folder.get(flat));
    match (count, focused) {
        (0, _) | (1, None) => {
            ui.centered_and_justified(|ui| ui.weak("Select a file to preview."));
            None
        }
        (1, Some(entry)) => one(ui, folder, entry, art),
        (n, _) => {
            many(ui, folder, selection, n);
            None
        }
    }
}

fn one(ui: &mut Ui, folder: &FolderModel, entry: &Entry, art: Art<'_>) -> Option<Request> {
    let width = ui.available_width();
    let side = width.min(ui.available_height() * 0.45).max(32.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, side), Sense::hover());
    let square = Rect::from_center_size(rect.center(), Vec2::splat(side));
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
    ui.add_space(14.0);
    // Display only: the OsString in `entry` is what commands use.
    let name = crate::search::leaf(&entry.name).to_string_lossy();
    let size = TextStyle::Body.resolve(ui.style()).size + 2.0;
    ui.add(egui::Label::new(RichText::new(name).font(crate::ui::semibold(size))).wrap());
    ui.add_space(6.0);
    ui.spacing_mut().item_spacing.y = 6.0;
    let kind = format::type_name(entry);
    let bytes = if !entry.is_dir {
        Some(format::size(entry))
    } else if folder.totals().is_some() && !entry.link {
        Some(format::total(entry.size))
    } else {
        None
    };
    let first = match bytes {
        Some(b) => format!("{kind} \u{B7} {b}"),
        None => kind.to_string(),
    };
    let line = |ui: &mut Ui, text: String| {
        let weak = ui.visuals().weak_text_color();
        ui.add(egui::Label::new(RichText::new(text).color(weak)).wrap());
    };
    line(ui, first);
    line(ui, format!("Modified {}", format::modified(entry)));
    // Display only.
    let place = if folder.is_results() {
        crate::search::parent(&entry.name)
            .to_string_lossy()
            .into_owned()
    } else {
        folder.path().display().to_string()
    };
    line(ui, place);
    let mut notes = Vec::new();
    if entry.cloud {
        notes.push("online only");
    }
    if entry.hidden {
        notes.push("hidden");
    }
    if entry.link {
        notes.push("link");
    }
    if !notes.is_empty() {
        line(ui, notes.join(", "));
    }
    large
}

fn many(ui: &mut Ui, folder: &FolderModel, selection: &Selection, n: usize) {
    let (mut files, mut bytes) = (0usize, 0u64);
    for entry in selection.flats().filter_map(|flat| folder.get(flat)) {
        if !entry.is_dir {
            files += 1;
            bytes += entry.size;
        }
    }
    ui.vertical_centered(|ui| {
        ui.add_space(24.0);
        ui.heading(format!("{} items selected", format::thousands(n as u64)));
        if files > 0 {
            ui.weak(format!(
                "{} files, {} bytes",
                format::thousands(files as u64),
                format::thousands(bytes)
            ));
        }
    });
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
