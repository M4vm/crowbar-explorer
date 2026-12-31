//! The copy queue, docked above the status bar: folded, one line for the
//! job running (progress, speed, time left, Pause, Show queue); opened,
//! each copy or move with Pause/Resume, Cancel and Dismiss.

use std::time::Duration;

use crowbar_fs_engine::{CopyKind, CopyPhase, JobId, JobView};
use egui::{Color32, RichText, Ui};

use crate::format;
use crate::ui::command_bar::{self, glyph};

/// What was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueAsk {
    Pause(JobId),
    Resume(JobId),
    Cancel(JobId),
    Dismiss(JobId),
    /// Copy what failed again with Windows' own copy (it can ask for
    /// administrator rights).
    Retry(JobId),
    /// The programs holding the files that were in use.
    WhoUses(JobId),
    ClearEnded,
    Verify(bool),
    Hide,
    Show,
}

/// Rows shown before the list scrolls.
const MAX_ROWS: f32 = 4.0;

pub fn show(ui: &mut Ui, jobs: &[JobView], verify: bool) -> Option<QueueAsk> {
    let mut ask = None;
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new("Copy queue").font(crate::ui::semibold(14.0)));
        let running = jobs.iter().filter(|j| !j.phase.ended()).count();
        if running > 1 {
            let muted = crate::theme::muted(ui.visuals());
            ui.label(RichText::new(format!("{running} jobs, one at a time")).color(muted));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("Hide queue  \u{25BE}")
                .on_hover_text("Fold the queue to one line (it goes on)")
                .clicked()
            {
                ask = Some(QueueAsk::Hide);
            }
            let ended = jobs.iter().any(|j| j.phase.ended());
            if ui
                .add_enabled(ended, egui::Button::new("Clear finished"))
                .clicked()
            {
                ask = Some(QueueAsk::ClearEnded);
            }
            let mut on = verify;
            if ui
                .checkbox(&mut on, "Verify copies")
                .on_hover_text(
                    "Read each copy back from the disk and compare it with the original. \
                     Slower: every file is read twice more.",
                )
                .changed()
            {
                ask = Some(QueueAsk::Verify(on));
            }
        });
    });
    let row = ui.text_style_height(&egui::TextStyle::Body) * 2.0 + 22.0;
    egui::ScrollArea::vertical()
        .max_height(row * MAX_ROWS)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for job in jobs {
                let y = ui.cursor().top() + 4.0;
                ui.painter().hline(
                    ui.max_rect().x_range(),
                    y,
                    egui::Stroke::new(1.0, crate::theme::hairline(ui.visuals())),
                );
                ui.add_space(12.0);
                if let Some(a) = job_row(ui, job) {
                    ask = Some(a);
                }
            }
        });
    ui.add_space(2.0);
    ask
}

