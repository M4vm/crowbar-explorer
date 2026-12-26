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
    /// The display row its field was last drawn in; none before the first
    /// time.
    pub row: Option<usize>,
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
            row: None,
            text,
            focus_next: true,
            whole: is_dir,
        })
    }

    /// Focus the field again (after a name was refused).
    pub fn refocus(&mut self) {
        self.focus_next = true;
    }

    /// How a rename ends whose field was not drawn in this frame's list:
    /// scrolled out of view, it is cancelled. Not renamed, as the name may be
    /// half typed; nor kept, as the keys would go to a field nobody sees.
    /// One not drawn yet is still on its way into view.
    pub fn undrawn(&self) -> Option<RenameEnd> {
        self.row.map(|_| RenameEnd::Cancel)
    }

    /// Draws the field in the current cell, of display row `row`. Returns how
    /// editing ended, once it has.
    pub fn show(&mut self, ui: &mut Ui, row: usize) -> Option<RenameEnd> {
        self.row = Some(row);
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
    use crate::folder::{FolderModel, LoadState};
    use crate::selection::Selection;
    use crate::sort::SortKey;
    use crate::ui::table::{Marks, Scroll, TableOutput, Viewport};
    use crate::ui::{grid, table, Art};
    use std::path::Path;
    use std::sync::Arc;

    /// A folder of 500 files.
    struct Files;

    impl crowbar_fs_engine::Lister for Files {
        fn name(&self) -> &str {
            "files"
        }

        fn list(&self, _dir: &Path, sink: &mut crowbar_fs_engine::Sink<'_>) -> std::io::Result<()> {
            let file = |i| crowbar_fs_engine::Entry {
                name: format!("{i:03}.txt").into(),
                is_dir: false,
                size: 0,
                modified: None,
                hidden: false,
                link: false,
                cloud: false,
                shown: None,
            };
            let _ = sink((0..500).map(file).collect());
            Ok(())
        }
    }

    /// F2, some typing, then the row is scrolled out of view: in both views
    /// the rename is over, and nothing is renamed, then or later.
    #[test]
    fn scrolling_the_field_away_cancels() {
        let mut folder = FolderModel::open("x".into(), SortKey::default(), Arc::new(Files), || {});
        while *folder.state() == LoadState::Loading {
            folder.poll();
            std::thread::yield_now();
        }
        assert_eq!(folder.len(), 500);
        for tiles in [None, Some(96.0)] {
            let ctx = egui::Context::default();
            let mut icons = crate::icons::Icons::new(&ctx);
            let mut thumbs = crate::thumbs::Thumbs::new(None, || unreachable!());
            let mut last: Option<Viewport> = None;
            let mut frame = |rename: &mut Rename, scroll: Scroll, typed: &str| {
                let size = egui::vec2(800.0, 600.0);
                let mut input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                };
                if !typed.is_empty() {
                    input.events.push(egui::Event::Text(typed.into()));
                }
                let mut seen = TableOutput::default();
                let mut out = ctx.run_ui(input, |ui| {
                    let marks = Marks {
                        rename: Some(&mut *rename),
                        ..Marks::default()
                    };
                    let art = Art {
                        thumbs: &mut thumbs,
                        icons: &mut icons,
                    };
                    let none = Selection::default();
                    seen = match tiles {
                        None => table::show(ui, &folder, &none, scroll, last, marks, art),
                        Some(edge) => {
                            grid::show(ui, &folder, &none, scroll, last, marks, art, edge)
                        }
                    };
                });
                out.textures_delta.clear();
                last = seen.viewport;
                seen.rename_end
            };
            let mut rename = Rename::new(1, OsStr::new("001.txt"), false).unwrap();
            for typed in ["", "", "half"] {
                assert_eq!(frame(&mut rename, Scroll::Keep, typed), None);
            }
            assert_eq!((rename.text.as_str(), rename.row), ("half.txt", Some(1)));
            let end = frame(&mut rename, Scroll::Offset(3000.0), "");
            assert_eq!(end, Some(RenameEnd::Cancel), "tiles: {tiles:?}");
            // One that starts out of view waits to be scrolled to.
            let mut rename = Rename::new(1, OsStr::new("001.txt"), false).unwrap();
            assert_eq!(frame(&mut rename, Scroll::Keep, ""), None);
            assert_eq!(frame(&mut rename, Scroll::Row(1), ""), None);
            assert_eq!(rename.row, Some(1));
        }
    }

    /// A refresh that moves the renamed row goes along with it, and leaves
    /// its own offset alone where that shows the row.
    #[test]
    fn a_scroll_can_keep_a_row_in_view() {
        let last = Some(Viewport {
            offset: 0.0,
            height: 100.0,
            stride: 10.0,
            columns: 1,
            table: None,
        });
        let offset = |o: f64, row| match Scroll::Offset(o).with_row(row, last) {
            Scroll::Offset(o) => Some(o),
            _ => None,
        };
        assert_eq!(offset(50.0, 7), Some(50.0));
        assert_eq!(offset(50.0, 2), Some(20.0));
        assert_eq!(offset(50.0, 20), Some(110.0));
        assert!(Scroll::Keep.with_row(20, last) == Scroll::Row(20));
        assert!(Scroll::Offset(50.0).with_row(20, None) == Scroll::Row(20));
    }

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
