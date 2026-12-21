//! The question before something in the trash is deleted for good: nothing
//! brings it back. Esc, a click outside or Cancel leave it there.

use std::path::{Path, PathBuf};

const WIDTH: f32 = 420.0;

/// What is about to be deleted for good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// Everything in the trash with this `files/` folder.
    Empty(PathBuf),
    /// These items in a trash.
    Erase(Vec<PathBuf>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Delete,
    Cancel,
}

/// The title, what it says, and the button.
fn words(question: &Question) -> (&'static str, String, &'static str) {
    // Display only.
    let name = |p: &Path| p.file_name().unwrap_or_default().display().to_string();
    match question {
        Question::Empty(_) => (
            "Empty the Trash?",
            "Everything in it will be deleted for good.".to_owned(),
            "Empty Trash",
        ),
        Question::Erase(items) => (
            "Delete permanently?",
            match items.as_slice() {
                [one] => format!("\u{201C}{}\u{201D} will be deleted for good.", name(one)),
                many => format!(
                    "{} items will be deleted for good.",
                    crate::format::thousands(many.len() as u64)
                ),
            },
            "Delete",
        ),
    }
}

/// Draws the question; the answer, once there is one.
pub fn show(ctx: &egui::Context, question: &Question) -> Option<Answer> {
    let (title, text, button) = words(question);
    let mut answer = None;
    let frame = crate::ui::dialog_frame(&ctx.global_style());
    let modal = egui::Modal::new(egui::Id::unique("delete from the trash"))
        .frame(frame)
        .show(ctx, |ui| {
            crate::ui::dialog_style(ui);
            ui.set_width(WIDTH.min(ctx.content_rect().width() - 64.0));
            crate::ui::dialog_title(ui, title);
            ui.label(text);
            ui.add_space(16.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    answer = Some(Answer::Cancel);
                }
                if crate::ui::primary_button(ui, button, true).clicked() {
                    answer = Some(Answer::Delete);
                }
            });
        });
    if modal.should_close() && answer.is_none() {
        answer = Some(Answer::Cancel);
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_says_what_goes() {
        let one = Question::Erase(vec![PathBuf::from("/t/files/a.txt")]);
        assert!(words(&one).1.contains("a.txt"));
        let two = Question::Erase(vec![PathBuf::from("a"), PathBuf::from("b")]);
        assert!(words(&two).1.starts_with("2 items"));
        let all = Question::Empty(PathBuf::from("/t/files"));
        assert!(words(&all).1.starts_with("Everything"));
    }
}
