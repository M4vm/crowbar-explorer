//! The "Who's using it?" window: the programs holding the chosen files,
//! each with Show, Close and End task. Esc or a click outside closes it.

use crate::locks::{Locks, LocksAsk};
use crowbar_fs_engine::locks::{Found, Locker, LockerKind, MAX_ITEMS};
use egui::{Color32, RichText, Ui};

const WIDTH: f32 = 480.0;

/// Draws the window; what was asked, if anything.
pub fn show(ctx: &egui::Context, locks: &Locks) -> Option<LocksAsk> {
    let mut ask = None;
    let frame = crate::ui::dialog_frame(&ctx.global_style());
    let edges = frame.total_margin().sum().y;
    let modal = egui::Modal::new(egui::Id::unique("who is using it"))
        .frame(frame)
        .show(ctx, |ui| {
            crate::ui::dialog_style(ui);
            ui.set_width(WIDTH.min(ctx.content_rect().width() - 64.0));
            crate::ui::dialog_title(ui, format!("Who's using {}", locks.what()));
            let list = crate::ui::dialog_list(ui, edges, 320.0);
            let mut list_end = ui.min_rect().height();
            match &locks.found {
                None => {
                    ui.horizontal(|ui| {
                        crate::ui::spinner(ui);
                        ui.label(looking_text(locks.progress));
                    });
                }
                Some(Err(e)) => {
                    ui.colored_label(ui.visuals().error_fg_color, format!("Cannot look: {e}"));
                }
                Some(Ok(found)) if found.lockers.is_empty() => {
                    let weak = ui.visuals().weak_text_color();
                    ui.label(RichText::new(nobody_text(found)).color(weak));
                    limits(ui, found);
                }
                Some(Ok(found)) => {
                    // In a short window what was not checked is said at the
                    // list's end, not in the little room it has.
                    let short = ctx.content_rect().height() < 480.0;
                    crate::ui::list_area(list.height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for l in &found.lockers {
                                let confirm = locks.confirm_end == Some((l.pid, l.started));
                                if let Some(a) = row(ui, l, confirm) {
                                    ask = Some(a);
                                }
                                let y = ui.cursor().top();
                                ui.painter().hline(
                                    ui.max_rect().x_range(),
                                    y,
                                    egui::Stroke::new(1.0, crate::theme::hairline(ui.visuals())),
                                );
                                ui.add_space(8.0);
                            }
                            if short {
                                limits(ui, found);
                            }
                        });
                    list_end = ui.min_rect().height();
                    if !short {
                        limits(ui, found);
                    }
                }
            }
            match &locks.note {
                Some(Ok(note)) if !note.is_empty() => {
                    ui.label(note);
                }
                Some(Err(e)) => {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                _ => {}
            }
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                let check = ui.add_enabled(!locks.looking, egui::Button::new("Check again"));
                if check.clicked() {
                    ask = Some(LocksAsk::Refresh);
                }
                if locks.looking && locks.found.is_some() {
                    crate::ui::spinner(ui);
                    ui.weak(looking_text(locks.progress));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if crate::ui::primary_button(ui, "Done", true).clicked() {
                        ask = Some(LocksAsk::Dismiss);
                    }
                });
            });
            list.end(ui, list_end);
        });
    if modal.should_close() && ask.is_none() {
        ask = Some(LocksAsk::Dismiss);
    }
    ask
}

/// "Looking…", "Looking… 3,000 of 20,000 checked".
pub fn looking_text(progress: Option<(usize, usize)>) -> String {
    match progress {
        Some((done, total)) if total > 1 => format!(
            "Looking\u{2026} {} of {} checked",
            crate::format::thousands(done as u64),
            crate::format::thousands(total as u64)
        ),
        _ => "Looking\u{2026}".to_owned(),
    }
}

/// Said when no program was found: not that there is none, if some could
/// not be looked into.
fn nobody_text(found: &Found) -> &'static str {
    if found.unseen {
        "No program found using it"
    } else {
        "Nothing is using it now"
    }
}

/// What was not checked: past the cap, files Restart Manager failed on, or
/// (Linux) programs only root may look into.
fn limits(ui: &mut Ui, found: &Found) {
    if found.capped {
        ui.weak(format!(
            "Only the first {} files and folders inside were checked.",
            crate::format::thousands(MAX_ITEMS as u64)
        ));
    }
    if found.skipped > 0 {
        ui.weak(format!(
            "{} files could not be checked.",
            crate::format::thousands(found.skipped as u64)
        ));
    }
    if found.unseen {
        ui.weak("System programs and other users' programs could not be checked.");
    }
}

