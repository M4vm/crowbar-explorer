//! The slim command bar: Home, Share and View menus, the everyday file
//! commands, and on the right the command palette and the dual-pane switch.
//!
//! Icons come from Windows' own icon font (Segoe Fluent Icons on Windows 11,
//! Segoe MDL2 Assets on Windows 10) when it was loaded; buttons are text
//! only without it.

use std::sync::atomic::{AtomicBool, Ordering};

use egui::text::{LayoutJob, TextFormat};
use egui::{Align, Color32, FontFamily, FontId, TextStyle, Ui};

use crate::app::View;
use crate::ui::grid;

/// The font family name the icon font is installed under.
pub const ICON_FAMILY: &str = "icons";

static HAVE_ICONS: AtomicBool = AtomicBool::new(false);

/// Called once the icon font is installed.
pub fn icons_installed() {
    HAVE_ICONS.store(true, Ordering::Relaxed);
}

/// The icon font is there.
pub fn have_icons() -> bool {
    HAVE_ICONS.load(Ordering::Relaxed)
}

/// Glyphs of Segoe Fluent Icons / Segoe MDL2 Assets (same code points).
pub mod glyph {
    pub const CUT: char = '\u{E8C6}';
    pub const COPY: char = '\u{E8C8}';
    pub const BACK: char = '\u{E72B}';
    pub const FORWARD: char = '\u{E72A}';
    pub const UP: char = '\u{E74A}';
    pub const DELETE: char = '\u{E74D}';
    pub const SEARCH: char = '\u{E721}';
    pub const PALETTE: char = '\u{E756}';
    pub const DUAL_PANE: char = '\u{E89A}';
    pub const MORE: char = '\u{E712}';
    pub const HISTORY: char = '\u{E81C}';
    pub const HOME: char = '\u{E80F}';
    pub const DESKTOP: char = '\u{E7F4}';
    pub const DOWNLOADS: char = '\u{E896}';
    pub const DOCUMENTS: char = '\u{E8A5}';
    pub const PICTURES: char = '\u{E8B9}';
    pub const MUSIC: char = '\u{E8D6}';
    pub const VIDEOS: char = '\u{E714}';
    pub const FOLDER: char = '\u{E8B7}';
    pub const DRIVE: char = '\u{EDA2}';
    pub const USB: char = '\u{E88E}';
    pub const NETWORK_DRIVE: char = '\u{E8CE}';
    pub const DISC: char = '\u{E958}';
}

/// What a button asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ask {
    /// Take the last file operation back (Ctrl+Z).
    Undo,
    /// Do the last undone one again (Ctrl+Y).
    Redo,
    NewFolder,
    Cut,
    Copy,
    Paste,
    Rename,
    Delete,
    Properties,
    SelectAll,
    #[cfg_attr(not(windows), allow(dead_code))] // Windows' share window.
    Share,
    CopyPath,
    View(View),
    NavPane,
    PreviewPane,
    MaterialIcons,
    /// Keep the search shown in the nav pane.
    SaveSearch,
    /// The programs using the selection.
    WhoUses,
    /// Rename the selection by rules.
    BatchRename,
    /// Unpack the archive shown, or the archives selected, beside them.
    ExtractAll,
    /// Copy (or move) the selection into the other pane's folder.
    ToOtherPane {
        moving: bool,
    },
    /// Open the command palette.
    Palette,
    /// Split the view in two panes, or back to one (F3).
    DualPane,
    /// Open folders, drives and Win+E in Crowbar, or in File Explorer
    /// again (explorer_switch.rs).
    ExplorerDefault,
    /// The folder shown, or the one item selected, in File Explorer.
    OpenInExplorer,
    /// Put the selected items in the trash back where they were.
    PutBack,
    /// Delete everything in the trash for good (asks first).
    EmptyTrash,
}