fn job_row(ui: &mut Ui, job: &JobView) -> Option<QueueAsk> {
    let mut ask = None;
    let ended = job.phase.ended();
    ui.horizontal(|ui| {
        let g = match job.kind {
            CopyKind::Copy => glyph::COPY,
            CopyKind::Move => glyph::CUT,
        };
        ui.label(command_bar::icon(ui, g, ""));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let id = job.id;
            if ended {
                if ui
                    .button(command_bar::icon(ui, '\u{E711}', "Dismiss"))
                    .on_hover_text("Dismiss")
                    .clicked()
                {
                    ask = Some(QueueAsk::Dismiss(id));
                }
                if job.problem_count > 0
                    && ui
                        .button(if cfg!(windows) {
                            "Retry with Windows"
                        } else {
                            "Try again"
                        })
                        .on_hover_text(if cfg!(windows) {
                            "Copy what failed again with Windows' own copy, \
                             which can ask for administrator rights"
                        } else {
                            "Copy what failed again"
                        })
                        .clicked()
                {
                    ask = Some(QueueAsk::Retry(id));
                }
                if job.problems.iter().any(|p| p.in_use)
                    && ui
                        .button("Who's using it")
                        .on_hover_text("The programs that had files open, to close them")
                        .clicked()
                {
                    ask = Some(QueueAsk::WhoUses(id));
                }
            } else {
                if ui
                    .button(command_bar::icon(ui, '\u{E711}', "Cancel"))
                    .on_hover_text(match job.kind {
                        CopyKind::Copy => "Cancel: what is copied stays",
                        CopyKind::Move => "Cancel: what is not moved stays where it is",
                    })
                    .clicked()
                {
                    ask = Some(QueueAsk::Cancel(id));
                }
                let (g, word, a) = if job.paused {
                    ('\u{E768}', "Resume", QueueAsk::Resume(id))
                } else {
                    ('\u{E769}', "Pause", QueueAsk::Pause(id))
                };
                if ui
                    .button(command_bar::icon(ui, g, word))
                    .on_hover_text(word)
                    .clicked()
                {
                    ask = Some(a);
                }
            }
            // Last, in the room the buttons leave.
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(title(job)).truncate())
            });
        });
    });
    match job.phase {
        CopyPhase::Copying | CopyPhase::Removing => {
            // The gauge in the accent (muted while paused), its figures
            // in mono under it.
            let (bar, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
            let visuals = ui.visuals();
            let ink = if job.paused {
                visuals.weak_text_color()
            } else {
                crate::theme::accent(visuals)
            };
            crate::ui::gauge(
                ui.painter(),
                bar,
                job.fraction() as f32,
                ink,
                crate::theme::control_line(visuals),
                visuals.panel_fill,
            );
            let muted = crate::theme::muted(ui.visuals());
            ui.label(
                RichText::new(progress_text(job))
                    .font(egui::FontId::monospace(11.0))
                    .color(ui.visuals().weak_text_color()),
            );
            if let Some(current) = job.current.as_ref().and_then(|c| c.file_name()) {
                // Display only.
                let current = RichText::new(current.to_string_lossy());
                ui.add(egui::Label::new(current.small().color(muted)).truncate());
            }
        }
        CopyPhase::Counting => {
            ui.weak(format!(
                "Counting: {} files, {}",
                format::thousands(job.files_total),
                format::total(job.bytes_total)
            ));
        }
        CopyPhase::Waiting => {
            ui.weak("Waiting for the job before it");
        }
        CopyPhase::Done | CopyPhase::Cancelled => {
            ui.weak(summary(job));
        }
    }
    if job.problem_count > 0 {
        let text = format!(
            "{} {}",
            format::thousands(job.problem_count as u64),
            if job.problem_count == 1 {
                "problem"
            } else {
                "problems"
            }
        );
        ui.label(RichText::new(text).color(ui.visuals().error_fg_color))
            .on_hover_ui(|ui| problems(ui, job));
    }
    ask
}

/// "Copying "photos" to Backup", "Moved 3 items to Downloads"...
fn title(job: &JobView) -> String {
    let what = match job.sources.as_slice() {
        [one] => one.file_name().map_or_else(
            || one.display().to_string(),
            // Display only.
            |n| {
                format!(
                    "\u{201C}{}\u{201D}",
                    format::short_name(&n.to_string_lossy())
                )
            },
        ),
        many => format!("{} items", format::thousands(many.len() as u64)),
    };
    let to = format::short_name(&crate::app::folder_name(&job.dest));
    let verb = match (job.kind, job.phase) {
        (CopyKind::Copy, CopyPhase::Done) => "Copied",
        (CopyKind::Move, CopyPhase::Done) => "Moved",
        (CopyKind::Copy, CopyPhase::Cancelled) => "Cancelled copying",
        (CopyKind::Move, CopyPhase::Cancelled) => "Cancelled moving",
        (CopyKind::Copy, _) => "Copying",
        (CopyKind::Move, _) => "Moving",
    };
    let paused = if job.paused && !job.phase.ended() {
        "Paused: "
    } else {
        ""
    };
    format!("{paused}{verb} {what} to {to}")
}

/// "42% · 1.2 GB of 3.0 GB · 85 MB/s · 2 min left"
fn progress_text(job: &JobView) -> String {
    let share = job.fraction() * 100.0;
    let mut parts = vec![
        format!("{share:.0}%"),
        format!(
            "{} of {}{}",
            format::total(job.bytes_done),
            format::total(job.bytes_total),
            if job.checking { " copied" } else { "" }
        ),
        format!(
            "{} of {} files",
            format::thousands(job.files_done),
            format::thousands(job.files_total)
        ),
    ];
    if job.checking {
        parts.push(format!("{} checked", format::total(job.checked_bytes)));
    }
    if job.phase == CopyPhase::Removing {
        parts.push("removing the originals".into());
    } else if job.paused {
        parts.push("paused".into());
    } else if let (Some(rate), Some(eta)) = (job.rate(), job.eta()) {
        parts.push(format!("{}/s", format::total(rate as u64)));
        parts.push(format!("{} left", duration(eta)));
    }
    parts.join("  \u{B7}  ")
}

