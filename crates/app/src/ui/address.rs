//! Toolbar and address bar: back/forward/up/refresh, breadcrumbs, and an edit
//! mode for typing a path (click the empty part of the bar, Ctrl+L or Alt+D).

use crate::nav::{crumbs, parse_typed_path};
use egui::text::{CCursor, CCursorRange};
use egui::{Button, Key, Sense, Stroke, TextEdit, Ui, Vec2};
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
    /// Focus the text field (and select all) on the next frame.
    focus_next: bool,
}

impl AddressBar {
    /// Switches to edit mode with the current path selected.
    pub fn start_editing(&mut self, current: &Path) {
        self.editing = true;
        // Display text; on Enter it is parsed back into a path.
        self.text = current.display().to_string();
        self.focus_next = true;
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    /// Draws the toolbar row. Returns a command if the user gave one.
    pub fn show(&mut self, ui: &mut Ui, current: &Path, state: &NavState) -> Option<NavCommand> {
        let mut command = None;
        let height = ui.spacing().interact_size.y + 6.0;
        ui.horizontal(|ui| {
            let button = |ui: &mut Ui, enabled: bool, glyph: &str, tip: &str| {
                ui.add_enabled(
                    enabled,
                    Button::new(glyph)
                        .frame(false)
                        .min_size(Vec2::splat(height)),
                )
                .on_hover_text(tip)
                .clicked()
            };
            if button(ui, state.can_back, "\u{2190}", "Back (Alt+Left)") {
                command = Some(NavCommand::Back);
            }
            if button(ui, state.can_forward, "\u{2192}", "Forward (Alt+Right)") {
                command = Some(NavCommand::Forward);
            }
            if button(ui, state.can_up, "\u{2191}", "Up (Alt+Up)") {
                command = Some(NavCommand::Up);
            }
            let refresh_width = height + ui.spacing().item_spacing.x;
            let bar_width = (ui.available_width() - refresh_width).max(100.0);
            if let Some(c) = self.bar(ui, current, Vec2::new(bar_width, height)) {
                command = Some(c);
            }
            if button(ui, true, "\u{21BB}", "Refresh (F5)") {
                command = Some(NavCommand::Refresh);
            }
        });
        command
    }

    fn bar(&mut self, ui: &mut Ui, current: &Path, size: Vec2) -> Option<NavCommand> {
        let (rect, background) = ui.allocate_exact_size(size, Sense::click());
        let visuals = ui.visuals();
        let stroke = if self.editing {
            visuals.selection.stroke
        } else {
            Stroke::new(1.0, visuals.widgets.inactive.bg_stroke.color)
        };
        ui.painter().rect(
            rect,
            3.0,
            visuals.extreme_bg_color,
            stroke,
            egui::StrokeKind::Inside,
        );
        let inner = rect.shrink2(Vec2::new(6.0, 2.0));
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
                return parse_typed_path(&self.text, current).map(NavCommand::Go);
            }
        } else if !response.has_focus() {
            // Focus went elsewhere without a lost_focus event (e.g. first frame).
            self.editing = false;
        }
        None
    }
}

/// One frameless button per segment, separated by chevrons.
fn breadcrumbs(ui: &mut Ui, current: &Path) -> Option<NavCommand> {
    let mut command = None;
    ui.spacing_mut().item_spacing.x = 2.0;
    let segments = crumbs(current);
    let last = segments.len().saturating_sub(1);
    for (i, crumb) in segments.into_iter().enumerate() {
        if i > 0 {
            ui.weak("\u{203A}");
        }
        let text = if i == last {
            egui::RichText::new(&crumb.label).strong()
        } else {
            egui::RichText::new(&crumb.label)
        };
        if ui.add(Button::new(text).frame(false)).clicked() {
            command = Some(NavCommand::Go(crumb.target));
        }
    }
    command
}