/// What can be used right now.
pub struct State {
    /// Items are selected.
    pub selected: usize,
    /// The clipboard holds files.
    pub can_paste: bool,
    /// A folder is shown (not search results).
    pub in_folder: bool,
    pub view: View,
    pub nav_pane: bool,
    pub preview_pane: bool,
    /// Material icons instead of the shell's.
    pub material_icons: bool,
    /// Search results are shown, and whether that search is saved.
    pub searching: bool,
    pub search_saved: bool,
    /// The folder shown is an archive (or in one): read-only.
    pub in_archive: bool,
    /// An archive file is among the selected items.
    pub archive_selected: bool,
    /// The view is split in two panes.
    pub split: bool,
    /// What Ctrl+Z and Ctrl+Y would take back or do again: "rename"...
    pub undo: Option<&'static str>,
    pub redo: Option<&'static str>,
    /// Whether folders open in Crowbar: `None` until known (then the
    /// entries do not show).
    pub explorer_default: Option<bool>,
    /// The registry is being changed.
    pub explorer_busy: bool,
    /// The folder shown is a trash, or in one.
    pub in_trash: bool,
    /// It is a trash itself: its items can be put back.
    pub trash_shown: bool,
    /// There is a trash the app can empty.
    pub has_trash: bool,
}

/// Whether `ask` can be used now: the buttons and the command palette
/// agree.
pub fn enabled(ask: &Ask, state: &State) -> bool {
    let any = state.selected > 0;
    let writable = !state.in_archive;
    // Nothing is made or renamed in the trash: it keeps a record of each item.
    let editable = writable && !state.in_trash;
    match ask {
        Ask::Undo => state.undo.is_some(),
        Ask::Redo => state.redo.is_some(),
        Ask::NewFolder => state.in_folder && editable,
        Ask::Cut | Ask::Rename | Ask::BatchRename => any && editable,
        Ask::Delete | Ask::Share | Ask::WhoUses => any && writable,
        Ask::PutBack => any && state.trash_shown,
        Ask::EmptyTrash => state.has_trash,
        // Windows' bin: see `refuse_in_bin`.
        Ask::Copy => any && !(cfg!(windows) && state.in_trash),
        Ask::CopyPath => any,
        Ask::Paste => state.in_folder && state.can_paste && editable,
        Ask::Properties => (any || state.in_folder) && writable,
        Ask::ExtractAll => state.in_archive || state.archive_selected,
        // Out of an archive only by copying the selection (Ctrl+C).
        Ask::ToOtherPane { moving } => {
            any && state.split && if *moving { editable } else { writable }
        }
        Ask::SaveSearch => state.searching && !state.search_saved,
        Ask::ExplorerDefault => state.explorer_default.is_some() && !state.explorer_busy,
        // An archive's insides are Crowbar's own: Explorer shows its file.
        Ask::OpenInExplorer => cfg!(windows) && state.explorer_default.is_some() && state.in_folder,
        // There is one of folders on a disk only.
        Ask::View(View::Map) => state.in_folder && writable,
        Ask::SelectAll
        | Ask::View(_)
        | Ask::NavPane
        | Ask::PreviewPane
        | Ask::MaterialIcons
        | Ask::Palette
        | Ask::DualPane => true,
    }
}

/// `glyph` then `label`, the glyph in the icon font; colours follow the
/// button's state (placeholder colour).
pub fn label(ui: &Ui, glyph: char, label: &str) -> egui::WidgetText {
    let body = TextStyle::Body.resolve(ui.style());
    let mut job = LayoutJob::default();
    if HAVE_ICONS.load(Ordering::Relaxed) {
        job.append(
            &glyph.to_string(),
            0.0,
            TextFormat {
                font_id: FontId::new(body.size, FontFamily::Name(ICON_FAMILY.into())),
                color: Color32::PLACEHOLDER,
                valign: Align::Center,
                ..Default::default()
            },
        );
    }
    if !label.is_empty() {
        let gap = if job.is_empty() { 0.0 } else { 7.0 };
        job.append(
            label,
            gap,
            TextFormat {
                font_id: body,
                color: Color32::PLACEHOLDER,
                valign: Align::Center,
                ..Default::default()
            },
        );
    }
    job.into()
}

