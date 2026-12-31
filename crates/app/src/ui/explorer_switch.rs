//! The question before "Open folders in Crowbar" is turned on: what changes,
//! what stays with File Explorer, and the way back. Esc, a click outside or
//! Cancel leave everything as it was.

use egui::RichText;
use std::ffi::OsStr;

const WIDTH: f32 = 460.0;

/// What was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    TurnOn,
    Cancel,
}

/// Draws the question; `taken_by` is another program's default it would
/// replace.
pub fn show(ctx: &egui::Context, taken_by: Option<&OsStr>) -> Option<Answer> {
    let mut answer = None;
    let frame = crate::ui::dialog_frame(&ctx.global_style());
    let modal = egui::Modal::new(egui::Id::unique("open folders in crowbar"))
        .frame(frame)
        .show(ctx, |ui| {
            crate::ui::dialog_style(ui);
            ui.set_width(WIDTH.min(ctx.content_rect().width() - 64.0));
            crate::ui::dialog_title(ui, "Open folders in Crowbar?");
            if cfg!(windows) {
                ui.label(
                    "Win+E, and folders and drives opened from the desktop, File Explorer or \
                     other programs, will open in Crowbar Explorer.",
                );
                ui.add_space(8.0);
                ui.label("This PC, the Recycle Bin and Control Panel still open in File Explorer.");
            } else {
                ui.label(
                    "Folders opened from the desktop or other programs, and \"Show in folder\" \
                     in browsers, will open in Crowbar Explorer.",
                );
            }
            if let Some(other) = taken_by {
                ui.add_space(8.0);
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!(
                        "This replaces {}, which turning it off again does not bring back.",
                        other.display()
                    ),
                );
            }
            ui.add_space(8.0);
            let muted = crate::theme::muted(ui.visuals());
            ui.label(
                RichText::new(if cfg!(windows) {
                    "Only for your Windows account. To undo: View \u{25B8} Open folders in \
                     Crowbar, or run crowbar --unset-explorer."
                } else {
                    "Only for you, not other users. Turn it off before you uninstall \
                     Crowbar: View \u{25B8} Open folders in Crowbar, or run \
                     crowbar-explorer --unset-explorer."
                })
                .color(muted),
            );
            ui.add_space(16.0);
            // Windows' order, at the right: the action, then Cancel.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    answer = Some(Answer::Cancel);
                }
                if crate::ui::primary_button(ui, "Turn on", true).clicked() {
                    answer = Some(Answer::TurnOn);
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
    use egui::{Event, Key, Modifiers, RawInput};

    fn frame(ctx: &egui::Context, events: Vec<Event>, taken: Option<&OsStr>) -> Option<Answer> {
        let mut answer = None;
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |_| answer = show(ctx, taken));
        out.textures_delta.clear();
        answer
    }

    /// The text one frame draws, one galley a line.
    fn texts(ctx: &egui::Context) -> String {
        let mut out = ctx.run_ui(RawInput::default(), |_| {
            show(ctx, Some(OsStr::new("openinfiles")));
        });
        out.textures_delta.clear();
        let mut all = String::new();
        for s in out.shapes {
            if let egui::Shape::Text(t) = s.shape {
                all.push_str(t.galley.text());
                all.push('\n');
            }
        }
        all
    }

    #[test]
    fn it_names_what_it_replaces_and_esc_cancels() {
        let ctx = egui::Context::default();
        assert_eq!(frame(&ctx, vec![], None), None);
        let text = texts(&ctx);
        assert!(text.contains("Open folders in Crowbar?"), "{text}");
        assert!(text.contains("replaces openinfiles"), "{text}");
        assert!(text.contains("--unset-explorer"), "{text}");
        let esc = Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        assert_eq!(frame(&ctx, vec![esc], None), Some(Answer::Cancel));
    }
}