/// "window · PID 4312", "service Spooler · PID 2210".
pub fn detail(l: &Locker) -> String {
    let what = match (l.kind, &l.service) {
        (_, Some(s)) => format!("service {s}"),
        // Linux: a program of the desktop's, its windows unknown.
        (LockerKind::Window, _) if !cfg!(windows) && !l.windowed => "app".to_owned(),
        (LockerKind::Window, _) => "window".to_owned(),
        (LockerKind::Console | LockerKind::Other, _) if l.windowed => "window".to_owned(),
        (LockerKind::Service, _) => "service".to_owned(),
        (LockerKind::Explorer, _) => "Windows Explorer".to_owned(),
        (LockerKind::Console, _) => "console".to_owned(),
        (LockerKind::Critical, _) if !cfg!(windows) => "part of the system".to_owned(),
        (LockerKind::Critical, _) => "part of Windows".to_owned(),
        (LockerKind::Other, _) => "background".to_owned(),
    };
    if l.is_us() {
        format!("this window · PID {}", l.pid)
    } else {
        format!("{what} · PID {}", l.pid)
    }
}

fn row(ui: &mut Ui, l: &Locker, confirm: bool) -> Option<LocksAsk> {
    let mut ask = None;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let name = ui.label(RichText::new(&l.name).font(crate::ui::semibold(14.0)));
            if let Some(exe) = &l.exe {
                name.on_hover_text(exe.display().to_string());
            }
            // "window · PID 4312": the PID in mono like every figure.
            let muted = crate::theme::muted(ui.visuals());
            ui.label(
                RichText::new(detail(l))
                    .font(egui::FontId::monospace(11.0))
                    .color(muted),
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if confirm {
                if ui.button("Keep it").clicked() {
                    ask = Some(LocksAsk::KeepRunning);
                }
                // Windows' "danger" red: white text reads on it in both themes.
                let end = egui::Button::new(RichText::new("End task").color(Color32::WHITE))
                    .fill(Color32::from_rgb(0xC4, 0x2B, 0x1C));
                if ui.add(end).clicked() {
                    ask = Some(LocksAsk::End(l.clone()));
                }
                ui.label("Unsaved work in it is lost.");
                return;
            }
            if l.can_end()
                && ui
                    .button("End task")
                    .on_hover_text(if cfg!(windows) {
                        "End it at once, like Task Manager"
                    } else {
                        "End it at once (SIGKILL)"
                    })
                    .clicked()
            {
                ask = Some(LocksAsk::ConfirmEnd(l.clone()));
            }
            if l.can_close()
                && ui
                    .button("Close")
                    .on_hover_text(if cfg!(windows) {
                        "Close it as its X button does: it may ask to save"
                    } else {
                        "Ask it to quit (SIGTERM). Save your work in it first: \
                         most programs quit without asking"
                    })
                    .clicked()
            {
                ask = Some(LocksAsk::Close(l.clone()));
            }
            if l.windowed
                && !l.is_us()
                && ui
                    .button("Show")
                    .on_hover_text("Bring its window to the front")
                    .clicked()
            {
                ask = Some(LocksAsk::Show(l.clone()));
            }
        });
    });
    ask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_say_what_kind_and_which_process() {
        let mut l = Locker {
            pid: 4312,
            started: 1,
            name: "Word".into(),
            service: None,
            kind: LockerKind::Window,
            windowed: true,
            exe: None,
        };
        assert_eq!(detail(&l), "window · PID 4312");
        // Restart Manager calls some programs with windows consoles.
        l.kind = LockerKind::Console;
        assert_eq!(detail(&l), "window · PID 4312");
        l.windowed = false;
        assert_eq!(detail(&l), "console · PID 4312");
        l.kind = LockerKind::Service;
        l.service = Some("Spooler".into());
        assert_eq!(detail(&l), "service Spooler · PID 4312");
        l.pid = std::process::id();
        assert!(detail(&l).starts_with("this window"));
    }

    #[cfg(not(windows))]
    #[test]
    fn details_do_not_speak_of_windows_elsewhere() {
        let mut l = Locker {
            pid: 12,
            started: 1,
            name: "Kate".into(),
            service: None,
            kind: LockerKind::Window,
            windowed: false,
            exe: None,
        };
        assert_eq!(detail(&l), "app · PID 12");
        l.kind = LockerKind::Critical;
        assert_eq!(detail(&l), "part of the system · PID 12");
    }

    #[test]
    fn nobody_is_not_claimed_when_some_were_not_checked() {
        let mut found = Found::default();
        assert_eq!(nobody_text(&found), "Nothing is using it now");
        found.unseen = true;
        assert_eq!(nobody_text(&found), "No program found using it");
    }

    #[test]
    fn progress_shows_for_folders_only() {
        assert_eq!(looking_text(None), "Looking\u{2026}");
        assert_eq!(looking_text(Some((0, 1))), "Looking\u{2026}");
        assert_eq!(
            looking_text(Some((3_000, 20_000))),
            "Looking\u{2026} 3,000 of 20,000 checked"
        );
    }
}
