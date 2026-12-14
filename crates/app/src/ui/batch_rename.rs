//! The batch rename window: Find and Replace (text or a regular
//! expression), which part of the name, a change of case and a counter,
//! over a live preview of every item's old and new name. Esc closes it.

use crate::batch_rename::{BatchRename, Counts, RenameAsk, Stage};
use crowbar_fs_engine::rename::{Case, Part};
use egui::{Color32, RichText, Ui};
use std::path::PathBuf;

const WIDTH: f32 = 720.0;
const ROW: f32 = 20.0;
/// The column between old and new names.
const ARROW: f32 = 16.0;

/// Draws the window; what was asked, if anything.
pub fn show(ctx: &egui::Context, batch: &mut BatchRename) -> Option<RenameAsk> {
    let mut ask = None;
    let editing = batch.stage == Stage::Editing;
    let modal = egui::Modal::new(egui::Id::unique("batch rename")).show(ctx, |ui| {
        let width = WIDTH.min(ctx.content_rect().width() - 40.0);
        ui.set_width(width);
        ui.heading(format!(
            "Rename {} items",
            crate::format::thousands(batch.items.len() as u64)
        ));
        ui.add_space(6.0);
        ui.add_enabled_ui(editing, |ui| rules(ui, batch, width));
        if let Some(e) = &batch.error {
            ui.colored_label(ui.visuals().error_fg_color, format!("Find: {e}"));
        }
        ui.add_space(6.0);
        preview(ui, batch, width);
        ui.add_space(4.0);
        status(ui, batch);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            match &batch.stage {
                Stage::Editing => {
                    let n = batch.counts().ok;
                    let label = match n {
                        0 => "Rename".to_owned(),
                        1 => "Rename 1 item".to_owned(),
                        n => format!("Rename {} items", crate::format::thousands(n as u64)),
                    };
                    let go = ui.add_enabled(batch.can_rename(), egui::Button::new(label));
                    if go.clicked() {
                        ask = Some(RenameAsk::Rename);
                    }
                }
                Stage::Renamed { done, .. } if !done.is_empty() => {
                    if ui.button("Undo").clicked() {
                        ask = Some(RenameAsk::Undo);
                    }
                }
                Stage::Renaming | Stage::Undoing => {
                    ui.spinner();
                }
                _ => {}
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if editing { "Cancel" } else { "Done" };
                let busy = matches!(batch.stage, Stage::Renaming | Stage::Undoing);
                if ui.add_enabled(!busy, egui::Button::new(label)).clicked() {
                    ask = Some(RenameAsk::Dismiss);
                }
            });
        });
    });
    if modal.should_close() && ask.is_none() {
        ask = Some(RenameAsk::Dismiss);
    }
    ask
}

fn rules(ui: &mut Ui, batch: &mut BatchRename, width: f32) {
    let r = &mut batch.rules;
    let field = width - 90.0;
    egui::Grid::new("batch rename rules")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Find");
            ui.add(
                egui::TextEdit::singleline(&mut r.find)
                    .desired_width(field)
                    .hint_text("Text to find; empty: the whole name"),
            );
            ui.end_row();
            ui.label("");
            ui.horizontal(|ui| {
                ui.checkbox(&mut r.regex, "Regular expression")
                    .on_hover_text("Find is a pattern; $1 in Replace is its first group");
                ui.checkbox(&mut r.match_case, "Match case");
                ui.checkbox(&mut r.all, "Every match");
            });
            ui.end_row();
            ui.label("Replace");
            ui.add(
                egui::TextEdit::singleline(&mut r.replace)
                    .desired_width(field)
                    .hint_text("{n} counter · {n:3} as 001 · {name} the old text"),
            );
            ui.end_row();
            ui.label("In");
            ui.horizontal(|ui| {
                ui.radio_value(&mut r.part, Part::Name, "Name");
                ui.radio_value(&mut r.part, Part::Extension, "Extension");
                ui.radio_value(&mut r.part, Part::Both, "Both");
                ui.separator();
                ui.label("Case");
                egui::ComboBox::from_id_salt("batch rename case")
                    .selected_text(case_name(r.case))
                    .show_ui(ui, |ui| {
                        for case in [Case::Keep, Case::Lower, Case::Upper, Case::Title] {
                            ui.selectable_value(&mut r.case, case, case_name(case));
                        }
                    });
                ui.separator();
                ui.label("Count from");
                ui.add(egui::DragValue::new(&mut r.start).range(0..=999_999_999));
            });
            ui.end_row();
        });
}

fn case_name(case: Case) -> &'static str {
    match case {
        Case::Keep => "As it is",
        Case::Lower => "lower case",
        Case::Upper => "UPPER CASE",
        Case::Title => "Title Case",
    }
}

