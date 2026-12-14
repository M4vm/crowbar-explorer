//! Status bar: item count, load progress, errors and the last command's
//! error; at the right, the search index and the offers to set it up.

use crate::app::WatchStatus;
use crate::folder::{FolderModel, LoadState};
use crate::format::thousands;
use crate::search::{NoIndex, Source};
use crowbar_index::proto::{VolumeState, VolumeStatus};
use egui::Ui;
use std::time::Duration;

pub fn show(
    ui: &mut Ui,
    folder: &FolderModel,
    selected: usize,
    watch: &WatchStatus,
    message: Option<&str>,
    busy: Option<&str>,
) {
    let n = folder.len();
    match folder.search_total() {
        Some(total) => {
            ui.label(results_count(n as u64, total));
        }
        None => {
            ui.label(format!(
                "{} {}",
                thousands(n as u64),
                if n == 1 { "item" } else { "items" }
            ));
        }
    }
    {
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
                let verb = if folder.is_results() {
                    "searched"
                } else {
                    "listed"
                };
                if let (Some(first), Some(done)) = (folder.first_rows_after(), folder.done_after())
                {
                    ui.weak(format!("{verb} in {} (first rows {})", ms(done), ms(first)));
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
        match watch {
            WatchStatus::Off(why) => {
                ui.separator();
                ui.weak("Not watching (F5 to refresh)")
                    .on_hover_text(format!("Changes do not show up by themselves: {why}"));
            }
            WatchStatus::Archive => {
                ui.separator();
                ui.weak("Archive: read-only")
                    .on_hover_text("Open or copy items to work with them, or use Extract all");
            }
            WatchStatus::Starting | WatchStatus::Watching => {}
        }
        if let Some(busy) = busy {
            ui.separator();
            ui.spinner();
            ui.label(busy);
        }
        if let Some(message) = message {
            ui.separator();
            ui.colored_label(ui.visuals().error_fg_color, message);
        }
    }
}

/// "12 results", or "10,000 of 48,213 results" past the limit.
fn results_count(shown: u64, total: u64) -> String {
    let word = if total == 1 { "result" } else { "results" };
    if total > shown {
        format!("{} of {} {word}", thousands(shown), thousands(total))
    } else {
        format!("{} {word}", thousands(shown))
    }
}

/// What the user asked for from the index line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexAsk {
    /// Install (or update) the helper service: one admin prompt.
    Install,
    /// Restart Crowbar as administrator, indexing in this process.
    Restart,
}

/// The index line, drawn right to left from the bar's right end. `busy`:
/// an admin prompt is open, so the offers are off.
pub fn index(
    ui: &mut Ui,
    source: &Source,
    volumes: &[VolumeStatus],
    busy: bool,
) -> Option<IndexAsk> {
    let mut ask = None;
    let offers = |ui: &mut Ui, install: &str, ask: &mut Option<IndexAsk>| {
        let restart = ui
            .add_enabled(!busy, egui::Button::new("Restart as administrator").small())
            .on_hover_text(
                "Index in this window instead. Dropping files from other programs \
                 into an administrator window does not work.",
            );
        if restart.clicked() {
            *ask = Some(IndexAsk::Restart);
        }
        let tip = "Installs a small Windows service that keeps a name index of your \
                   fixed NTFS drives, so search is instant everywhere. Search results can \
                   show names in folders you cannot open.";
        if ui
            .add_enabled(!busy, egui::Button::new(install).small())
            .on_hover_text(tip)
            .clicked()
        {
            *ask = Some(IndexAsk::Install);
        }
    };
    match source {
        Source::Starting => {
            ui.weak("Index: connecting");
        }
        Source::Helper | Source::InProcess => {
            let (text, tip) = volumes_line(volumes);
            let label = ui.weak(text).on_hover_text(tip);
            if *source == Source::InProcess {
                label.on_hover_text("Running as administrator: the index lives in this window, and dropping files from other programs does not work.");
            }
        }
        Source::Walk(NoIndex::NotRunning) => {
            offers(ui, "Index all drives (one admin prompt)", &mut ask);
            ui.weak("No index: search walks the open folder");
        }
        Source::Walk(NoIndex::Version { helper }) => {
            offers(ui, "Update the helper (admin prompt)", &mut ask);
            ui.weak(format!(
                "The index helper is out of date (version {helper})"
            ));
        }
        Source::Walk(NoIndex::Failed(why)) => {
            offers(ui, "Reinstall the helper (admin prompt)", &mut ask);
            ui.colored_label(ui.visuals().warn_fg_color, "Index unavailable")
                .on_hover_text(why);
        }
        Source::Walk(NoIndex::Unsupported) => {}
    }
    ask
}

