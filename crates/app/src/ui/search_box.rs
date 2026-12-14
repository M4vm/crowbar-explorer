//! The search box at the right of the address bar, and its scope toggle.
//!
//! Typing searches as you type; Esc clears the box and goes back to the
//! folder; Enter or Down moves to the results. Ctrl+F and Ctrl+E focus it.

use egui::{Key, TextEdit, Ui, Vec2};

/// What the user did in the search box this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchAsk {
    /// The text changed (it may be blank).
    Text(String),
    /// The scope toggle changed.
    Scope,
    /// Esc: clear the search, back to the folder.
    Clear,
    /// Enter or Down: go to the results.
    ToResults,
}

#[derive(Default)]
pub struct SearchBox {
    text: String,
    all_drives: bool,
    focus_next: bool,
    focused: bool,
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

    /// Search all drives instead of the open folder.
    pub fn all_drives(&self) -> bool {
        self.all_drives
    }

    /// Fills the box (a saved search being opened).
    pub fn set(&mut self, text: &str, all_drives: bool) {
        self.text = text.to_owned();
        self.all_drives = all_drives;
    }

    /// Empties the box (leaving search).
    pub fn clear(&mut self) {
        self.text.clear();
    }

    /// Draws the toggle and the box, `width` points in all. `place` names what
    /// the folder scope searches ("Downloads").
    pub fn show(&mut self, ui: &mut Ui, place: &str, width: f32) -> Option<SearchAsk> {
        let mut ask = None;
        let height = ui.spacing().interact_size.y + 6.0;
        let toggle = ui
            .selectable_label(self.all_drives, "All drives")
            .on_hover_text(if self.all_drives {
                "Searching every drive. Click to search only the open folder."
            } else {
                "Search every drive instead of only the open folder"
            });
        if toggle.clicked() {
            self.all_drives = !self.all_drives;
            ask = Some(SearchAsk::Scope);
        }
        let hint = if self.all_drives {
            "Search all drives".to_owned()
        } else {
            format!("Search {place}")
        };
        let field_width = (width - toggle.rect.width() - ui.spacing().item_spacing.x).max(80.0);
        let output = TextEdit::singleline(&mut self.text)
            .hint_text(hint)
            .desired_width(field_width)
            .min_size(Vec2::new(field_width, height))
            .align(egui::Align2::LEFT_CENTER)
            .show(ui);
        let response = &output.response.response;
        if std::mem::take(&mut self.focus_next) {
            let all = egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(self.text.chars().count()),
            );
            let mut state = output.state.clone();
            state.cursor.set_char_range(Some(all));
            state.store(ui.ctx(), response.id);
            response.request_focus();
        }
        self.focused = response.has_focus();
        if response.changed() {
            ask = Some(SearchAsk::Text(self.text.clone()));
        }
        if self.focused {
            let escape = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
            let down = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::ArrowDown));
            if escape {
                self.text.clear();
                response.surrender_focus();
                self.focused = false;
                ask = Some(SearchAsk::Clear);
            } else if down {
                response.surrender_focus();
                self.focused = false;
                ask = Some(SearchAsk::ToResults);
            }
        } else if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            ask = Some(SearchAsk::ToResults);
        }
        ask
    }
}
