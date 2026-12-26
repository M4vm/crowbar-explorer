//! Dragging files on Linux: the app's side of `shell/dragdrop/linux.rs`.
//! Windows runs a drag inside one call; here it goes on from frame to frame.

use super::CrowbarApp;
use crate::shell::dragdrop::linux::{clear, lock, Flight, Judge, Load, Says, Stage};
use crate::shell::dragdrop::{Allowed, Keys, Kind};
use std::path::Path;
use std::sync::Arc;

/// A drag of the selection, until the button is let go or Esc.
pub(super) struct Carry {
    judge: Judge,
    /// The same drag, as handed to the desktop.
    flight: Arc<Flight>,
}

impl CrowbarApp {
    /// Starts dragging the selection (asked for by `row_drag`).
    pub(super) fn start_drag(&mut self, ctx: &egui::Context) {
        // Let go already (a quick flick): nothing to drag.
        if !ctx.input(|i| i.pointer.primary_down()) {
            return;
        }
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        self.message = None;
        let both = Allowed {
            copy: true,
            moving: true,
        };
        let load = Arc::new(Load::new(paths, both));
        let notify = ctx.clone();
        self.carry = Some(Carry {
            flight: self.desktop.drag(&load),
            judge: Judge::new(load, move || notify.request_repaint()),
        });
    }

    /// The drag under way: follows the pointer, drops, or stops on Esc.
    /// Before the list handles its keys: Esc must not clear the selection.
    pub(super) fn carry_on(&mut self, ctx: &egui::Context) {
        let (over, dropped) = ctx.input(|i| {
            let files = &i.raw;
            (
                !files.hovered_files.is_empty(),
                !files.dropped_files.is_empty(),
            )
        });
        self.desktop.files(over, dropped);
        // Only a window that was drawn can come to the front.
        if ctx.cumulative_frame_nr() >= 2 {
            if let Some(leave) = self.leave.take() {
                self.desktop.started(&leave);
            }
        }
        let Some(mut carry) = self.carry.take() else {
            return;
        };
        if take_escape(ctx) {
            self.desktop.cancel();
            if carry.flight.stage() != Stage::Here {
                self.release_left = true;
            }
            clear(&mut lock(&self.zone));
            return;
        }
        let (at, down, keys) = ctx.input(|i| {
            let keys = Keys {
                ctrl: i.modifiers.command,
                shift: i.modifiers.shift,
            };
            (i.pointer.latest_pos(), i.pointer.primary_down(), keys)
        });
        match carry.flight.stage() {
            Stage::Here => {}
            // The desktop's thread watches the pointer and sends the drop.
            Stage::Away => {
                self.carry = Some(carry);
                return;
            }
            Stage::Over => {
                // The desktop may have taken the button's release: egui then
                // still thinks it is down.
                self.release_left = down;
                ctx.request_repaint();
                return;
            }
        }
        // Past the window's edge there is nothing to drop on.
        let at = at.filter(|at| ctx.content_rect().contains(*at));
        let mut zone = lock(&self.zone);
        let plan = at.and_then(|at| carry.judge.plan(&zone, at, keys));
        if down {
            match at {
                Some(at) => {
                    carry.judge.show(&mut zone, at, plan.as_ref());
                }
                None => clear(&mut zone),
            }
            drop(zone);
            self.carry = Some(carry);
            return;
        }
        clear(&mut zone);
        drop(zone);
        if let Some(dropped) = plan.and_then(|plan| carry.judge.dropped(plan)) {
            self.take_drop(dropped);
        }
        ctx.request_repaint();
    }

    /// The panes are drawn: the zone is whole.
    pub(super) fn end_zone(&self) {
        lock(&self.zone).drawn();
    }

    /// The label under the pointer: what a drop here would do.
    pub(super) fn show_drag_label(&self, ctx: &egui::Context) {
        let Some(says) = lock(&self.zone).says.clone() else {
            // Over another program, which has its own say.
            if self.carry.is_some() {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            }
            return;
        };
        ctx.set_cursor_icon(match says.does {
            Some((Kind::Copy, _)) => egui::CursorIcon::Copy,
            Some((Kind::Move, _)) => egui::CursorIcon::Grabbing,
            None => egui::CursorIcon::NoDrop,
        });
        let visuals = &ctx.global_style().visuals;
        let color = if says.does.is_some() {
            visuals.text_color()
        } else {
            crate::theme::muted(visuals)
        };
        let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("drag label"));
        let painter = ctx.layer_painter(layer);
        let mut job = egui::text::LayoutJob::simple_singleline(
            words(&says),
            egui::FontId::proportional(12.5),
            color,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(320.0);
        let galley = painter.layout_job(job);
        let size = galley.size() + egui::vec2(16.0, 8.0);
        // Beside the pointer, and wholly in the window.
        let window = ctx.content_rect();
        let max = (window.max - size).max(window.min);
        let corner = (says.at + egui::vec2(16.0, 18.0)).clamp(window.min, max);
        let rect = egui::Rect::from_min_size(corner, size);
        painter.rect(
            rect,
            4.0,
            visuals.panel_fill,
            egui::Stroke::new(1.0, crate::theme::control_line(visuals)),
            egui::StrokeKind::Inside,
        );
        painter.galley(rect.min + egui::vec2(8.0, 4.0), galley, color);
    }
}

/// "Move to inbox", "Copy to inbox"; what is dragged where it cannot go.
fn words(says: &Says) -> String {
    let name = |folder: &Path| super::folder_name(folder);
    match &says.does {
        Some((Kind::Copy, into)) => format!("Copy to {}", name(into)),
        Some((Kind::Move, into)) => format!("Move to {}", name(into)),
        None => says.what.clone(),
    }
}

/// Esc was pressed, with any other keys held; nothing else hears of it.
fn take_escape(ctx: &egui::Context) -> bool {
    let is_escape = |event: &egui::Event| {
        matches!(
            event,
            egui::Event::Key {
                key: egui::Key::Escape,
                pressed: true,
                ..
            }
        )
    };
    ctx.input_mut(|i| {
        let before = i.events.len();
        i.events.retain(|event| !is_escape(event));
        i.events.len() != before
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_label_says_what_a_drop_does() {
        let mut says = Says {
            at: egui::Pos2::ZERO,
            does: Some((Kind::Move, "/home/me/inbox".into())),
            what: "3 items".into(),
        };
        assert_eq!(words(&says), "Move to inbox");
        says.does = Some((Kind::Copy, "/".into()));
        assert_eq!(words(&says), "Copy to /");
        says.does = None;
        assert_eq!(words(&says), "3 items");
    }
}