/// One line for the index's drives, and a tooltip with each one.
fn volumes_line(volumes: &[VolumeStatus]) -> (String, String) {
    if volumes.is_empty() {
        return ("Index: starting".into(), String::new());
    }
    let records: u64 = volumes.iter().map(|v| v.records).sum();
    let busy: Vec<&str> = volumes
        .iter()
        .filter(|v| v.state != VolumeState::Ready)
        .map(|v| v.root.trim_end_matches('\\'))
        .collect();
    let drives: Vec<&str> = volumes
        .iter()
        .map(|v| v.root.trim_end_matches('\\'))
        .collect();
    let text = if busy.is_empty() {
        format!(
            "Index: {} \u{b7} {} items",
            drives.join(" "),
            thousands(records)
        )
    } else {
        format!("Index: reading {}", busy.join(" "))
    };
    let tip = volumes
        .iter()
        .map(|v| {
            let state = match v.state {
                VolumeState::Loading => "loading",
                VolumeState::Ready => "ready",
                VolumeState::Rebuilding => "rebuilding",
                VolumeState::Stopped => "stopped",
            };
            let mut line = format!(
                "{} {state}: {} items, {:.0} MB",
                v.root,
                thousands(v.records),
                v.memory as f64 / 1e6
            );
            if !v.detail.is_empty() {
                line.push_str(&format!(" ({})", v.detail));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n");
    (text, tip)
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1e3)
}

/// The view buttons at the status bar's right end, as in Explorer: details
/// and large icons. Returns the one clicked. Laid out right to left.
pub fn view_buttons(ui: &mut egui::Ui, view: crate::app::View) -> Option<crate::app::View> {
    use crate::app::View;
    let grid = matches!(view, View::Grid(_));
    let mut clicked = None;
    let buttons = [
        (
            true,
            "Large icons (Ctrl+Shift+2)",
            View::Grid(crate::ui::grid::LARGE),
        ),
        (false, "Details (Ctrl+Shift+6)", View::Details),
    ];
    for (is_grid, tip, target) in buttons {
        let size = egui::Vec2::splat(ui.text_style_height(&egui::TextStyle::Body) + 4.0);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        let on = is_grid == grid;
        let visuals = ui.style().interact_selectable(&response, on);
        if on || response.hovered() {
            ui.painter().rect_filled(rect, 2.0, visuals.weak_bg_fill);
        }
        paint_view_icon(ui, rect.shrink(4.0), is_grid, visuals.fg_stroke.color);
        if response.on_hover_text(tip).clicked() && !on {
            clicked = Some(target);
        }
    }
    clicked
}

/// The preview pane's toggle: a framed page with a picture area on its
/// right. True when clicked.
pub fn preview_button(ui: &mut egui::Ui, open: bool) -> bool {
    let size = egui::Vec2::splat(ui.text_style_height(&egui::TextStyle::Body) + 4.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let visuals = ui.style().interact_selectable(&response, open);
    if open || response.hovered() {
        ui.painter().rect_filled(rect, 2.0, visuals.weak_bg_fill);
    }
    let r = rect.shrink(4.0);
    let color = visuals.fg_stroke.color;
    let p = ui.painter();
    p.rect_stroke(
        r,
        1.0,
        egui::Stroke::new(1.0, color),
        egui::StrokeKind::Inside,
    );
    let pane = egui::Rect::from_min_max(egui::pos2(r.center().x + 1.0, r.top()), r.max);
    p.rect_filled(pane, 1.0, color);
    response.on_hover_text("Preview pane (Alt+P)").clicked()
}

/// Four squares for the grid; three lines for details.
fn paint_view_icon(ui: &egui::Ui, r: egui::Rect, grid: bool, color: egui::Color32) {
    let p = ui.painter();
    if grid {
        let half = (r.width() - 2.0) / 2.0;
        for (x, y) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let min = r.min + egui::vec2(x * (half + 2.0), y * (half + 2.0));
            p.rect_filled(
                egui::Rect::from_min_size(min, egui::Vec2::splat(half)),
                1.0,
                color,
            );
        }
    } else {
        let stroke = egui::Stroke::new(1.5, color);
        for i in 0..3 {
            let y = r.top() + 1.0 + i as f32 * (r.height() - 2.0) / 2.0;
            p.hline(r.x_range(), y, stroke);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_counts_say_when_more_match() {
        assert_eq!(results_count(1, 1), "1 result");
        assert_eq!(results_count(12, 12), "12 results");
        assert_eq!(results_count(10_000, 48_213), "10,000 of 48,213 results");
    }

    #[test]
    fn the_index_line_sums_drives() {
        let v = |root: &str, state, records| VolumeStatus {
            root: root.into(),
            state,
            records,
            memory: 0,
            detail: String::new(),
        };
        let ready = [
            v("C:\\", VolumeState::Ready, 1_000),
            v("E:\\", VolumeState::Ready, 500),
        ];
        assert_eq!(volumes_line(&ready).0, "Index: C: E: \u{b7} 1,500 items");
        let loading = [
            v("C:\\", VolumeState::Ready, 1),
            v("E:\\", VolumeState::Loading, 0),
        ];
        assert_eq!(volumes_line(&loading).0, "Index: reading E:");
    }
}
