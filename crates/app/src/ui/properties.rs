//! The Properties window (Linux): a label and value per line, the size
//! filled in when a folder's walk is done. Esc, Done or a click outside
//! closes it.

use crate::properties::Properties;
use egui::RichText;

const WIDTH: f32 = 460.0;

/// Draws the window; true when it should close.
pub fn show(ctx: &egui::Context, props: &Properties) -> bool {
    let mut close = false;
    let frame = crate::ui::dialog_frame(&ctx.global_style());
    let modal = egui::Modal::new(egui::Id::unique("properties"))
        .frame(frame)
        .show(ctx, |ui| {
            crate::ui::dialog_style(ui);
            ui.set_width(WIDTH.min(ctx.content_rect().width() - 64.0));
            crate::ui::dialog_title(ui, format!("{} properties", props.title));
            let weak = ui.visuals().weak_text_color();
            let size = props.size.iter().flatten();
            egui::Grid::new("properties grid")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    for (label, value) in props.facts.iter().chain(size) {
                        ui.label(RichText::new(*label).color(weak));
                        ui.add(egui::Label::new(value.as_str()).wrap());
                        ui.end_row();
                    }
                    if props.sizing && !props.facts.is_empty() {
                        ui.label(RichText::new("Size").color(weak));
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new("Adding up\u{2026}").color(weak));
                        });
                        ui.end_row();
                    }
                });
            if props.facts.is_empty() && props.error.is_none() {
                ui.spinner();
            }
            if let Some(e) = &props.error {
                ui.add_space(8.0);
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.add_space(16.0);
            // In a row: a right-to-left layout on its own would take the
            // whole height the window could have.
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if crate::ui::primary_button(ui, "Done", true).clicked() {
                        close = true;
                    }
                });
            });
        });
    close || modal.should_close()
}
