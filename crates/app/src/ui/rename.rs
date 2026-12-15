//! Inline rename (F2): the name cell of one row becomes a text field.

use egui::text::{CCursor, CCursorRange};
use egui::{Key, TextEdit, Ui};
use std::ffi::{OsStr, OsString};

/// Characters Windows does not allow in a file name.
const FORBIDDEN: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];

/// A rename in progress.
#[derive(Debug, Clone)]
pub struct Rename {
    /// The flat index of the row being renamed (updated when a refresh
    /// re-lists the folder).
    pub flat: usize,
    /// The name before editing: what the operation renames.
    pub original: OsString,
    /// The entry's name in the list, to find it again after a refresh: the
    /// same as `original` in a folder, the full path in search results.
    pub key: OsString,
    text: String,
    /// Select the text (without the extension) on the next frame.
    focus_next: bool,
    /// Select the extension too (folders have none).
    whole: bool,
}

/// How editing ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameEnd {
    /// Enter, or focus moved elsewhere: the text as typed.
    Commit(String),
    /// Esc.
    Cancel,
}

impl Rename {
    /// Starts renaming `name`. `None` for a name that is not valid Unicode:
    /// the text field could not show it exactly, so it cannot be edited here.
    pub fn new(flat: usize, name: &OsStr, is_dir: bool) -> Option<Self> {
        let text = name.to_str()?.to_owned();
        Some(Self {
            flat,
            original: name.to_owned(),
            key: name.to_owned(),
            text,
            focus_next: true,
            whole: is_dir,
        })
    }

    /// Focus the field again (after a name was refused).
    pub fn refocus(&mut self) {
        self.focus_next = true;
    }

    /// Draws the field in the current cell. Returns how editing ended, once it has.
    pub fn show(&mut self, ui: &mut Ui) -> Option<RenameEnd> {
        // The field's focus edge in the accent, like the other fields.
        let accent = crate::theme::accent(ui.visuals());
        ui.visuals_mut().selection.stroke = egui::Stroke::new(1.0, accent);
        // A fixed id keeps the focus when a refresh moves the row.
        let mut output = TextEdit::singleline(&mut self.text)
            .id(egui::Id::unique("crowbar-rename"))
            .desired_width(f32::INFINITY)
            .show(ui);
        let id = output.response.response.id;
        if std::mem::take(&mut self.focus_next) {
            let end = if self.whole {
                self.text.chars().count()
            } else {
                stem_chars(&self.text)
            };
            let range = CCursorRange::two(CCursor::new(0), CCursor::new(end));
            output.state.cursor.set_char_range(Some(range));
            output.state.store(ui.ctx(), id);
            output.response.response.request_focus();
            return None;
        }
        let response = output.response.response;
        if response.lost_focus() {
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                return Some(RenameEnd::Cancel);
            }
            return Some(RenameEnd::Commit(self.text.clone()));
        }
        // egui's own focus, not `has_focus()`, which is also false while the
        // window is inactive: a shell dialog (even the brief one a new folder
        // makes) takes it for a moment, and that must not end the rename.
        if !ui.memory(|m| m.has_focus(id)) {
            // Focus never arrived (or was taken without a lost_focus event).
            return Some(RenameEnd::Commit(self.text.clone()));
        }
        None
    }
}

/// Characters before the extension, Explorer style: "report.final.pdf" ->
/// "report.final"; a name that only starts with a dot (".gitignore") or has
/// none is selected whole.
fn stem_chars(name: &str) -> usize {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].chars().count(),
        _ => name.chars().count(),
    }
}

/// What a typed name means: `Ok(None)` for no change (empty or the same name),
/// `Ok(Some(name))` to rename, `Err` with a message the user can act on.
/// Leading and trailing spaces, and trailing dots, are dropped as Windows
/// would drop them anyway.
pub fn validate(typed: &str, original: &OsStr) -> Result<Option<OsString>, String> {
    let name = typed.trim_start_matches(' ').trim_end_matches([' ', '.']);
    if name.is_empty() || OsStr::new(name) == original {
        return Ok(None);
    }
    if name.contains(FORBIDDEN) || name.chars().any(char::is_control) {
        return Err(
            "A file name can't contain any of these characters: \\ / : * ? \" < > |".into(),
        );
    }
    Ok(Some(name.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extension_is_left_out_of_the_selection() {
        assert_eq!(stem_chars("report.final.pdf"), "report.final".len());
        assert_eq!(stem_chars("Makefile"), 8);
        assert_eq!(stem_chars(".gitignore"), 10);
        assert_eq!(stem_chars("日本.txt"), 2, "counted in characters");
    }

    #[test]
    fn typed_names_are_checked() {
        let original = OsStr::new("old.txt");
        assert_eq!(validate("", original), Ok(None));
        assert_eq!(validate("old.txt", original), Ok(None));
        assert_eq!(
            validate("  old.txt. ", original),
            Ok(None),
            "same after trimming"
        );
        assert_eq!(validate("new.txt", original), Ok(Some("new.txt".into())));
        assert_eq!(validate(" new . ", original), Ok(Some("new".into())));
        assert!(validate("a/b.txt", original).is_err());
        assert!(validate("what?.txt", original).is_err());
        // Case-only renames are renames.
        assert_eq!(validate("OLD.txt", original), Ok(Some("OLD.txt".into())));
    }

    #[test]
    fn names_that_are_not_unicode_cannot_be_edited() {
        assert!(Rename::new(0, OsStr::new("fine.txt"), false).is_some());
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let bad = OsString::from_wide(&[0x61, 0xD800]);
            assert!(Rename::new(0, &bad, false).is_none());
        }
    }
}
