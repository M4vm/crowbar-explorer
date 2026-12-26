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
use crate::places::{DriveKind, Places, Space};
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
    /// Take a folder off Windows' Quick access (its context menu).
    Unpin(PathBuf),
    /// A disk not mounted yet, by its device: mount it, then open it.
    Mount(PathBuf),
    /// "What's eating my disk?", by the drive's root (its context menu).
    DiskMap(PathBuf),
    /// Empty a trash, by its folder (its context menu).
    EmptyTrash(PathBuf),
    /// Open Windows' Recycle Bin, in File Explorer.
    RecycleBin,
}

/// What the window shows, to highlight it.
#[derive(Clone, Copy)]
pub struct Shown<'a> {
    pub folder: &'a Path,
    /// The search, when results are shown.
    pub search: Option<&'a (String, Scope)>,
}

impl Shown<'_> {
    /// `path` is the folder shown: none is while results are.
    fn is(&self, path: &Path) -> bool {
        self.search.is_none() && same_path(path, self.folder)
    }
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
    let mut pick = None;
    let px = ui.text_style_height(&TextStyle::Body) * ui.ctx().pixels_per_point();
    let size = Size::for_px(px);
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            heading(ui, "Quick access", true);
            for place in &places.quick {
                let row = Row {
                    name: &place.name,
                    tip: place.path.display().to_string(),
                    here: shown.is(&place.path),
                    space: None,
                    icon: None,
                    glyph: Some(place_glyph(&place.path)),
                    side: None,
                };
                let response = row_response(ui, row);
                if let Some(p) = folder_pick(&response, &place.path) {
                    pick = Some(p);
                }
                if place.pinned {
                    response.context_menu(|ui| {
                        if ui.button("Unpin from Quick access").clicked() {
                            pick = Some(Pick::Unpin(place.path.clone()));
                            ui.close();
                        }
                    });
                }
            }
            for bin in &places.trash {
                let row = Row {
                    name: &bin.name,
                    tip: format!("{}\nRight-click to empty it", bin.path.display()),
                    here: shown.is(&bin.path),
                    space: None,
                    icon: None,
                    glyph: Some(glyph::DELETE),
                    side: None,
                };
                let response = row_response(ui, row);
                if let Some(p) = folder_pick(&response, &bin.path) {
                    pick = Some(p);
                }
                response.context_menu(|ui| {
                    if ui.button("Empty Trash").clicked() {
                        pick = Some(Pick::EmptyTrash(bin.path.clone()));
                        ui.close();
                    }
                });
            }
            if cfg!(windows) {
                let row = Row {
                    name: "Recycle Bin",
                    tip: "Opens in File Explorer".to_owned(),
                    here: false,
                    space: None,
                    icon: None,
                    glyph: Some(glyph::DELETE),
                    side: None,
                };
                if row_response(ui, row).clicked() {
                    pick = Some(Pick::RecycleBin);
                }
            }
            heading(ui, "This PC", false);
            for drive in &places.drives {
                let about = match drive.space {
                    Some(s) => format!(
                        "{} free of {}",
                        format::total(s.free),
                        format::total(s.total)
                    ),
                    None => drive.root.display().to_string(),
                };
                let tip = format!("{about}\nRight-click to see what's eating it");
                let row = Row {
                    name: &drive.title(),
                    tip,
                    here: shown.is(&drive.root),
                    space: drive.space,
                    icon: None,
                    glyph: Some(drive_glyph(drive.kind)),
                    side: None,
                };
                let response = row_response(ui, row);
                if let Some(p) = folder_pick(&response, &drive.root) {
                    pick = Some(p);
                }
                response.context_menu(|ui| {
                    ui.set_min_width(200.0);
                    if ui.button("What's eating my disk?").clicked() {
                        pick = Some(Pick::DiskMap(drive.root.clone()));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Open").clicked() {
                        pick = Some(Pick::Folder(drive.root.clone()));
                        ui.close();
                    }
                    if ui.button("Open in new tab").clicked() {
                        pick = Some(Pick::NewTab(drive.root.clone()));
                        ui.close();
                    }
                });
            }
            for disk in &places.unmounted {
                let row = Row {
                    name: &disk.name,
                    tip: format!(
                        "{}\nNot mounted: click to mount and open it",
                        disk.device.display()
                    ),
                    here: false,
                    space: None,
                    icon: None,
                    glyph: Some(drive_glyph(disk.kind)),
                    side: Some("mount"),
                };
                if item(ui, row) {
                    pick = Some(Pick::Mount(disk.device.clone()));
                }
            }
            if !saved.is_empty() {
                heading(ui, "Saved searches", false);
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
            heading(ui, "Activity", false);
            // Recent changes: one row, its files under it once opened.
            let open = recent_open(ui.ctx());
            let row = Row {
                name: "Recent changes",
                // Folded, the list is not asked for: nothing is known of it.
                tip: if !open {
                    "Show the files changed lately on the indexed drives".to_owned()
                } else if recent.is_empty() {
                    "Files changed lately on the indexed drives (none yet)".to_owned()
                } else {
                    "Hide the files changed lately".to_owned()
                },
                here: false,
                space: None,
                icon: None,
                glyph: Some(glyph::HISTORY),
                side: Some(if open { "\u{25B4}" } else { "\u{25BE}" }),
            };
            if item(ui, row) {
                ui.data_mut(|d| d.insert_temp(recent_id(), !open));
                ui.ctx().request_repaint();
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
            ui.add_space(12.0);
        });
    pick
}

