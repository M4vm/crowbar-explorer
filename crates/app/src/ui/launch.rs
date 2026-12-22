//! The question when something that runs is opened: launch the program?
//! Run the script, or open it to read? Esc, a click outside or Cancel (which
//! has the keys, so a second Enter starts nothing) do neither.

use crowbar_fs_engine::How;
use egui::RichText;
use std::path::PathBuf;

const WIDTH: f32 = 460.0;

/// What is about to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub item: PathBuf,
    /// The kind of program ("Executable"); none for a script.
    pub program: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Do(How),
    Cancel,
}

/// Draws the question, with `icon` for the item; the answer, once there is
/// one.
pub fn show(
    ctx: &egui::Context,
    question: &Question,
    icon: Option<egui::TextureId>,
) -> Option<Answer> {
    let mut answer = None;
    let (title, kind) = match &question.program {
        Some(kind) => ("Would you like to launch this file?", kind.as_str()),
        None => ("Would you like to run or open this file?", "Script"),
    };
    let frame = crate::ui::dialog_frame(&ctx.global_style());
    let modal = egui::Modal::new(egui::Id::unique("launch"))
        .frame(frame)
        .show(ctx, |ui| {
            crate::ui::dialog_style(ui);
            ui.set_width(WIDTH.min(ctx.content_rect().width() - 64.0));
            crate::ui::dialog_title(ui, title);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(48.0, 48.0), egui::Sense::hover());
                if let Some(icon) = icon {
                    egui::Image::new((icon, rect.size())).paint_at(ui, rect);
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    // Display only.
                    let name = question.item.file_name().unwrap_or_default().display();
                    ui.label(crate::ui::strong(ui, name.to_string()));
                    ui.label(RichText::new(kind).color(ui.visuals().weak_text_color()));
                });
            });
            ui.add_space(16.0);
            // In a row: on its own this layout takes all the height left.
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let cancel = ui.button("Cancel");
                    if ui.memory(|m| m.focused().is_none()) {
                        cancel.request_focus();
                    }
                    if cancel.clicked() {
                        answer = Some(Answer::Cancel);
                    }
                    let mut run = "Launch";
                    if question.program.is_none() {
                        run = "Run";
                        if ui.button("Open").clicked() {
                            answer = Some(Answer::Do(How::Open));
                        }
                        if ui.button("Run in terminal").clicked() {
                            answer = Some(Answer::Do(How::Terminal));
                        }
                    }
                    if crate::ui::primary_button(ui, run, true).clicked() {
                        answer = Some(Answer::Do(How::Run));
                    }
                });
            });
        });
    if modal.should_close() && answer.is_none() {
        answer = Some(Answer::Cancel);
    }
    answer
}
