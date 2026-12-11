//! Status bar: item count, load progress and errors.

use crate::folder::{FolderModel, LoadState};
use crate::format::thousands;
use egui::Ui;
use std::time::Duration;

pub fn show(ui: &mut Ui, folder: &FolderModel, selected: Option<usize>) {
    ui.horizontal(|ui| {
        let n = folder.len();
        ui.label(format!(
            "{} {}",
            thousands(n as u64),
            if n == 1 { "item" } else { "items" }
        ));
        if selected.is_some() {
            ui.separator();
            ui.label("1 item selected");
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
    });
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1e3)
}