/// An icon alone, or `fallback` text without the icon font.
pub fn icon(ui: &Ui, glyph: char, fallback: &str) -> egui::WidgetText {
    if HAVE_ICONS.load(Ordering::Relaxed) {
        label(ui, glyph, "")
    } else {
        fallback.into()
    }
}

/// Draws the bar; what was clicked, if anything.
pub fn show(ui: &mut Ui, state: &State) -> Option<Ask> {
    let mut ask = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.spacing_mut().button_padding = egui::vec2(12.0, 8.0);
        ui.add_space(4.0);
        let menu = |name: &str| format!("{name}  \u{25BE}");
        ui.menu_button(menu("Home"), |ui| {
            roomy(ui);
            if let Some(a) = home_menu(ui, state) {
                ask = Some(a);
            }
        });
        ui.menu_button(menu("Share"), |ui| {
            roomy(ui);
            let items = [
                #[cfg(windows)]
                (Ask::Share, "Share", "Windows' share window"),
                (Ask::CopyPath, "Copy path", "Ctrl+Shift+C"),
            ];
            for (what, name, keys) in items {
                if menu_item(ui, state, what, name, keys) {
                    ask = Some(what);
                }
            }
        });
        ui.menu_button(menu("View"), |ui| {
            roomy(ui);
            if let Some(a) = view_menu(ui, state) {
                ask = Some(a);
            }
        });
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);
        // The everyday commands, then what only makes sense now.
        let mut actions: Vec<(&str, Ask, &str, &str)> = vec![
            ("New folder", Ask::NewFolder, "Ctrl+Shift+N", "Ctrl+Shift+N"),
            ("Cut", Ask::Cut, "Ctrl+X", "Ctrl+X"),
            ("Copy", Ask::Copy, "Ctrl+C", "Ctrl+C"),
            ("Paste", Ask::Paste, "Ctrl+V", "Ctrl+V"),
            ("Rename", Ask::Rename, "F2", "F2"),
            ("Delete", Ask::Delete, "Del", "Del"),
        ];
        if state.trash_shown {
            actions.push((
                "Restore",
                Ask::PutBack,
                "Put the selected items back where they were",
                "",
            ));
            actions.push((
                crate::ui::trash::EMPTY,
                Ask::EmptyTrash,
                "Delete everything in it for good",
                "",
            ));
        }
        if state.in_archive || state.archive_selected {
            actions.push((
                "Extract all",
                Ask::ExtractAll,
                "Unpack the archive into a new folder beside it",
                "",
            ));
        }
        if state.searching {
            let tip = if state.search_saved {
                "This search is in the navigation pane"
            } else {
                "Keep this search in the navigation pane (Ctrl+S)"
            };
            actions.push(("Save search", Ask::SaveSearch, tip, "Ctrl+S"));
        }
        let widths: Vec<f32> = actions
            .iter()
            .map(|(name, ..)| text_width(ui, name) + 24.0 + 2.0)
            .collect();
        let fit = fold(ui, ui.available_width(), &widths);
        let (shown, folded) = actions.split_at(fit.buttons);
        for &(name, what, tip, _) in shown {
            let on = enabled(&what, state);
            if ui
                .add_enabled(on, egui::Button::new(name))
                .on_hover_text(tip)
                .clicked()
            {
                ask = Some(what);
            }
        }
        if !folded.is_empty() {
            let more = ui
                .menu_button(more_label(ui), |ui| {
                    roomy(ui);
                    for &(name, what, _, keys) in folded {
                        if menu_item(ui, state, what, name, keys) {
                            ask = Some(what);
                        }
                    }
                })
                .response;
            more.on_hover_text("More commands");
        }
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.add_space(4.0);
            let split = framed(
                ui,
                glyph::DUAL_PANE,
                "Dual pane",
                "F3",
                state.split,
                fit.look,
            )
            .on_hover_text("Two folders side by side (F3)");
            if split.clicked() {
                ask = Some(Ask::DualPane);
            }
            let palette = framed(
                ui,
                glyph::PALETTE,
                "Command palette",
                "Ctrl+P",
                false,
                fit.look,
            )
            .on_hover_text("Every command, by name (Ctrl+P)");
            if palette.clicked() {
                ask = Some(Ask::Palette);
            }
        });
    });
    ask
}

