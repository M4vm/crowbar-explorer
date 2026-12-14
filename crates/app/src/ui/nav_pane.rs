//! The nav pane: Quick access, the drives with usage bars and free space,
//! saved searches, and under Activity the files changed lately (from the
//! index), folded until asked for.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use egui::text::{LayoutJob, TextWrapping};
use egui::{Align2, Color32, FontId, Galley, Pos2, Rect, Sense, TextStyle, TextureId, Ui, Vec2};

use crate::format;
use crate::icons::{Icons, Size};
use crate::places::{Places, Space};
use crate::recent::{ago, Recent};
use crate::saved::SavedSearch;
use crate::search::Scope;
use crate::ui::command_bar::{self, glyph, ICON_FAMILY};

/// A drive under this share of free space gets a red bar, as in Explorer.
const NEARLY_FULL: f32 = 0.9;

/// What was clicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    /// A folder or drive: open it.
    Folder(PathBuf),
    /// A folder or drive middle-clicked: open it in a new tab.
    NewTab(PathBuf),
    /// A changed file: open its folder and select it.
    File(PathBuf),
    /// A saved search (by its place in the list): open it.
    Saved(usize),
    /// Forget a saved search (its context menu).
    Unsave(usize),
}

/// What the window shows, to highlight it.
#[derive(Clone, Copy)]
pub struct Shown<'a> {
    pub folder: &'a Path,
    /// The search, when results are shown.
    pub search: Option<&'a (String, Scope)>,
}

/// Draws the pane; what was clicked, if anything.
pub fn show(
    ui: &mut Ui,
    places: &Places,
    saved: &[SavedSearch],
    recent: &[Recent],
    shown: Shown<'_>,
    icons: &mut Icons,
) -> Option<Pick> {
    // A folder is highlighted only while no search is shown.
    let current = if shown.search.is_some() {
        Path::new("")
    } else {
        shown.folder
    };
    let mut pick = None;
    let px = ui.text_style_height(&TextStyle::Body) * ui.ctx().pixels_per_point();
    let size = Size::for_px(px);
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(4.0);
            heading(ui, "Quick access");
            for place in &places.quick {
                let row = Row {
                    name: &place.name,
                    tip: place.path.display().to_string(),
                    here: same_path(&place.path, current),
                    space: None,
                    icon: None,
                    glyph: Some(glyph::STAR),
                    side: None,
                };
                if let Some(p) = folder_click(ui, row, &place.path) {
                    pick = Some(p);
                }
            }
            ui.add_space(8.0);
            heading(ui, "This PC");
            for drive in &places.drives {
                let tip = match drive.space {
                    Some(s) => format!(
                        "{} free of {}",
                        format::total(s.free),
                        format::total(s.total)
                    ),
                    None => drive.root.display().to_string(),
                };
                let row = Row {
                    name: &drive.title(),
                    tip,
                    here: same_path(&drive.root, current),
                    space: drive.space,
                    icon: None,
                    glyph: None,
                    side: None,
                };
                if let Some(p) = folder_click(ui, row, &drive.root) {
                    pick = Some(p);
                }
            }
            if !saved.is_empty() {
                ui.add_space(8.0);
                heading(ui, "Saved searches");
                for (i, search) in saved.iter().enumerate() {
                    let here = shown.search.is_some_and(|(text, scope)| {
                        *text == search.text && *scope == search.scope
                    });
                    let place = search.place();
                    let row = Row {
                        name: &search.text,
                        tip: format!(
                            "{}, {place}\nRight-click to remove it from the list",
                            search.describe()
                        ),
                        here,
                        space: None,
                        icon: None,
                        glyph: Some(glyph::SEARCH),
                        side: None,
                    };
                    let response = row_response(ui, row);
                    if response.clicked() {
                        pick = Some(Pick::Saved(i));
                    }
                    response.context_menu(|ui| {
                        if ui.button("Remove from saved searches").clicked() {
                            pick = Some(Pick::Unsave(i));
                            ui.close();
                        }
                    });
                }
            }
            ui.add_space(8.0);
            heading(ui, "Activity");
            // Recent changes: one row, its files under it once opened.
            let open_id = ui.make_persistent_id("recent changes open");
            let open = ui.data(|d| d.get_temp::<bool>(open_id).unwrap_or(false));
            let row = Row {
                name: "Recent changes",
                tip: if recent.is_empty() {
                    "Files changed lately on the indexed drives (none yet)".to_owned()
                } else if open {
                    "Hide the files changed lately".to_owned()
                } else {
                    "Show the files changed lately".to_owned()
                },
                here: false,
                space: None,
                icon: None,
                glyph: Some(glyph::HISTORY),
                side: Some(if open { "\u{25B4}" } else { "\u{25BE}" }),
            };
            if item(ui, row) {
                ui.data_mut(|d| d.insert_temp(open_id, !open));
            }
            if open {
                let now = SystemTime::now();
                for change in recent {
                    let Some(name) = change.path.file_name() else {
                        continue;
                    };
                    let row = Row {
                        // Display only.
                        name: &name.to_string_lossy(),
                        tip: change.path.display().to_string(),
                        here: false,
                        space: None,
                        icon: icons.of_name(name, size),
                        glyph: None,
                        side: Some(&ago(change.time, now)),
                    };
                    if item(ui, row) {
                        pick = Some(Pick::File(change.path.clone()));
                    }
                }
            }
            ui.add_space(6.0);
        });
    pick
}

