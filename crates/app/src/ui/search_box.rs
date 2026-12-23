//! The search box at the right of the address bar, with its scope inside
//! it ("this folder" or "everywhere": a click switches).
//!
//! Typing opens the drop-down of quick matches (`ui::suggest`); Enter shows
//! every result in the list, Up and Down pick in the drop-down, Esc clears
//! the box and goes back to the folder. Ctrl+F and Ctrl+E focus it.

use egui::{Align2, Key, Rect, Sense, Stroke, TextEdit, TextStyle, Ui, Vec2};

use crate::ui::command_bar::{glyph, have_icons, ICON_FAMILY};

/// What the user did in the search box this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchAsk {
    /// The text changed (it may be blank).
    Text(String),
    /// The scope changed.
    Scope,
    /// Esc: clear the search, back to the folder.
    Clear,
    /// Enter: open what is picked in the drop-down, or show every result.
    Enter,
    /// Down (with the drop-down: pick the next match; without: go to the
    /// results).
    Down,
    /// Up: pick the match before.
    Up,
    /// The box was clicked, or got the keyboard by Ctrl+F.
    Entered,
    /// The filter button: show the filters, or put them away.
    Filters,
}

#[derive(Default)]
pub struct SearchBox {
    text: String,
    all_drives: bool,
    focus_next: bool,
    /// With the focus: the cursor goes to the end, nothing is selected.
    at_end: bool,
    focused: bool,
    rect: Option<Rect>,
}

impl SearchBox {
    /// Puts the keyboard in the box next frame, with its text selected.
    pub fn focus(&mut self) {
        self.focus_next = true;
    }