/// How much the two framed buttons on the right show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    /// Glyph, name and keycap.
    Full,
    /// Glyph and name.
    Named,
    /// The glyph alone (the name and keys are on its tip).
    Glyph,
}

/// How the bar fits its width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fit {
    look: Look,
    /// The commands shown as buttons; the rest go in the "More" menu.
    buttons: usize,
}

/// The "More" menu's button, about this wide.
const MORE_WIDTH: f32 = 40.0;

/// Folds the bar into `room`: first the right buttons lose their keys,
/// then their names; then the commands, from the last, go into "More".
fn fit_bar(room: f32, buttons: &[f32], right: [f32; 3]) -> Fit {
    let all: f32 = buttons.iter().sum();
    for (look, width) in [Look::Full, Look::Named, Look::Glyph]
        .into_iter()
        .zip(right)
    {
        if all + width <= room {
            return Fit {
                look,
                buttons: buttons.len(),
            };
        }
    }
    let mut used = MORE_WIDTH + right[2];
    let mut shown = 0;
    for w in buttons {
        if used + w > room {
            break;
        }
        used += w;
        shown += 1;
    }
    Fit {
        look: Look::Glyph,
        buttons: shown,
    }
}

/// `fit_bar` for this bar: the right buttons measured in each look.
fn fold(ui: &Ui, room: f32, buttons: &[f32]) -> Fit {
    // Each look's two buttons, their gap and the margins.
    let right = [Look::Full, Look::Named, Look::Glyph].map(|look| {
        framed_width(ui, "Dual pane", "F3", look)
            + framed_width(ui, "Command palette", "Ctrl+P", look)
            + 8.0
            + 4.0
            + 16.0
    });
    fit_bar(room, buttons, right)
}

/// The "More" menu's label: an ellipsis glyph.
fn more_label(ui: &Ui) -> egui::WidgetText {
    if have_icons() {
        label(ui, glyph::MORE, "")
    } else {
        "\u{22EF}".into()
    }
}

fn text_width(ui: &Ui, text: &str) -> f32 {
    let font = TextStyle::Button.resolve(ui.style());
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER)
        .size()
        .x
}

/// The width `framed` takes for `name` and `keys` in `look`.
fn framed_width(ui: &Ui, name: &str, keys: &str, look: Look) -> f32 {
    // The same label the button lays out (the glyph is the same width for
    // either button).
    let named = label(ui, glyph::PALETTE, name)
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Button,
        )
        .size()
        .x;
    match look {
        Look::Full => 12.0 + named + 12.0 + crate::ui::keycap_width(ui, keys) + 8.0,
        Look::Named => 12.0 + named + 12.0,
        Look::Glyph if have_icons() => 32.0,
        // No icon font: a short name instead.
        Look::Glyph => 12.0 + text_width(ui, short_name(name)) + 12.0,
    }
}

/// The name a button keeps when there is no room and no icon font.
fn short_name(name: &str) -> &str {
    match name {
        "Command palette" => "Palette",
        "Dual pane" => "Dual",
        other => other,
    }
}

/// A framed button in `look`.
fn framed(
    ui: &mut Ui,
    glyph: char,
    name: &str,
    keys: &str,
    on: bool,
    look: Look,
) -> egui::Response {
    match look {
        Look::Full => keyed_button(ui, glyph, name, Some(keys), on),
        Look::Named => keyed_button(ui, glyph, name, None, on),
        Look::Glyph if have_icons() => keyed_button(ui, glyph, "", None, on),
        Look::Glyph => keyed_button(ui, glyph, short_name(name), None, on),
    }
}

