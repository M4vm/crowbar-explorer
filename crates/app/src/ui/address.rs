//! Toolbar and address bar: back/forward/up, breadcrumbs, and an edit mode
//! for typing a path (click the empty part of the bar, Ctrl+L or Alt+D).
//! Refresh is F5 (and the palette).

use crate::nav::{crumbs, parse_typed_path, Crumb};
use crate::ui::command_bar::glyph;
use egui::text::{CCursor, CCursorRange};
use egui::{
    Button, Key, RichText, Sense, Stroke, TextEdit, TextStyle, TextWrapMode, Ui, Vec2, WidgetText,
};
use std::path::{Path, PathBuf};

/// What the user asked for in the toolbar or address bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavCommand {
    Back,
    Forward,
    Up,
    Refresh,
    Go(PathBuf),
}

/// Which toolbar buttons can be used right now.
pub struct NavState {
    pub can_back: bool,
    pub can_forward: bool,
    pub can_up: bool,
}

#[derive(Default)]
pub struct AddressBar {
    editing: bool,
    text: String,
    /// The text editing started with, to tell whether the user changed it.
    original: String,
    /// Focus the text field (and select all) on the next frame.
    focus_next: bool,
}

impl AddressBar {
    /// Switches to edit mode with the current path selected.
    pub fn start_editing(&mut self, current: &Path) {
        self.editing = true;
        // Display text; on Enter it is parsed back into a path.
        self.text = current.display().to_string();
        self.original = self.text.clone();
        self.focus_next = true;
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    /// Draws the toolbar row, leaving `trailing_width` at the right end for
    /// `trailing` (the search box). Returns a command if the user gave one.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        current: &Path,
        state: &NavState,
        trailing_width: f32,
        trailing: impl FnOnce(&mut Ui),
    ) -> Option<NavCommand> {
        let mut command = None;
        let height = 32.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let button = |ui: &mut Ui, enabled: bool, glyph: (char, &str), tip: &str| {
                let text = crate::ui::command_bar::icon(ui, glyph.0, glyph.1);
                ui.add_enabled(
                    enabled,
                    Button::new(text)
                        .frame(false)
                        .min_size(Vec2::new(38.0, height)),
                )
                .on_hover_text(tip)
                .clicked()
            };
            if button(
                ui,
                state.can_back,
                (glyph::BACK, "\u{2190}"),
                "Back (Alt+Left)",
            ) {
                command = Some(NavCommand::Back);
            }
            if button(
                ui,
                state.can_forward,
                (glyph::FORWARD, "\u{2192}"),
                "Forward (Alt+Right)",
            ) {
                command = Some(NavCommand::Forward);
            }
            if button(ui, state.can_up, (glyph::UP, "\u{2191}"), "Up (Alt+Up)") {
                command = Some(NavCommand::Up);
            }
            ui.add_space(4.0);
            let gap = 8.0;
            let bar_width = (ui.available_width() - trailing_width - gap).max(100.0);
            if let Some(c) = self.bar(ui, current, Vec2::new(bar_width, height)) {
                command = Some(c);
            }
            ui.add_space(gap - ui.spacing().item_spacing.x);
            trailing(ui);
        });
        command
    }

    fn bar(&mut self, ui: &mut Ui, current: &Path, size: Vec2) -> Option<NavCommand> {
        let (rect, background) = ui.allocate_exact_size(size, Sense::click());
        let visuals = ui.visuals();
        let stroke = if self.editing {
            Stroke::new(1.5, crate::theme::accent(visuals))
        } else {
            Stroke::new(1.0, crate::theme::control_line(visuals))
        };
        ui.painter().rect(
            rect,
            4.0,
            visuals.extreme_bg_color,
            stroke,
            egui::StrokeKind::Inside,
        );
        let inner = rect.shrink2(Vec2::new(8.0, 2.0));
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        child.set_clip_rect(inner);
        if self.editing {
            self.edit_field(&mut child, current)
        } else {
            if background.clicked() {
                self.start_editing(current);
            }
            breadcrumbs(&mut child, current)
        }
    }

    fn edit_field(&mut self, ui: &mut Ui, current: &Path) -> Option<NavCommand> {
        let mut output = TextEdit::singleline(&mut self.text)
            .frame(egui::Frame::NONE)
            .align(egui::Align2::LEFT_CENTER)
            .desired_width(f32::INFINITY)
            .show(ui);
        if std::mem::take(&mut self.focus_next) {
            let all = CCursorRange::two(CCursor::new(0), CCursor::new(self.text.chars().count()));
            output.state.cursor.set_char_range(Some(all));
            output.state.store(ui.ctx(), output.response.response.id);
            output.response.response.request_focus();
            return None;
        }
        let response = output.response.response;
        if response.lost_focus() {
            self.editing = false;
            let entered = ui.input(|i| i.key_pressed(Key::Enter));
            if entered {
                return typed_target(&self.text, &self.original, current);
            }
        } else if !response.has_focus() {
            // Focus went elsewhere without a lost_focus event (e.g. first frame).
            self.editing = false;
        }
        None
    }
}

