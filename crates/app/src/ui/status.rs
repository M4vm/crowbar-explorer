//! Status bar: item count, load progress, errors and the last command's error.

use crate::app::WatchStatus;
use crate::folder::{FolderModel, LoadState};
use crate::format::thousands;
use egui::Ui;
use std::time::Duration;

pub fn show(
    ui: &mut Ui,
    folder: &FolderModel,
    selected: usize,
    watch: &WatchStatus,
    message: Option<&str>,
) {
    ui.horizontal(|ui| {
        let n = folder.len();
        ui.label(format!(
            "{} {}",
            thousands(n as u64),
            if n == 1 { "item" } else { "items" }
        ));
        if selected > 0 {
            ui.separator();
            ui.label(format!(
                "{} {} selected",
                thousands(selected as u64),
                if selected == 1 { "item" } else { "items" }
            ));
        }
        ui.separator();
        match folder.state() {
            LoadState::Loading => {
                ui.spinner();
                ui.label("Loading");
            }
            LoadState::Done => {
                if let (Some(first), Some(done)) = (folder.first_rows_after(), folder.done_after())
                {
                    ui.weak(format!("listed in {} (first rows {})", ms(done), ms(first)));
                }
                match folder.sort_took() {
                    Some(took) if folder.fully_sorted() => {
                        ui.separator();
                        ui.weak(format!("sorted in {}", ms(took)));
                    }
                    _ if folder.len() > 0 => {
                        ui.separator();
                        ui.weak("Sorting");
                    }
                    _ => {}
                }
            }
            LoadState::Failed(err) => {
                ui.colored_label(ui.visuals().error_fg_color, err);
            }
        }
        if let WatchStatus::Off(why) = watch {
            ui.separator();
            ui.weak("Not watching (F5 to refresh)")
                .on_hover_text(format!("Changes do not show up by themselves: {why}"));
        }
        if let Some(message) = message {
            ui.separator();
            ui.colored_label(ui.visuals().error_fg_color, message);
        }
    });
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1e3)
}