/// The folded queue: one line for the job running (or the last one ended).
pub fn line(ui: &mut Ui, jobs: &[JobView]) -> Option<QueueAsk> {
    let mut ask = None;
    let running: Vec<&JobView> = jobs.iter().filter(|j| !j.phase.ended()).collect();
    let shown = running.first().copied().or(jobs.last());
    let job = shown?;
    let ended = job.phase.ended();
    let buttons = |ui: &mut Ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        if running.is_empty()
            && ui
                .add(egui::Button::new("Clear").frame(false))
                .on_hover_text("Clear the finished jobs")
                .clicked()
        {
            ask = Some(QueueAsk::ClearEnded);
        }
        if ui
            .add(egui::Button::new("Show queue  \u{25B4}").frame(false))
            .clicked()
        {
            ask = Some(QueueAsk::Show);
        }
        if running.len() > 1 {
            ui.weak(format!("+{} waiting", running.len() - 1));
        }
        if !ended {
            let (word, a) = if job.paused {
                ("Resume", QueueAsk::Resume(job.id))
            } else {
                ("Pause", QueueAsk::Pause(job.id))
            };
            if ui.add(egui::Button::new(word).frame(false)).clicked() {
                ask = Some(a);
            }
        }
    };
    crate::ui::status::bar(ui, buttons, |ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        let room = ui.available_width();
        ui.scope(|ui| {
            // How far it is stays in view beside a long name.
            ui.set_max_width((room - 420.0).max(room * 0.4));
            ui.add(egui::Label::new(crate::ui::strong(ui, title(job))).truncate());
        });
        if ended {
            ui.add(egui::Label::new(RichText::new(summary(job)).weak()).truncate());
            return;
        }
        let long = (room * 0.25).min(220.0);
        let (bar, _) = ui.allocate_exact_size(egui::vec2(long, 4.0), egui::Sense::hover());
        let visuals = ui.visuals();
        // The gauge, in the accent: the one live thing on the screen.
        let ink = if job.paused {
            visuals.weak_text_color()
        } else {
            crate::theme::accent(visuals)
        };
        crate::ui::gauge(
            ui.painter(),
            bar,
            job.fraction() as f32,
            ink,
            crate::theme::control_line(visuals),
            visuals.panel_fill,
        );
        ui.add(egui::Label::new(short_progress(job)).truncate());
    });
    ask
}

/// "64% · 412 MB/s · 9 s left", for the folded queue.
fn short_progress(job: &JobView) -> String {
    let mut parts = vec![format!("{:.0}%", job.fraction() * 100.0)];
    if job.phase == CopyPhase::Counting {
        parts = vec!["Counting".into()];
    } else if job.phase == CopyPhase::Waiting {
        parts = vec!["Waiting".into()];
    } else if job.paused {
        parts.push("paused".into());
    } else if let (Some(rate), Some(eta)) = (job.rate(), job.eta()) {
        parts.push(format!("{}/s", format::total(rate as u64)));
        parts.push(format!("{} left", duration(eta)));
    }
    parts.join(" \u{B7} ")
}

/// "1,234 files, 3.0 GB in 42 s, all verified".
fn summary(job: &JobView) -> String {
    let files = if job.files_done < job.files_total {
        format!(
            "{} of {} files",
            format::thousands(job.files_done),
            format::thousands(job.files_total)
        )
    } else if job.files_done == 1 {
        "1 file".to_owned()
    } else {
        format!("{} files", format::thousands(job.files_done))
    };
    let mut s = format!(
        "{files}, {} in {}",
        format::total(job.bytes_done),
        duration(job.active)
    );
    if job.verified > 0 {
        if job.verified == job.files_done {
            s.push_str(", all verified");
        } else {
            s.push_str(&format!(", {} verified", format::thousands(job.verified)));
        }
    }
    if let Some(rate) = job.rate() {
        s.push_str(&format!(" ({}/s)", format::total(rate as u64)));
    }
    s
}

fn problems(ui: &mut Ui, job: &JobView) {
    for p in job.problems.iter().take(12) {
        ui.label(problem_text(p));
    }
    let more = job.problem_count.saturating_sub(12);
    if more > 0 {
        ui.weak(format!("and {} more", format::thousands(more as u64)));
    }
    if job.problems.iter().any(|p| p.denied) {
        ui.colored_label(
            Color32::PLACEHOLDER,
            "Access denied: \"Retry with Windows\" can ask for administrator rights.",
        );
    }
}

/// "C:\\a\\b.pst: The process cannot access the file... (in use by Outlook)".
fn problem_text(p: &crowbar_fs_engine::CopyProblem) -> String {
    let mut s = format!("{}: {}", p.path.display(), p.what);
    if !p.in_use_by.is_empty() {
        s.push_str(&format!(" (in use by {})", p.in_use_by.join(", ")));
    }
    s
}