/// A framed button: `glyph` and `name`, then its `keys` as a keycap (if
/// any). A glyph alone makes a square.
fn keyed_button(
    ui: &mut Ui,
    glyph: char,
    name: &str,
    keys: Option<&str>,
    on: bool,
) -> egui::Response {
    let galley = label(ui, glyph, name).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Button,
    );
    let key_width = keys.map_or(0.0, |k| crate::ui::keycap_width(ui, k) + 8.0);
    let width = if name.is_empty() {
        32.0
    } else {
        12.0 + galley.size().x + 12.0 + key_width
    };
    let size = egui::vec2(width, 32.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let visuals = ui.visuals();
    let fill = if on {
        visuals.selection.bg_fill
    } else if response.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, fill);
    painter.rect_stroke(
        rect,
        6.0,
        egui::Stroke::new(1.0, crate::theme::control_line(visuals)),
        egui::StrokeKind::Inside,
    );
    let left = if name.is_empty() {
        rect.center().x - galley.size().x / 2.0
    } else {
        rect.left() + 12.0
    };
    let text_at = egui::pos2(left, rect.center().y - galley.size().y / 2.0);
    painter.galley(text_at, galley, visuals.text_color());
    if let Some(keys) = keys {
        let width = crate::ui::keycap_width(ui, keys);
        crate::ui::keycap(ui, rect.right() - 8.0 - width, rect.center().y, keys);
    }
    response
}

/// A menu's rows: tall enough to aim at, with a gap between them.
fn roomy(ui: &mut Ui) {
    let spacing = ui.spacing_mut();
    spacing.button_padding = egui::vec2(12.0, 8.0);
    spacing.item_spacing.y = 3.0;
    ui.set_min_width(240.0);
}

/// A line between groups of a menu, with room on both sides.
fn group_line(ui: &mut Ui) {
    ui.add(egui::Separator::default().spacing(14.0));
}

/// A menu's keys: small mono figures in the muted colour.
fn shortcut(keys: &str) -> egui::RichText {
    egui::RichText::new(keys).font(FontId::monospace(11.0))
}

/// One command in a menu, its keys on the right; true when picked.
fn menu_item(ui: &mut Ui, state: &State, what: Ask, name: &str, keys: &str) -> bool {
    let on = enabled(&what, state);
    let picked = ui
        .add_enabled(on, egui::Button::new(name).shortcut_text(shortcut(keys)))
        .clicked();
    if picked {
        ui.close();
    }
    picked
}

fn home_menu(ui: &mut Ui, state: &State) -> Option<Ask> {
    let mut ask = None;
    let mut item = |ui: &mut Ui, what: Ask, name: &str, keys: &str| {
        if menu_item(ui, state, what, name, keys) {
            ask = Some(what);
        }
    };
    let undo = state
        .undo
        .map_or("Undo".to_owned(), |what| format!("Undo {what}"));
    let redo = state
        .redo
        .map_or("Redo".to_owned(), |what| format!("Redo {what}"));
    item(ui, Ask::Undo, &undo, "Ctrl+Z");
    item(ui, Ask::Redo, &redo, "Ctrl+Y");
    group_line(ui);
    item(ui, Ask::NewFolder, "New folder", "Ctrl+Shift+N");
    group_line(ui);
    item(ui, Ask::Cut, "Cut", "Ctrl+X");
    item(ui, Ask::Copy, "Copy", "Ctrl+C");
    item(ui, Ask::Paste, "Paste", "Ctrl+V");
    item(ui, Ask::Rename, "Rename", "F2");
    item(ui, Ask::BatchRename, "Rename by rules", "");
    item(ui, Ask::Delete, "Delete", "Del");
    group_line(ui);
    item(ui, Ask::Properties, "Properties", "Alt+Enter");
    item(ui, Ask::SelectAll, "Select all", "Ctrl+A");
    item(ui, Ask::WhoUses, "Who's using it", "");
    if state.split {
        group_line(ui);
        item(
            ui,
            Ask::ToOtherPane { moving: false },
            "Copy to other pane",
            "Shift+F5",
        );
        item(
            ui,
            Ask::ToOtherPane { moving: true },
            "Move to other pane",
            "Shift+F6",
        );
    }
    if state.in_archive || state.archive_selected {
        group_line(ui);
        item(ui, Ask::ExtractAll, "Extract all", "");
    }
    if state.searching {
        group_line(ui);
        item(ui, Ask::SaveSearch, "Save search", "Ctrl+S");
    }
    ask
}