fn recent_id() -> egui::Id {
    egui::Id::unique("recent changes open")
}

/// Whether the files under "Recent changes" are unfolded.
pub fn recent_open(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp(recent_id()).unwrap_or(false))
}

/// A section's name: small and muted, nearer its own rows (8) than the
/// section above (24; 12 for the first).
fn heading(ui: &mut Ui, text: &str, first: bool) {
    let above = if first { 12.0 } else { 24.0 };
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), above + 16.0 + 6.0),
        Sense::hover(),
    );
    ui.painter().text(
        Pos2::new(rect.left() + 20.0, rect.top() + above + 8.0),
        Align2::LEFT_CENTER,
        text,
        TextStyle::Small.resolve(ui.style()),
        crate::theme::muted(ui.visuals()),
    );
}

/// The Quick access folder's glyph, from the known folder its path ends in.
fn place_glyph(path: &Path) -> char {
    let home = crate::nav::home();
    if home.as_deref().is_some_and(|h| same_path(h, path)) {
        return glyph::HOME;
    }
    // Display only: the known folders keep their English folder names.
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match name.as_str() {
        "desktop" => glyph::DESKTOP,
        "downloads" => glyph::DOWNLOADS,
        "documents" => glyph::DOCUMENTS,
        "pictures" => glyph::PICTURES,
        "music" => glyph::MUSIC,
        "videos" => glyph::VIDEOS,
        _ => glyph::FOLDER,
    }
}

