//! The question when a script that may be executed is opened: run it, or
//! open it to read? Esc, a click outside or Cancel do neither.

use crowbar_fs_engine::Script;
use std::path::Path;

const WIDTH: f32 = 460.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Do(Script),
    Cancel,
}

/// Draws the question about `item`; the answer, once there is one.
pub fn show(ctx: &egui::Context, item: &Path) -> Option<Answer> {
    let mut answer = None;
    let frame = crate::ui::dialog_frame(&ctx.global_style());
    let modal = egui::Modal::new(egui::Id::unique("run a script"))
        .frame(frame)
        .show(ctx, |ui| {
            crate::ui::dialog_style(ui);
            ui.set_width(WIDTH.min(ctx.content_rect().width() - 64.0));
            crate::ui::dialog_title(ui, "Run or open?");
            // Display only.
            let name = item.file_name().unwrap_or_default().display();
            ui.label(format!(
                "\u{201C}{name}\u{201D} is a script. Run it only if you trust where it came from."
            ));
            ui.add_space(16.0);
            // In a row: on its own this layout takes all the height left.
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked() {
                        answer = Some(Answer::Cancel);
                    }
                    if ui.button("Open").clicked() {
                        answer = Some(Answer::Do(Script::Open));
                    }
                    if ui.button("Run in terminal").clicked() {
                        answer = Some(Answer::Do(Script::Terminal));
                    }
                    if crate::ui::primary_button(ui, "Run", true).clicked() {
                        answer = Some(Answer::Do(Script::Run));
                    }
                });
            });
        });
    if modal.should_close() && answer.is_none() {
        answer = Some(Answer::Cancel);
    }
    answer
}
