//! The nav pane: Quick access, then the drives with usage bars.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::text::{LayoutJob, TextWrapping};
use egui::{Align2, Color32, FontId, Galley, Pos2, Rect, Sense, TextStyle, Ui, Vec2};

use crate::format;
use crate::icons::{Icons, Size};
use crate::places::{Drive, Places};

/// A drive under this share of free space gets a red bar, as in Explorer.
const NEARLY_FULL: f32 = 0.9;

/// Draws the pane; the folder clicked, if any.
pub fn show(ui: &mut Ui, places: &Places, current: &Path, icons: &mut Icons) -> Option<PathBuf> {
    let mut go = None;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(6.0);
            heading(ui, "Quick access");
            for place in &places.quick {
                let here = same_path(&place.path, current);
                if item(ui, &place.name, &place.path, here, None, icons) {
                    go = Some(place.path.clone());
                }
            }
            ui.add_space(10.0);
            heading(ui, "This PC");
            for drive in &places.drives {
                let here = same_path(&drive.root, current);
                if item(ui, &drive.title(), &drive.root, here, Some(drive), icons) {
                    go = Some(drive.root.clone());
                }
            }
            ui.add_space(6.0);
        });
    go
}

fn heading(ui: &mut Ui, text: &str) {
    let height = ui.text_style_height(&TextStyle::Body) + 8.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    ui.painter().text(
        Pos2::new(rect.left() + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(ui.text_style_height(&TextStyle::Small).max(11.0) + 1.0),
        ui.visuals().weak_text_color(),
    );
}

/// One row: icon and name, and for a drive a usage bar under the name.
/// True when clicked.
fn item(
    ui: &mut Ui,
    name: &str,
    path: &Path,
    here: bool,
    drive: Option<&Drive>,
    icons: &mut Icons,
) -> bool {
    let body = ui.text_style_height(&TextStyle::Body);
    let space = drive.and_then(|d| d.space);
    let height = body + if space.is_some() { 16.0 } else { 10.0 };
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    let visuals = ui.visuals().clone();
    let fill = if here {
        visuals.selection.bg_fill
    } else if response.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    let inner = rect.shrink2(Vec2::new(4.0, 1.0));
    ui.painter().rect_filled(inner, 4.0, fill);

    // The name row sits at the top of a drive's row, the bar below it.
    let line = Rect::from_min_size(
        Pos2::new(inner.left(), inner.top()),
        Vec2::new(
            inner.width(),
            if space.is_some() {
                body + 6.0
            } else {
                inner.height()
            },
        ),
    );
    let icon_rect = Rect::from_center_size(
        Pos2::new(line.left() + 10.0 + body / 2.0, line.center().y),
        Vec2::splat(body),
    );
    let px = body * ui.ctx().pixels_per_point();
    match icons.of_path(path, Size::for_px(px)) {
        Some(id) => {
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            ui.painter().image(id, icon_rect, uv, Color32::WHITE);
        }
        None => super::table::paint_icon(ui, icon_rect, true, visuals.text_color()),
    }
    let text_left = icon_rect.right() + 8.0;
    let galley = one_line(
        ui,
        name,
        inner.right() - 6.0 - text_left,
        visuals.text_color(),
    );
    ui.painter().galley(
        Pos2::new(text_left, line.center().y - galley.size().y / 2.0),
        galley,
        visuals.text_color(),
    );

    if let Some(space) = space {
        let bar = Rect::from_min_max(
            Pos2::new(text_left, line.bottom() + 1.0),
            Pos2::new(inner.right() - 10.0, line.bottom() + 5.0),
        );
        let used = space.used();
        let track = visuals.widgets.hovered.bg_stroke.color;
        let ink = if used >= NEARLY_FULL {
            visuals.error_fg_color
        } else {
            visuals.selection.stroke.color
        };
        ui.painter().rect_filled(bar, 2.0, track);
        let mut full = bar;
        full.set_width(bar.width() * used);
        ui.painter().rect_filled(full, 2.0, ink);
    }

    let response = match space {
        Some(s) => response.on_hover_text(format!(
            "{} free of {}",
            format::total(s.free),
            format::total(s.total)
        )),
        None => response.on_hover_text(path.display().to_string()),
    };
    response.clicked()
}

/// `text` on one line, cut with "…" at `width`.
fn one_line(ui: &Ui, text: &str, width: f32, color: Color32) -> Arc<Galley> {
    let font = TextStyle::Body.resolve(ui.style());
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping::truncate_at_width(width.max(10.0));
    ui.painter().layout_job(job)
}

/// The same folder, ignoring case and a trailing separator (display only).
fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.as_os_str().to_string_lossy();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned();
        let trimmed = s.trim_end_matches(['\\', '/']);
        // Keep "C:\" whole: "C:" alone means the drive's current folder.
        if trimmed.ends_with(':') {
            s.to_lowercase()
        } else {
            trimmed.to_lowercase()
        }
    };
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_shown_is_found_whatever_its_case() {
        let p = |s: &str| PathBuf::from(s);
        assert!(same_path(
            &p(r"C:\Users\Me\Downloads"),
            &p(r"c:\users\me\downloads\")
        ));
        assert!(same_path(&p(r"C:\"), &p(r"\\?\C:\")));
        assert!(!same_path(&p(r"C:\"), &p(r"C:\Users")));
        assert!(!same_path(&p(r"C:\Users\Me"), &p(r"C:\Users\Me\Downloads")));
    }
}