fn drive_glyph(kind: DriveKind) -> char {
    match kind {
        DriveKind::Removable => glyph::USB,
        DriveKind::Network => glyph::NETWORK_DRIVE,
        DriveKind::Optical => glyph::DISC,
        DriveKind::Fixed | DriveKind::Ram | DriveKind::Other => glyph::DRIVE,
    }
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

/// A click on a folder's row opens it, a middle click opens it in a new tab.
fn folder_pick(response: &egui::Response, path: &std::path::Path) -> Option<Pick> {
    if response.middle_clicked() {
        Some(Pick::NewTab(path.to_path_buf()))
    } else if response.clicked() {
        Some(Pick::Folder(path.to_path_buf()))
    } else {
        None
    }
}

/// Row height: 32, with a 2 gap; a drive adds its gauge under the name.
const ROW: f32 = 32.0;
const GAP: f32 = 2.0;

/// Draws `row`; its response, with the tooltip.
fn row_response(ui: &mut Ui, row: Row<'_>) -> egui::Response {
    let height = if row.space.is_some() { ROW + 12.0 } else { ROW };
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), height + GAP),
        Sense::click(),
    );
    let visuals = ui.visuals().clone();
    let muted = crate::theme::muted(&visuals);
    let inner = Rect::from_min_size(
        rect.min + Vec2::new(8.0, 0.0),
        Vec2::new(rect.width() - 16.0, height),
    );
    let fill = if row.here {
        visuals.selection.bg_fill
    } else if response.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    let painter = ui.painter();
    painter.rect_filled(inner, 6.0, fill);
    if row.here {
        // The mark of the place shown: the one accent in the pane.
        let mark = Rect::from_min_size(
            Pos2::new(inner.left(), inner.center().y - 8.0),
            Vec2::new(3.0, 16.0),
        );
        painter.rect_filled(mark, 1.5, crate::theme::accent(&visuals));
    }

    let line = Rect::from_min_size(inner.min, Vec2::new(inner.width(), ROW));
    let icon = Rect::from_center_size(
        Pos2::new(line.left() + 12.0 + 8.0, line.center().y),
        Vec2::splat(16.0),
    );
    let text_left = icon.right() + 10.0;
    match (row.glyph.filter(|_| command_bar::have_icons()), row.icon) {
        (Some(g), _) => {
            painter.text(
                icon.center(),
                Align2::CENTER_CENTER,
                g,
                FontId::new(16.0, egui::FontFamily::Name(ICON_FAMILY.into())),
                if row.here {
                    visuals.text_color()
                } else {
                    muted
                },
            );
        }
        (None, Some(id)) => {
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            painter.image(id, icon, uv, Color32::WHITE);
        }
        (None, None) => {}
    }
    let mut text_right = inner.right() - 10.0;
    let side = match (row.side, row.space) {
        (Some(side), _) => Some(side.to_owned()),
        // A drive's free space, in figures, beside its name.
        (None, Some(space)) => Some(format!("{} free", format::total(space.free))),
        (None, None) => None,
    };
    if let Some(side) = side {
        let galley = ui
            .painter()
            .layout_no_wrap(side, FontId::monospace(11.0), muted);
        let at = Pos2::new(
            text_right - galley.size().x,
            line.center().y - galley.size().y / 2.0,
        );
        text_right = at.x - 8.0;
        ui.painter().galley(at, galley, muted);
    }
    let galley = one_line(ui, row.name, text_right - text_left, visuals.text_color());
    ui.painter().galley(
        Pos2::new(text_left, line.center().y - galley.size().y / 2.0),
        galley,
        visuals.text_color(),
    );

    if let Some(space) = row.space {
        let bar = Rect::from_min_max(
            Pos2::new(text_left, line.bottom() - 2.0),
            Pos2::new(inner.right() - 10.0, line.bottom() + 2.0),
        );
        let used = space.used();
        let fill = if used >= NEARLY_FULL {
            visuals.error_fg_color
        } else {
            crate::theme::bar_fill(&visuals)
        };
        let track = crate::theme::control_line(&visuals).gamma_multiply(0.6);
        let surface = if row.here || response.hovered() {
            if row.here {
                visuals.selection.bg_fill
            } else {
                visuals.widgets.hovered.weak_bg_fill
            }
        } else {
            visuals.panel_fill
        };
        crate::ui::gauge(ui.painter(), bar, used, fill, track, surface);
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

    #[test]
    fn no_folder_is_marked_while_results_show() {
        let search = ("tax".to_owned(), Scope::AllDrives);
        let mut shown = Shown {
            folder: Path::new("/"),
            search: None,
        };
        assert!(shown.is(Path::new("/")));
        assert!(!shown.is(Path::new("/home")));
        shown.search = Some(&search);
        assert!(!shown.is(Path::new("/")));
        assert!(!shown.is(Path::new("/home")));
    }

    #[test]
    fn the_home_folder_has_its_own_icon() {
        let home = crate::nav::home().expect("tests run for a user");
        assert_eq!(place_glyph(&home), glyph::HOME);
        assert_eq!(place_glyph(&home.join("Music")), glyph::MUSIC);
        assert_eq!(place_glyph(&home.join("x")), glyph::FOLDER);
    }
}