/// "42 s", "3 min", "1 h 5 min".
pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn job(kind: CopyKind, phase: CopyPhase, sources: &[&str]) -> JobView {
        JobView {
            id: 1,
            kind,
            sources: Arc::new(sources.iter().map(PathBuf::from).collect()),
            dest: PathBuf::from(r"D:\Backup"),
            phase,
            paused: false,
            files_total: 10,
            files_done: 4,
            bytes_total: 1000,
            bytes_done: 400,
            verified: 0,
            checking: false,
            checked_bytes: 0,
            current: None,
            problems: Arc::default(),
            problem_count: 0,
            active: Duration::from_secs(4),
        }
    }

    #[test]
    fn a_long_name_leaves_the_buttons_on_the_window() {
        let long = format!("/x/{}.tar.gz", "a long name ".repeat(20));
        for phase in [CopyPhase::Copying, CopyPhase::Done] {
            let mut job = job(CopyKind::Copy, phase, &[&long]);
            job.dest = PathBuf::from(format!("/{}", "another long one ".repeat(20)));
            job.current = Some(PathBuf::from(&long));
            assert!(
                title(&job).contains(".tar.gz\u{201D} to another"),
                "{}",
                title(&job)
            );
            let jobs = [job];
            for width in [480.0, 800.0, 1100.0] {
                let folded = crate::ui::status::drawn(width, |ui| {
                    line(ui, &jobs);
                });
                let show_queue = folded.iter().find(|(t, _)| t.starts_with("Show queue"));
                let left = show_queue.unwrap().1.min;
                assert!(folded[..]
                    .iter()
                    .any(|(t, x)| t.starts_with("Cop") && x.max < left));
                let row = crate::ui::status::drawn(width, |ui| {
                    job_row(ui, &jobs[0]);
                });
                for (text, x) in folded.iter().chain(&row) {
                    // A glyph's soft edge may reach a little further.
                    let inside = x.min >= -1.0 && x.max <= width + 1.0;
                    assert!(inside, "{width}: {text:?} at {x:?}");
                }
            }
        }
    }

    #[test]
    #[cfg(windows)] // Windows paths.
    fn titles_say_what_goes_where() {
        let one = job(CopyKind::Copy, CopyPhase::Copying, &[r"C:\photos"]);
        assert_eq!(title(&one), "Copying \u{201C}photos\u{201D} to Backup");
        let mut many = job(CopyKind::Move, CopyPhase::Done, &[r"C:\a", r"C:\b"]);
        assert_eq!(title(&many), "Moved 2 items to Backup");
        many.phase = CopyPhase::Copying;
        many.paused = true;
        assert_eq!(title(&many), "Paused: Moving 2 items to Backup");
    }

    #[test]
    fn progress_shows_share_speed_and_time_left() {
        let j = job(CopyKind::Copy, CopyPhase::Copying, &[r"C:\a"]);
        let text = progress_text(&j);
        assert!(text.starts_with("40%"), "{text}");
        assert!(text.contains("4 of 10 files"), "{text}");
        assert!(text.contains("6 s left"), "{text}");
    }

    #[test]
    fn summaries_count_what_was_done() {
        let mut j = job(CopyKind::Copy, CopyPhase::Done, &[r"C:\a"]);
        assert!(
            summary(&j).starts_with("4 of 10 files, "),
            "{}",
            summary(&j)
        );
        (j.files_done, j.files_total) = (1, 1);
        assert!(summary(&j).starts_with("1 file, "), "{}", summary(&j));
        (j.files_done, j.files_total) = (10, 10);
        assert!(summary(&j).starts_with("10 files, "), "{}", summary(&j));
    }

    #[test]
    fn files_in_use_name_their_programs() {
        let mut p = crowbar_fs_engine::CopyProblem {
            path: PathBuf::from(r"C:\mail.pst"),
            what: "in use".into(),
            denied: false,
            in_use: true,
            in_use_by: vec!["Outlook".into()],
        };
        assert_eq!(problem_text(&p), r"C:\mail.pst: in use (in use by Outlook)");
        p.in_use_by.clear();
        assert_eq!(problem_text(&p), r"C:\mail.pst: in use");
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration(Duration::from_secs(42)), "42 s");
        assert_eq!(duration(Duration::from_secs(150)), "3 min");
        assert_eq!(duration(Duration::from_secs(3900)), "1 h 5 min");
    }

    #[test]
    fn the_folded_line_is_short() {
        let mut j = job(CopyKind::Copy, CopyPhase::Copying, &[r"C:\a"]);
        let text = short_progress(&j);
        assert!(text.starts_with("40% \u{B7} "), "{text}");
        assert!(text.ends_with("6 s left"), "{text}");
        j.paused = true;
        assert_eq!(short_progress(&j), "40% \u{B7} paused");
        j.phase = CopyPhase::Counting;
        assert_eq!(short_progress(&j), "Counting");
    }
}
