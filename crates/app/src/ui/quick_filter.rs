//! The quick filter's bar over the list: `/` opens it, and the list shows
//! only what fits while you type. Its sort, columns and view stay. Esc
//! closes it; Enter or Down goes on in the list.

use egui::text::{CCursor, CCursorRange};
use egui::{Key, Sense, Stroke, TextEdit, Ui, Vec2};

use crate::format::thousands;

/// What the user did in the bar this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterAsk {
    /// The text changed.
    Changed,
    /// Enter or Down: the list gets the keys.
    ToList,
    /// Esc or the ✕.
    Close,
}

#[derive(Default)]
pub struct QuickFilter {
    open: bool,
    text: String,
    focus_next: bool,
    focused: bool,
}

impl QuickFilter {
    /// Opens the bar with the keyboard in it, its text selected.
    pub fn open(&mut self) {
        self.open = true;
        self.focus_next = true;
        // From now on, so no key pressed before it is drawn goes to the list.
        self.focused = true;
    }

    pub fn close(&mut self) {
        *self = Self::default();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn has_focus(&self) -> bool {
        self.open && self.focused
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Draws the bar: `shown` of `total` items are in the list.
    pub fn show(&mut self, ui: &mut Ui, shown: usize, total: usize) -> Option<FilterAsk> {
        let mut ask = None;
        let visuals = ui.visuals().clone();
        let accent = crate::theme::accent(&visuals);
        let width = ui.available_width();
        let (row, _) = ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::hover());
        ui.painter().hline(
            row.x_range(),
            row.bottom(),
            Stroke::new(1.0, crate::theme::hairline(&visuals)),
        );
        let field = egui::Rect::from_min_size(
            row.min + egui::vec2(12.0, 5.0),
            Vec2::new((width - 190.0).clamp(80.0, 340.0), 30.0),
        );
        let line = if self.focused {
            Stroke::new(1.5, accent)
        } else {
            Stroke::new(1.0, crate::theme::control_line(&visuals))
        };
        let inside = egui::StrokeKind::Inside;
        ui.painter()
            .rect(field, 4.0, visuals.extreme_bg_color, line, inside);
        let mark = egui::pos2(field.left() + 16.0, field.center().y);
        crate::ui::filter_mark(ui.painter(), mark, accent);

        let within = egui::Rect::from_min_max(
            egui::pos2(field.left() + 30.0, field.top() + 2.0),
            egui::pos2(field.right() - 6.0, field.bottom() - 2.0),
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("quick filter")
                .max_rect(within)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let output = TextEdit::singleline(&mut self.text)
            .hint_text("Show only names with\u{2026}")
            .frame(egui::Frame::NONE)
            .desired_width(within.width())
            .align(egui::Align2::LEFT_CENTER)
            .show(&mut child);
        let response = &output.response.response;
        if std::mem::take(&mut self.focus_next) {
            let end = CCursor::new(self.text.chars().count());
            let mut state = output.state.clone();
            let all = CCursorRange::two(CCursor::new(0), end);
            state.cursor.set_char_range(Some(all));
            state.store(ui.ctx(), response.id);
            response.request_focus();
        }
        self.focused = response.has_focus();
        if response.changed() {
            ask = Some(FilterAsk::Changed);
        }
        let down =
            self.focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::ArrowDown));
        if down {
            response.surrender_focus();
            self.focused = false;
            ask = Some(FilterAsk::ToList);
        } else if response.lost_focus() {
            if ui.input(|i| i.key_pressed(Key::Enter)) {
                ask = Some(FilterAsk::ToList);
            } else if ui.input(|i| i.key_pressed(Key::Escape)) {
                ask = Some(FilterAsk::Close);
            }
        }

        // How much is left, then the way out.
        let rest = egui::Rect::from_min_max(
            egui::pos2(field.right() + 12.0, row.top()),
            egui::pos2(row.right() - 8.0, row.bottom()),
        );
        let mut rest = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("quick filter count")
                .max_rect(rest)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let problem = crate::search::parse(&self.text).problems.into_iter().next();
        let (text, color) = match problem {
            Some(p) => (p.message, visuals.warn_fg_color),
            None => (
                format!("{} of {}", thousands(shown as u64), thousands(total as u64)),
                crate::theme::muted(&visuals),
            ),
        };
        rest.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let icon = crate::ui::command_bar::icon(ui, '\u{E711}', "\u{2715}");
            let button = egui::Button::new(icon).frame(false);
            let tip = "Close the filter (Esc)";
            if ui.add(button).on_hover_text(tip).clicked() {
                ask = Some(FilterAsk::Close);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let label = egui::RichText::new(text).color(color);
                ui.add(egui::Label::new(label).truncate());
            });
        });
        ask
    }
}
