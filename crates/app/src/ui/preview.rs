//! The preview pane (Alt+P): the focused item's picture, large, and its
//! details. The picture is decoded at the pane's size and not kept in the
//! disk cache; until it arrives, the 256 or 96 px thumbnail stands in. A
//! text file shows its first 64 KB instead (`text_preview`).

use crate::folder::FolderModel;
use crate::format;
use crate::icons;
use crate::selection::Selection;
use crate::text_preview::{self, Kind, Peek, TextPreview};
use crate::ui::grid::{self, Look};
use crate::ui::Art;
use crowbar_fs_engine::Entry;
use crowbar_thumbs::Request;
use egui::{Rect, RichText, Sense, Stroke, StrokeKind, TextStyle, Ui, UiBuilder, Vec2};
use std::path::Path;
use std::time::Duration;

/// How long a read may take before the text frame says it is reading.
const QUIET: Duration = Duration::from_millis(300);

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
    text: &mut TextPreview,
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
        (1, Some(entry)) => one(ui, folder, entry, art, text),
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

fn one(
    ui: &mut Ui,
    folder: &FolderModel,
    entry: &Entry,
    art: Art<'_>,
    text: &mut TextPreview,
) -> Option<Request> {
    let large = match text.look(folder.path(), entry) {
        Some(text_preview::Look::Ready(Peek::Text { lines, cut })) => {
            let id = folder.path().join(&entry.name);
            text_sheet(ui, &id, lines, *cut);
            None
        }
        // Known text: its frame, empty, while it is read (a local file
        // arrives in a frame or two), so the icon does not flash first.
        Some(text_preview::Look::Reading(waited))
            if text_preview::kind(Path::new(&entry.name)) == Kind::Text =>
        {
            let rect = sheet(ui);
            if waited >= QUIET {
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Reading\u{2026}",
                    TextStyle::Small.resolve(ui.style()),
                    crate::theme::muted(ui.visuals()),
                );
            } else {
                ui.ctx().request_repaint_after(QUIET - waited);
            }
            None
        }
        _ => picture(ui, folder, entry, art),
    };
    details(ui, folder, entry, large.is_none());
    large
}

/// The text's sheet: the stage's raised step, taller, as a page laid on
/// the bench. Returns its rect.
fn sheet(ui: &mut Ui) -> Rect {
    let width = ui.available_width();
    let height = (ui.available_height() * 0.6).max(120.0);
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
    rect
}

/// A file's first lines in mono on the sheet, scrolling both ways. Only the
/// lines in view are laid out, so 64 KB costs no more than a screenful.
fn text_sheet(ui: &mut Ui, id: &Path, lines: &[String], cut: bool) {
    let rect = sheet(ui);
    let font = egui::FontId::monospace(11.5);
    let color = ui.visuals().text_color();
    let mut inside = ui.new_child(UiBuilder::new().max_rect(rect.shrink2(Vec2::new(12.0, 10.0))));
    let row = inside.fonts_mut(|f| f.row_height(&font));
    inside.spacing_mut().item_spacing.y = 0.0;
    egui::ScrollArea::both()
        .id_salt(id)
        .auto_shrink([false, false])
        .show_rows(&mut inside, row, lines.len(), |ui, range| {
            for line in &lines[range] {
                ui.add(
                    egui::Label::new(RichText::new(line).font(font.clone()).color(color)).extend(),
                );
            }
        });
    if cut {
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!("First {} KB", text_preview::LIMIT / 1024))
                .small()
                .color(crate::theme::muted(ui.visuals())),
        );
    }
}

/// The picture on its stage. Returns the large picture it wants decoded.
fn picture(ui: &mut Ui, folder: &FolderModel, entry: &Entry, art: Art<'_>) -> Option<Request> {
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
    large
}

/// The name, the type and the spec sheet. `tight` after text, which needs
/// the room more than the gap.
fn details(ui: &mut Ui, folder: &FolderModel, entry: &Entry, tight: bool) {
    let visuals = ui.visuals().clone();
    ui.add_space(if tight { 10.0 } else { 16.0 });
    // Display only: the OsString in `entry` is what commands use.
    let name = crate::search::shown(entry).to_string_lossy();
    ui.add(egui::Label::new(RichText::new(name).font(crate::ui::semibold(15.0))).wrap());
    ui.add_space(2.0);
    ui.label(RichText::new(format::type_name(entry)).color(visuals.weak_text_color()));
    ui.add_space(16.0);

    // The spec sheet: what the file is, in figures, one fact a line.
    // A folder's size only once the index has added it up.
    let bytes = folder.size_known(entry).then(|| format::total(entry.size));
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
    // Of a deleted item, where Restore puts it.
    #[cfg(windows)]
    let was = crowbar_fs_engine::recycle_bin::listed_origin(&folder.path().join(&entry.name));
    #[cfg(not(windows))]
    let was: Option<std::path::PathBuf> = None;
    match was.as_deref().and_then(std::path::Path::parent) {
        Some(was) => facts.push(("Was in", was.display().to_string(), false)),
        None => facts.push(("Folder", place, false)),
    }
    if !notes.is_empty() {
        facts.push(("Note", notes.join(", "), false));
    }
    spec_sheet(ui, &facts);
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

    /// The lines a frame painted.
    fn painted(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_text_scrolls_under_the_wheel_and_lays_out_only_what_shows() {
        let ctx = egui::Context::default();
        let lines: Vec<String> = (0..2000).map(|i| format!("line {i}")).collect();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 600.0));
        let frame = |i: usize, wheel: bool| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(i as f64 * 0.1),
                ..Default::default()
            };
            input
                .events
                .push(egui::Event::PointerMoved(egui::pos2(200.0, 100.0)));
            if wheel {
                input.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: Vec2::new(0.0, -20.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut output = ctx.run_ui(input, |ui| {
                text_sheet(ui, Path::new("a.txt"), &lines, true);
            });
            output.textures_delta.clear();
            output
        };
        let first = painted(&frame(0, false));
        assert!(first.contains(&"line 0".to_owned()));
        assert!(first.len() < 100, "only the lines in view: {}", first.len());
        frame(1, true);
        let mut last = Vec::new();
        for i in 2..40 {
            last = painted(&frame(i, false));
        }
        assert!(!last.contains(&"line 0".to_owned()), "scrolled: {last:?}");
        assert!(last.len() < 100);
        assert!(last.contains(&"First 64 KB".to_owned()));
    }

    #[test]
    fn preview_sizes_come_in_two_steps() {
        assert_eq!(preview_edge(300.0), 512);
        assert_eq!(preview_edge(512.0), 512);
        assert_eq!(preview_edge(513.0), 1024);
        assert_eq!(preview_edge(3000.0), 1024);
    }
}