/// Where Enter in the edit field goes. Unchanged text means the current
/// folder itself: the text is only a display form of the path (lossy for
/// names that are not valid Unicode), so it is not parsed back.
fn typed_target(text: &str, original: &str, current: &Path) -> Option<NavCommand> {
    if text == original {
        return Some(NavCommand::Go(current.to_path_buf()));
    }
    parse_typed_path(text, current).map(NavCommand::Go)
}

const CHEVRON: &str = "\u{203A}";

/// One frameless button per segment, separated by chevrons. When the path is
/// too long for the bar, the first segments give way to a "«" button (one level
/// above the first segment shown), so the current folder always stays visible.
/// Windows' Recycle Bin by its name, and what is in it by the name it had:
/// `C:`, "Recycle Bin", "Holiday photos". Anything else as it is.
fn in_bin(mut crumbs: Vec<Crumb>, current: &Path) -> Vec<Crumb> {
    if !cfg!(windows) {
        return crumbs;
    }
    if let Some(bin) = crate::app::bin_of(current) {
        // The folder around it holds the bins of all users.
        crumbs.retain(|c| Some(c.target.as_path()) != bin.parent());
        for crumb in crumbs.iter_mut().filter(|c| c.target.starts_with(bin)) {
            crumb.label = crate::app::folder_name(&crumb.target);
        }
    }
    crumbs
}

fn breadcrumbs(ui: &mut Ui, current: &Path) -> Option<NavCommand> {
    let mut command = None;
    ui.spacing_mut().item_spacing.x = 2.0;
    let segments = in_bin(crumbs(current), current);
    let last = segments.len().checked_sub(1)?;
    let texts: Vec<RichText> = segments
        .iter()
        .enumerate()
        .map(|(i, crumb)| {
            if i == last {
                crate::ui::strong(ui, &crumb.label)
            } else {
                RichText::new(&crumb.label)
            }
        })
        .collect();
    let first = first_visible_crumb(ui, &texts);
    if first > 0 {
        let more = ui
            .add(Button::new("\u{00AB}").frame(false))
            .on_hover_text(segments[first - 1].label.as_str());
        if more.clicked() {
            command = Some(NavCommand::Go(segments[first - 1].target.clone()));
        }
    }
    for (i, (crumb, text)) in segments.into_iter().zip(texts).enumerate().skip(first) {
        if i > 0 {
            ui.weak(CHEVRON);
        }
        if ui.add(Button::new(text).frame(false)).clicked() {
            command = Some(NavCommand::Go(crumb.target));
        }
    }
    ui.weak(CHEVRON);
    command
}

/// The first segment to draw so the rest (plus the "«" button) fit the width.
/// Never past the last segment, which is shown even if it is clipped.
fn first_visible_crumb(ui: &Ui, texts: &[RichText]) -> usize {
    let measure = |text: WidgetText, style: TextStyle| {
        text.into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, style)
            .size()
            .x
    };
    let spacing = ui.spacing();
    let (pad, gap) = (2.0 * spacing.button_padding.x, spacing.item_spacing.x);
    let button = |text: &RichText| measure(text.clone().into(), TextStyle::Button) + pad + gap;
    let chevron = measure(CHEVRON.into(), TextStyle::Body) + gap;
    let more = button(&RichText::new("\u{00AB}"));
    let widths: Vec<f32> = texts.iter().map(button).collect();
    let available = ui.available_width();
    let needed = |first: usize| {
        let crumbs: f32 = widths[first..].iter().sum();
        let chevrons = chevron * (widths.len() - first - 1) as f32;
        let hidden = if first > 0 { more + chevron } else { 0.0 };
        crumbs + chevrons + hidden
    };
    let last = texts.len().saturating_sub(1);
    let mut first = 0;
    while first < last && needed(first) > available {
        first += 1;
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_text_goes_to_the_exact_current_path() {
        let current = std::path::absolute("here").unwrap();
        let shown = current.display().to_string();
        assert_eq!(
            typed_target(&shown, &shown, &current),
            Some(NavCommand::Go(current.clone()))
        );
        assert_eq!(
            typed_target("sub", &shown, &current),
            Some(NavCommand::Go(current.join("sub")))
        );
    }

    /// A name with an unpaired surrogate has no exact display form; Enter on
    /// the unchanged text must still go to the real folder.
    #[cfg(windows)]
    #[test]
    fn non_unicode_names_survive_enter() {
        use std::os::windows::ffi::OsStringExt;
        let mut wide: Vec<u16> = r"C:\bad".encode_utf16().collect();
        wide.push(0xD800);
        let current = std::path::PathBuf::from(std::ffi::OsString::from_wide(&wide));
        let shown = current.display().to_string();
        assert_eq!(
            typed_target(&shown, &shown, &current),
            Some(NavCommand::Go(current.clone()))
        );
    }
}