    /// The box has the keyboard (as of the last frame).
    pub fn has_focus(&self) -> bool {
        self.focused
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Where the box was drawn last.
    pub fn rect(&self) -> Option<Rect> {
        self.rect
    }

    /// Search all drives instead of the open folder.
    pub fn all_drives(&self) -> bool {
        self.all_drives
    }

    /// Fills the box (a saved search being opened).
    pub fn set(&mut self, text: &str, all_drives: bool) {
        self.text = text.to_owned();
        self.all_drives = all_drives;
    }

    /// Puts `text` in the box, to be typed on from its end.
    pub fn complete(&mut self, text: &str) {
        self.text = text.to_owned();
        self.focus_next = true;
        self.at_end = true;
    }

    /// Empties the box (leaving search).
    pub fn clear(&mut self) {
        self.text.clear();
    }

    /// Draws the box, `width` points wide. `place` names what the folder
    /// scope searches ("Downloads"); `dropdown`: the drop-down is open, so
    /// Up and Down stay in the box to pick in it; `deck`: the filters are
    /// shown.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        place: &str,
        width: f32,
        dropdown: bool,
        deck: bool,
    ) -> Option<SearchAsk> {
        let mut ask = None;
        let height = 32.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
        self.rect = Some(rect);
        let visuals = ui.visuals().clone();
        let stroke = if self.focused {
            Stroke::new(1.5, crate::theme::accent(&visuals))
        } else {
            Stroke::new(1.0, crate::theme::control_line(&visuals))
        };
        ui.painter().rect(
            rect,
            4.0,
            visuals.extreme_bg_color,
            stroke,
            egui::StrokeKind::Inside,
        );
        let body = TextStyle::Body.resolve(ui.style());
        // The search glyph, then the text, then the scope.
        let glyph_at = egui::pos2(rect.left() + 16.0, rect.center().y);
        let (g, font) = if have_icons() {
            (
                glyph::SEARCH.to_string(),
                egui::FontId::new(body.size - 1.0, egui::FontFamily::Name(ICON_FAMILY.into())),
            )
        } else {
            ("\u{2315}".to_owned(), body.clone())
        };
        ui.painter().text(
            glyph_at,
            Align2::CENTER_CENTER,
            g,
            font,
            visuals.weak_text_color(),
        );
        // The scope, inside on the right: in a narrow box (a split pane)
        // only the box's tip says it.
        let scope_text = if self.all_drives {
            "everywhere"
        } else {
            "this folder"
        };
        let scope_galley = ui.painter().layout_no_wrap(
            scope_text.to_owned(),
            body.clone(),
            visuals.weak_text_color(),
        );
        let roomy = width >= 200.0;
        let scope_rect = if roomy {
            Rect::from_min_max(
                egui::pos2(
                    rect.right() - scope_galley.size().x - 20.0,
                    rect.top() + 4.0,
                ),
                egui::pos2(rect.right() - 4.0, rect.bottom() - 4.0),
            )
        } else {
            Rect::from_min_max(
                egui::pos2(rect.right() - 4.0, rect.top()),
                egui::pos2(rect.right() - 4.0, rect.bottom()),
            )
        };
        if roomy {
            let scope = ui
                .interact(
                    scope_rect,
                    ui.scope_id().with("search scope"),
                    Sense::click(),
                )
                .on_hover_text(if self.all_drives {
                    "Searching every drive. Click to search only the open folder."
                } else {
                    "Searching the open folder. Click to search every drive."
                });
            if scope.hovered() {
                ui.painter()
                    .rect_filled(scope_rect, 3.0, visuals.widgets.hovered.weak_bg_fill);
            }
            ui.painter().galley(
                egui::pos2(
                    scope_rect.right() - 8.0 - scope_galley.size().x,
                    rect.center().y - scope_galley.size().y / 2.0,
                ),
                scope_galley,
                visuals.weak_text_color(),
            );
            if scope.clicked() {
                self.all_drives = !self.all_drives;
                ask = Some(SearchAsk::Scope);
            }
        }
        // The filters, always in reach: lit while the text holds one.
        let filters_rect = Rect::from_min_max(
            egui::pos2(scope_rect.left() - 28.0, rect.top() + 4.0),
            egui::pos2(scope_rect.left() - 2.0, rect.bottom() - 4.0),
        );
        let filters = ui
            .interact(
                filters_rect,
                ui.scope_id().with("search filters"),
                Sense::click(),
            )
            .on_hover_text("Filters: by kind, size, date or extension");
        if filters.hovered() || deck {
            ui.painter()
                .rect_filled(filters_rect, 3.0, visuals.widgets.hovered.weak_bg_fill);
        }
        let lit = deck || crate::ui::filter_hints::has_filter(&self.text);
        let mark = if lit {
            crate::theme::accent(&visuals)
        } else {
            visuals.weak_text_color()
        };
        crate::ui::filter_mark(ui.painter(), filters_rect.center(), mark);
        if filters.clicked() {
            if !deck {
                self.focus_next = true;
                self.at_end = true;
            }
            ask = Some(SearchAsk::Filters);
        }
        let field = Rect::from_min_max(
            egui::pos2(rect.left() + 30.0, rect.top() + 2.0),
            egui::pos2(filters_rect.left() - 4.0, rect.bottom() - 2.0),
        );
        let hint = if self.all_drives {
            "Search all drives".to_owned()
        } else {
            format!("Search {place}")
        };
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(field)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let output = TextEdit::singleline(&mut self.text)
            .hint_text(hint)
            .frame(egui::Frame::NONE)
            .desired_width(field.width())
            // Without this the text sits at the top of the field.
            .align(egui::Align2::LEFT_CENTER)
            .show(&mut child);
        let response = &output.response.response;
        if std::mem::take(&mut self.focus_next) {
            let end = egui::text::CCursor::new(self.text.chars().count());
            let at_end = std::mem::take(&mut self.at_end);
            if !at_end {
                ask = ask.or(Some(SearchAsk::Entered));
            }
            let all = if at_end {
                egui::text::CCursorRange::one(end)
            } else {
                egui::text::CCursorRange::two(egui::text::CCursor::new(0), end)
            };
            let mut state = output.state.clone();
            state.cursor.set_char_range(Some(all));
            state.store(ui.ctx(), response.id);
            response.request_focus();
        }
        self.focused = response.has_focus();
        if response.clicked() {
            ask = Some(SearchAsk::Entered);
        }
        if response.changed() {
            ask = Some(SearchAsk::Text(self.text.clone()));
        }
        if self.focused {
            let none = egui::Modifiers::NONE;
            let escape = ui.input_mut(|i| i.consume_key(none, Key::Escape));
            let down = ui.input_mut(|i| i.consume_key(none, Key::ArrowDown));
            let up = dropdown && ui.input_mut(|i| i.consume_key(none, Key::ArrowUp));
            if escape {
                self.text.clear();
                response.surrender_focus();
                self.focused = false;
                ask = Some(SearchAsk::Clear);
            } else if down {
                if !dropdown {
                    response.surrender_focus();
                    self.focused = false;
                }
                ask = Some(SearchAsk::Down);
            } else if up {
                ask = Some(SearchAsk::Up);
            }
        } else if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            ask = Some(SearchAsk::Enter);
        } else if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
            // The field itself lets go of the focus on Esc, before the check
            // above can see the key: clear the search and close the
            // drop-down here.
            self.text.clear();
            ask = Some(SearchAsk::Clear);
        }
        ask
    }
}