fn heading(ui: &mut Ui, text: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::hover());
    ui.painter().text(
        Pos2::new(rect.left() + 14.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        TextStyle::Body.resolve(ui.style()),
        ui.visuals().weak_text_color(),
    );
}

/// One row of the pane.
struct Row<'a> {
    name: &'a str,
    tip: String,
    /// The folder shown: highlighted.
    here: bool,
    /// A drive's space: a usage bar under the name.
    space: Option<Space>,
    /// The shell's icon, once made; an outline folder until then.
    icon: Option<TextureId>,
    /// An icon-font glyph instead (when the font is there).
    glyph: Option<char>,
    /// Weak text on the right ("5 min").
    side: Option<&'a str>,
}

/// Draws `row`; true when clicked.
fn item(ui: &mut Ui, row: Row<'_>) -> bool {
    row_response(ui, row).clicked()
}

/// Draws a folder's `row`: a click opens it, a middle click opens it in a
/// new tab.
fn folder_click(ui: &mut Ui, row: Row<'_>, path: &std::path::Path) -> Option<Pick> {
    let response = row_response(ui, row);
    if response.middle_clicked() {
        Some(Pick::NewTab(path.to_path_buf()))
    } else if response.clicked() {
        Some(Pick::Folder(path.to_path_buf()))
    } else {
        None
    }
}

/// Draws `row`; its response, with the tooltip.
fn row_response(ui: &mut Ui, row: Row<'_>) -> egui::Response {
    let body = ui.text_style_height(&TextStyle::Body);
    // A drive: its name, the bar, then the free space.
    let height = if row.space.is_some() { 60.0 } else { 30.0 };
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    let visuals = ui.visuals().clone();
    let fill = if row.here {
        visuals.selection.bg_fill
    } else if response.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    let inner = rect.shrink2(Vec2::new(7.0, 1.0));
    ui.painter().rect_filled(inner, 4.0, fill);

    // The name row sits at the top of a drive's row, the bar below it.
    let line_height = if row.space.is_some() {
        26.0
    } else {
        inner.height()
    };
    let line = Rect::from_min_size(inner.min, Vec2::new(inner.width(), line_height));
    let icon_rect = Rect::from_center_size(
        Pos2::new(line.left() + 7.0 + body / 2.0, line.center().y),
        Vec2::splat(body),
    );
    let text_left = match (row.glyph.filter(|_| command_bar::have_icons()), row.icon) {
        (Some(g), _) => {
            ui.painter().text(
                icon_rect.center(),
                Align2::CENTER_CENTER,
                g,
                FontId::new(body * 0.75, egui::FontFamily::Name(ICON_FAMILY.into())),
                visuals.text_color(),
            );
            icon_rect.right() + 6.0
        }
        (None, Some(id)) => {
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            ui.painter().image(id, icon_rect, uv, Color32::WHITE);
            icon_rect.right() + 6.0
        }
        // Drives: no icon, as in the reference look.
        (None, None) => line.left() + 7.0,
    };
    let mut text_right = inner.right() - 6.0;
    if let Some(side) = row.side {
        let galley = one_line(ui, side, 80.0, visuals.weak_text_color());
        let at = Pos2::new(
            text_right - galley.size().x,
            line.center().y - galley.size().y / 2.0,
        );
        text_right = at.x - 8.0;
        ui.painter().galley(at, galley, visuals.weak_text_color());
    }
    let galley = one_line(ui, row.name, text_right - text_left, visuals.text_color());
    ui.painter().galley(
        Pos2::new(text_left, line.center().y - galley.size().y / 2.0),
        galley,
        visuals.text_color(),
    );

    if let Some(space) = row.space {
        let bar = Rect::from_min_max(
            Pos2::new(text_left, line.bottom() + 2.0),
            Pos2::new(inner.right() - 14.0, line.bottom() + 8.0),
        );
        let used = space.used();
        let track = crate::theme::control_line(&visuals);
        let ink = if used >= NEARLY_FULL {
            visuals.error_fg_color
        } else {
            visuals.selection.stroke.color
        };
        ui.painter().rect_filled(bar, 3.0, track);
        let mut full = bar;
        full.set_width(bar.width() * used);
        ui.painter().rect_filled(full, 3.0, ink);
        let free = format!(
            "{} free of {}",
            format::total(space.free),
            format::total(space.total)
        );
        ui.painter().text(
            Pos2::new(text_left, bar.bottom() + 10.0),
            Align2::LEFT_CENTER,
            free,
            TextStyle::Small.resolve(ui.style()),
            visuals.weak_text_color(),
        );
    }

    response.on_hover_text(row.tip)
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