fn view_menu(ui: &mut Ui, state: &State) -> Option<Ask> {
    let mut ask = None;
    let views = [
        (
            View::Grid(grid::EXTRA_LARGE),
            "Extra large icons",
            "Ctrl+Shift+1",
        ),
        (View::Grid(grid::LARGE), "Large icons", "Ctrl+Shift+2"),
        (View::Grid(grid::MEDIUM), "Medium icons", "Ctrl+Shift+3"),
        (View::Details, "Details", "Ctrl+Shift+6"),
        (View::Map, "Size map", "Ctrl+Shift+7"),
    ];
    for (view, name, keys) in views {
        let b = egui::Button::new(name)
            .shortcut_text(shortcut(keys))
            .selected(state.view == view);
        if ui
            .add_enabled(enabled(&Ask::View(view), state), b)
            .clicked()
        {
            ask = Some(Ask::View(view));
            ui.close();
        }
    }
    group_line(ui);
    let panes = [
        (state.nav_pane, "Navigation pane", Ask::NavPane, ""),
        (
            state.preview_pane,
            "Preview pane",
            Ask::PreviewPane,
            "Alt+P",
        ),
        (state.split, "Dual pane", Ask::DualPane, "F3"),
        (
            state.material_icons,
            "Material icons",
            Ask::MaterialIcons,
            "",
        ),
    ];
    for (on, name, what, keys) in panes {
        let b = egui::Button::new(name)
            .shortcut_text(shortcut(keys))
            .selected(on);
        let r = ui.add(b);
        let r = if what == Ask::MaterialIcons {
            r.on_hover_text(
                if cfg!(windows) {
                    "Icons for each file type and folder name (Material Icon Theme); off: Windows' icons"
                } else {
                    "Icons for each file type and folder name (Material Icon Theme); off: the desktop's icons"
                },
            )
        } else {
            r
        };
        if r.clicked() {
            ask = Some(what);
            ui.close();
        }
    }
    if let Some(on) = state.explorer_default {
        group_line(ui);
        let b = egui::Button::new("Open folders in Crowbar").selected(on);
        let r = ui
            .add_enabled(enabled(&Ask::ExplorerDefault, state), b)
            .on_hover_text(if cfg!(windows) {
                "Win+E, and folders and drives opened from the desktop or other programs, \
                 open in Crowbar instead of File Explorer"
            } else {
                "Folders opened from the desktop or other programs, and \"Show in folder\" \
                 in browsers, open in Crowbar"
            });
        if r.clicked() {
            ask = Some(Ask::ExplorerDefault);
            ui.close();
        }
        if cfg!(windows) && menu_item(ui, state, Ask::OpenInExplorer, "Open in File Explorer", "") {
            ask = Some(Ask::OpenInExplorer);
        }
    }
    ask
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUTTONS: [f32; 4] = [100.0, 50.0, 50.0, 60.0]; // 260 in all
    const RIGHT: [f32; 3] = [300.0, 200.0, 100.0];

    #[test]
    fn wide_bars_show_everything() {
        let fit = fit_bar(1000.0, &BUTTONS, RIGHT);
        assert_eq!(
            fit,
            Fit {
                look: Look::Full,
                buttons: 4
            }
        );
    }

    #[test]
    fn the_right_buttons_shrink_first() {
        assert_eq!(fit_bar(500.0, &BUTTONS, RIGHT).look, Look::Named);
        assert_eq!(fit_bar(400.0, &BUTTONS, RIGHT).look, Look::Glyph);
        assert_eq!(fit_bar(400.0, &BUTTONS, RIGHT).buttons, 4);
    }

    #[test]
    fn then_commands_fold_from_the_last() {
        // 40 for More and 100 on the right leave 210: the first three.
        let fit = fit_bar(350.0, &BUTTONS, RIGHT);
        assert_eq!(
            fit,
            Fit {
                look: Look::Glyph,
                buttons: 3
            }
        );
        // No room at all: everything is in More.
        assert_eq!(fit_bar(100.0, &BUTTONS, RIGHT).buttons, 0);
    }
}