/// Every item's old and new name, only the visible rows drawn.
fn preview(ui: &mut Ui, batch: &BatchRename, width: f32) {
    let column = (width - ARROW - 2.0 * 8.0 - 16.0) / 2.0;
    let weak = ui.visuals().weak_text_color();
    let error = ui.visuals().error_fg_color;
    ui.horizontal(|ui| {
        cell(ui, column, RichText::new("Name").strong(), "");
        cell(ui, ARROW, RichText::new(""), "");
        cell(ui, column, RichText::new("New name").strong(), "");
    });
    ui.separator();
    let height = (batch.items.len() as f32 * (ROW + ui.spacing().item_spacing.y)).clamp(ROW, 300.0);
    egui::ScrollArea::vertical()
        .max_height(height)
        .min_scrolled_height(height)
        .auto_shrink([false, true])
        .show_rows(ui, ROW, batch.items.len(), |ui, rows| {
            for i in rows {
                let item = &batch.items[i];
                let p = batch.preview.get(i);
                // Display only.
                let old = item
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.set_height(ROW);
                    cell(ui, column, RichText::new(&old), &old);
                    cell(ui, ARROW, RichText::new("\u{2192}").color(weak), "");
                    match p {
                        Some(p) if p.problem.is_some() => {
                            let why = p.problem.map(|x| x.describe()).unwrap_or_default();
                            let text = match &p.new {
                                Some(new) => format!("{new} \u{2014} {why}"),
                                None => why.clone(),
                            };
                            cell(ui, column, RichText::new(&text).color(error), &text);
                        }
                        Some(p) if p.new.is_some() => {
                            let new = p.new.as_deref().unwrap_or_default();
                            let color = if batch.fresh {
                                ui.visuals().strong_text_color()
                            } else {
                                weak
                            };
                            cell(ui, column, RichText::new(new).color(color), new);
                        }
                        _ => {
                            cell(ui, column, RichText::new("unchanged").color(weak), "");
                        }
                    }
                });
            }
        });
}

/// A label cut to `width`, its whole text on hover when cut.
fn cell(ui: &mut Ui, width: f32, text: RichText, full: &str) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, ROW),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_width(width);
            let r = ui.add(egui::Label::new(text).truncate());
            if !full.is_empty() {
                r.on_hover_text(full);
            }
        },
    );
}

fn status(ui: &mut Ui, batch: &BatchRename) {
    let error = ui.visuals().error_fg_color;
    match &batch.stage {
        Stage::Editing => {
            ui.label(summary(batch.counts(), batch.items.len()));
        }
        Stage::Renaming => {
            ui.label("Renaming\u{2026}");
        }
        Stage::Undoing => {
            ui.label("Putting the old names back\u{2026}");
        }
        Stage::Renamed { done, failed } => {
            ui.label(format!(
                "Renamed {}.",
                crate::format::thousands(done.len() as u64)
            ));
            failures(ui, failed, error);
        }
        Stage::Undone { failed } => {
            ui.label("The old names are back.");
            failures(ui, failed, error);
        }
    }
}

/// "3 will be renamed. 1 can't be and stays as it is."
pub fn summary(c: Counts, total: usize) -> String {
    let n = |x: usize| crate::format::thousands(x as u64);
    let mut s = match c.ok {
        0 if c.problems == 0 => "Nothing changes yet.".to_owned(),
        0 => String::new(),
        ok => format!("{} will be renamed.", n(ok)),
    };
    if c.problems > 0 {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(&format!(
            "{} can't be and {} as {} {}.",
            n(c.problems),
            if c.problems == 1 { "stays" } else { "stay" },
            if c.problems == 1 { "it" } else { "they" },
            if c.problems == 1 { "is" } else { "are" },
        ));
    }
    let unchanged = total.saturating_sub(c.ok + c.problems);
    if unchanged > 0 && (c.ok > 0 || c.problems > 0) {
        s.push_str(&format!(" {} unchanged.", n(unchanged)));
    }
    s
}

fn failures(ui: &mut Ui, failed: &[(PathBuf, String)], color: Color32) {
    if failed.is_empty() {
        return;
    }
    ui.colored_label(
        color,
        format!(
            "{} could not be renamed:",
            crate::format::thousands(failed.len() as u64)
        ),
    );
    egui::ScrollArea::vertical()
        .id_salt("rename failures")
        .max_height(100.0)
        .show(ui, |ui| {
            for (path, why) in failed {
                // Display only.
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.colored_label(color, format!("{name}: {why}"));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_say_what_happens() {
        let c = |ok, problems| Counts { ok, problems };
        assert_eq!(summary(c(0, 0), 5), "Nothing changes yet.");
        assert_eq!(summary(c(3, 0), 3), "3 will be renamed.");
        assert_eq!(
            summary(c(3, 1), 6),
            "3 will be renamed. 1 can't be and stays as it is. 2 unchanged."
        );
        assert_eq!(
            summary(c(0, 2000), 2000),
            "2,000 can't be and stay as they are."
        );
    }
}
