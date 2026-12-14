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
    pub const SEARCH: char = '\u{E721}';
    pub const PALETTE: char = '\u{E756}';
    pub const DUAL_PANE: char = '\u{E89A}';
    pub const STAR: char = '\u{E735}';
    pub const HISTORY: char = '\u{E81C}';
}

/// What a button asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ask {
    NewFolder,
    Cut,
    Copy,
    Paste,
    Rename,
    Delete,
    Properties,
    SelectAll,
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
}

/// Whether `ask` can be used now: the buttons and the command palette
/// agree.
pub fn enabled(ask: &Ask, state: &State) -> bool {
    let any = state.selected > 0;
    let writable = !state.in_archive;
    match ask {
        Ask::NewFolder => state.in_folder && writable,
        Ask::Cut | Ask::Rename | Ask::Delete | Ask::Share | Ask::WhoUses | Ask::BatchRename => {
            any && writable
        }
        Ask::Copy | Ask::CopyPath => any,
        Ask::Paste => state.in_folder && state.can_paste && writable,
        Ask::Properties => (any || state.in_folder) && writable,
        Ask::ExtractAll => state.in_archive || state.archive_selected,
        // Out of an archive only by copying the selection (Ctrl+C).
        Ask::ToOtherPane { .. } => any && state.split && writable,
        Ask::SaveSearch => state.searching && !state.search_saved,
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
        ui.spacing_mut().button_padding = egui::vec2(10.0, 7.0);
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
        let mut button = |ui: &mut Ui, name: &str, what: Ask, tip: &str| {
            let on = enabled(&what, state);
            if ui
                .add_enabled(on, egui::Button::new(name))
                .on_hover_text(tip)
                .clicked()
            {
                ask = Some(what);
            }
        };
        button(ui, "New folder", Ask::NewFolder, "Ctrl+Shift+N");
        button(ui, "Cut", Ask::Cut, "Ctrl+X");
        button(ui, "Copy", Ask::Copy, "Ctrl+C");
        button(ui, "Paste", Ask::Paste, "Ctrl+V");
        button(ui, "Rename", Ask::Rename, "F2");
        button(ui, "Delete", Ask::Delete, "Del");
        // What only makes sense now, after the everyday commands.
        if state.in_archive || state.archive_selected {
            button(
                ui,
                "Extract all",
                Ask::ExtractAll,
                "Unpack the archive into a new folder beside it",
            );
        }
        if state.searching {
            let tip = if state.search_saved {
                "This search is in the navigation pane"
            } else {
                "Keep this search in the navigation pane (Ctrl+S)"
            };
            button(ui, "Save search", Ask::SaveSearch, tip);
        }
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.add_space(4.0);
            let framed = |ui: &mut Ui, g: char, name: &str, keys: &str, on: bool| {
                let text = keyed_label(ui, g, name, keys);
                let stroke = egui::Stroke::new(1.0, crate::theme::control_line(ui.visuals()));
                ui.add(egui::Button::new(text).stroke(stroke).selected(on))
            };
            let split = framed(ui, glyph::DUAL_PANE, "Dual pane", "F3", state.split)
                .on_hover_text("Two folders side by side");
            if split.clicked() {
                ask = Some(Ask::DualPane);
            }
            let palette = framed(ui, glyph::PALETTE, "Command palette", "Ctrl+P", false)
                .on_hover_text("Every command, by name");
            if palette.clicked() {
                ask = Some(Ask::Palette);
            }
        });
    });
    ask
}

/// `glyph`, `label`, then `keys` in the weak colour.
fn keyed_label(ui: &Ui, glyph: char, label: &str, keys: &str) -> egui::WidgetText {
    let mut job = match self::label(ui, glyph, label) {
        egui::WidgetText::LayoutJob(job) => (*job).clone(),
        _ => LayoutJob::default(),
    };
    job.append(
        keys,
        8.0,
        TextFormat {
            font_id: TextStyle::Body.resolve(ui.style()),
            color: ui.visuals().weak_text_color(),
            valign: Align::Center,
            ..Default::default()
        },
    );
    job.into()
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

/// One command in a menu, its keys on the right; true when picked.
fn menu_item(ui: &mut Ui, state: &State, what: Ask, name: &str, keys: &str) -> bool {
    let on = enabled(&what, state);
    let picked = ui
        .add_enabled(on, egui::Button::new(name).shortcut_text(keys))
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
    ];
    for (view, name, keys) in views {
        let b = egui::Button::new(name)
            .shortcut_text(keys)
            .selected(state.view == view);
        if ui.add(b).clicked() {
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
        let b = egui::Button::new(name).shortcut_text(keys).selected(on);
        let r = ui.add(b);
        let r = if what == Ask::MaterialIcons {
            r.on_hover_text(
                "Icons for each file type and folder name (Material Icon Theme); off: Windows' icons",
            )
        } else {
            r
        };
        if r.clicked() {
            ask = Some(what);
            ui.close();
        }
    }
    ask
}
