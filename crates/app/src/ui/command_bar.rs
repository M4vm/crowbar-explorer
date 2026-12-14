//! The slim command bar: Home, Share and View tabs, one row of buttons each.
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
    pub const NEW_FOLDER: char = '\u{E8F4}';
    pub const CUT: char = '\u{E8C6}';
    pub const COPY: char = '\u{E8C8}';
    pub const PASTE: char = '\u{E77F}';
    pub const RENAME: char = '\u{E8AC}';
    pub const DELETE: char = '\u{E74D}';
    pub const PROPERTIES: char = '\u{E946}';
    pub const SELECT_ALL: char = '\u{E8B3}';
    pub const SHARE: char = '\u{E72D}';
    pub const LINK: char = '\u{E71B}';
    pub const DETAILS: char = '\u{E8FD}';
    pub const LARGE_ICONS: char = '\u{E80A}';
    pub const MEDIUM_ICONS: char = '\u{ECA5}';
    pub const EXTRA_LARGE_ICONS: char = '\u{E91B}';
    pub const NAV_PANE: char = '\u{E90C}';
    pub const PREVIEW_PANE: char = '\u{E90D}';
    pub const COLOR: char = '\u{E790}';
    pub const BACK: char = '\u{E72B}';
    pub const FORWARD: char = '\u{E72A}';
    pub const UP: char = '\u{E74A}';
    pub const REFRESH: char = '\u{E72C}';
    pub const SAVE: char = '\u{E74E}';
    pub const SEARCH: char = '\u{E721}';
    pub const LOCK: char = '\u{E72E}';
    pub const EXTRACT: char = '\u{E896}';
    pub const MOVE_TO: char = '\u{E8DE}';
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Home,
    Share,
    View,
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
        Ask::SelectAll | Ask::View(_) | Ask::NavPane | Ask::PreviewPane | Ask::MaterialIcons => {
            true
        }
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
pub fn show(ui: &mut Ui, tab: &mut Tab, state: &State) -> Option<Ask> {
    let mut ask = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.spacing_mut().button_padding = egui::vec2(8.0, 4.0);
        for (each, name) in [
            (Tab::Home, "Home"),
            (Tab::Share, "Share"),
            (Tab::View, "View"),
        ] {
            let selected = *tab == each;
            let text = egui::RichText::new(name);
            let text = if selected { text.strong() } else { text };
            if ui.add(egui::Button::new(text).selected(selected)).clicked() {
                *tab = each;
            }
        }
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        let mut button = |ui: &mut Ui, glyph: char, name: &str, what: Ask, tip: &str| {
            let on = enabled(&what, state);
            let b = egui::Button::new(label(ui, glyph, name));
            if ui.add_enabled(on, b).on_hover_text(tip).clicked() {
                ask = Some(what);
            }
        };
        match tab {
            Tab::Home => {
                button(ui, glyph::NEW_FOLDER,
                    "New folder",
                    Ask::NewFolder,
                    "Ctrl+Shift+N",
                );
                ui.separator();
                button(ui, glyph::CUT, "Cut", Ask::Cut, "Ctrl+X");
                button(ui, glyph::COPY, "Copy", Ask::Copy, "Ctrl+C");
                button(ui, glyph::PASTE,
                    "Paste",
                    Ask::Paste,
                    "Ctrl+V",
                );
                button(ui, glyph::RENAME, "Rename", Ask::Rename, "F2");
                button(ui, glyph::DELETE, "Delete", Ask::Delete, "Del");
                ui.separator();
                button(ui, glyph::PROPERTIES,
                    "Properties",
                    Ask::Properties,
                    "Alt+Enter",
                );
                button(ui, glyph::SELECT_ALL,
                    "Select all",
                    Ask::SelectAll,
                    "Ctrl+A",
                );
                button(ui, glyph::LOCK,
                    "Who's using it",
                    Ask::WhoUses,
                    "The programs that have the selection open, to close them",
                );
                if state.split {
                    ui.separator();
                    button(ui, glyph::COPY,
                        "Copy to other pane",
                        Ask::ToOtherPane { moving: false },
                        "Shift+F5",
                    );
                    button(ui, glyph::MOVE_TO,
                        "Move to other pane",
                        Ask::ToOtherPane { moving: true },
                        "Shift+F6",
                    );
                }
                if state.in_archive || state.archive_selected {
                    button(ui, glyph::EXTRACT,
                        "Extract all",
                        Ask::ExtractAll,
                        "Unpack the archive into a new folder beside it",
                    );
                }
                if state.searching {
                    ui.separator();
                    button(ui, glyph::SAVE,
                        "Save search",
                        Ask::SaveSearch,
                        if state.search_saved {
                            "This search is in the navigation pane"
                        } else {
                            "Keep this search in the navigation pane (Ctrl+S)"
                        },
                    );
                }
            }
            Tab::Share => {
                button(ui, glyph::SHARE,
                    "Share",
                    Ask::Share,
                    "Windows' share window",
                );
                button(ui, glyph::LINK,
                    "Copy path",
                    Ask::CopyPath,
                    "Ctrl+Shift+C",
                );
            }
            Tab::View => {
                let views = [
                    (
                        View::Grid(grid::EXTRA_LARGE),
                        glyph::EXTRA_LARGE_ICONS,
                        "Extra large icons",
                    ),
                    (View::Grid(grid::LARGE), glyph::LARGE_ICONS, "Large icons"),
                    (
                        View::Grid(grid::MEDIUM),
                        glyph::MEDIUM_ICONS,
                        "Medium icons",
                    ),
                    (View::Details, glyph::DETAILS, "Details"),
                ];
                for (view, g, name) in views {
                    let b = egui::Button::new(label(ui, g, name)).selected(state.view == view);
                    if ui.add(b).clicked() {
                        ask = Some(Ask::View(view));
                    }
                }
                ui.separator();
                let panes = [
                    (
                        state.nav_pane,
                        glyph::NAV_PANE,
                        "Navigation pane",
                        Ask::NavPane,
                        "",
                    ),
                    (
                        state.preview_pane,
                        glyph::PREVIEW_PANE,
                        "Preview pane",
                        Ask::PreviewPane,
                        "Alt+P",
                    ),
                    (
                        state.material_icons,
                        glyph::COLOR,
                        "Material icons",
                        Ask::MaterialIcons,
                        "Icons for each file type and folder name (Material Icon Theme); off: Windows' icons",
                    ),
                ];
                for (on, g, name, what, tip) in panes {
                    let b = egui::Button::new(label(ui, g, name)).selected(on);
                    let r = ui.add(b);
                    let r = if tip.is_empty() {
                        r
                    } else {
                        r.on_hover_text(tip)
                    };
                    if r.clicked() {
                        ask = Some(what);
                    }
                }
            }
        }
    });
    ask
}
