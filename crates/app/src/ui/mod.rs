//! Panels and widgets. Each module draws one part of the window.

pub mod address;
pub mod batch_rename;
pub mod command_bar;
pub mod context_menu;
pub mod disk_map;
pub mod explorer_switch;
mod filter_deck;
mod filter_hints;
pub mod grid;
pub mod launch;
pub mod locks;
mod long_list;
pub mod marquee;
pub mod nav_pane;
pub mod palette;
pub mod preview;
#[cfg(target_os = "linux")]
pub mod properties;
pub mod queue;
pub mod quick_filter;
pub mod rename;
pub mod search_box;
pub mod status;
pub mod suggest;
pub mod table;
pub mod title_bar;
pub mod trash;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The font family Segoe UI Semibold is installed under.
pub const SEMIBOLD: &str = "semibold";

static HAVE_SEMIBOLD: AtomicBool = AtomicBool::new(false);

/// Called once Segoe UI Semibold is installed.
pub fn semibold_installed() {
    HAVE_SEMIBOLD.store(true, Ordering::Relaxed);
}

/// Semibold text of `size`; the regular face without the font.
pub fn semibold(size: f32) -> egui::FontId {
    if HAVE_SEMIBOLD.load(Ordering::Relaxed) {
        egui::FontId::new(size, egui::FontFamily::Name(SEMIBOLD.into()))
    } else {
        egui::FontId::proportional(size)
    }
}

/// `text` in semibold, at the body size.
pub fn strong(ui: &egui::Ui, text: impl Into<String>) -> egui::RichText {
    let size = egui::TextStyle::Body.resolve(ui.style()).size;
    egui::RichText::new(text).font(semibold(size))
}

/// How often a spinner, or how far a job is, is drawn: 12 times a second,
/// not as often as the display can.
pub const TICK: Duration = Duration::from_millis(80);

/// A spinner as large as a button is high.
pub fn spinner(ui: &mut egui::Ui) {
    let size = ui.spacing().interact_size.y;
    spinner_of(ui, size);
}

/// A spinner of `size`.
pub fn spinner_of(ui: &mut egui::Ui, size: f32) {
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::new(egui::Role::ProgressIndicator));
    paint_spinner(ui, rect);
}

/// Paints a spinner in `rect`: it looks as egui's own, which draws the
/// window again as often as the display can.
pub fn paint_spinner(ui: &egui::Ui, rect: egui::Rect) {
    use std::f64::consts::TAU;
    if !ui.is_rect_visible(rect) {
        return;
    }
    ui.ctx().request_repaint_after(TICK);
    let radius = rect.height().min(rect.width()) / 2.0 - 2.0;
    let points = (radius.round() as u32).clamp(8, 128);
    let time = ui.input(|i| i.time);
    let (start, length) = (time * TAU, 240f64.to_radians() * time.sin());
    let arc = (0..points).map(|i| {
        let angle = start + length * f64::from(i) / f64::from(points);
        rect.center() + radius * egui::Vec2::angled(angle as f32)
    });
    let stroke = egui::Stroke::new(3.0, ui.visuals().strong_text_color());
    ui.painter().add(egui::Shape::line(arc.collect(), stroke));
}

/// What draws a file's picture: its thumbnail, else its type's icon.
pub struct Art<'a> {
    pub thumbs: &'a mut crate::thumbs::Thumbs,
    pub icons: &'a mut crate::icons::Icons,
}

/// Crowbar's gauge, its one mark for "how much": a drive's use, a folder's
/// size, a copy's progress. A thin rule, cut into quarters like a steel
/// rule's ticks by notches of the surface it sits on (`surface`), so a
/// glance reads a quarter, a half, three quarters.
pub fn gauge(
    painter: &egui::Painter,
    rect: egui::Rect,
    fraction: f32,
    fill: egui::Color32,
    track: egui::Color32,
    surface: egui::Color32,
) {
    let radius = (rect.height() / 2.0).min(2.0);
    painter.rect_filled(rect, radius, track);
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if fraction > 0.0 {
        let mut done = rect;
        done.set_width((rect.width() * fraction).max(rect.height().min(2.0)));
        painter.rect_filled(done, radius, fill);
    }
    for quarter in 1..4 {
        let x = (rect.left() + rect.width() * quarter as f32 / 4.0).round();
        painter.vline(x, rect.y_range(), egui::Stroke::new(1.0, surface));
    }
}

/// How wide [`keycap`] draws `keys`.
pub fn keycap_width(ui: &egui::Ui, keys: &str) -> f32 {
    let font = egui::FontId::monospace(11.0);
    let text = ui
        .painter()
        .layout_no_wrap(keys.to_owned(), font, egui::Color32::PLACEHOLDER);
    text.size().x + 10.0
}

/// A keyboard shortcut as a small key: mono letters on a raised step with a
/// hairline, its left edge at `left`, centred on `y`. Returns its width.
pub fn keycap(ui: &egui::Ui, left: f32, y: f32, keys: &str) -> f32 {
    let visuals = ui.visuals();
    let font = egui::FontId::monospace(11.0);
    let text =
        ui.painter()
            .layout_no_wrap(keys.to_owned(), font.clone(), crate::theme::muted(visuals));
    let size = egui::vec2(text.size().x + 10.0, 18.0);
    let rect = egui::Rect::from_min_size(egui::pos2(left, y - size.y / 2.0), size);
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, crate::theme::raised(visuals));
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, crate::theme::control_line(visuals)),
        egui::StrokeKind::Inside,
    );
    let at = egui::pos2(left + 5.0, y - capital_middle(ui, font));
    painter.galley(at, text, crate::theme::muted(visuals));
    size.x
}

/// How far below the top of a line of `font` the middle of its capitals is.
/// Not half the line: Cascadia Mono and Consolas leave more room below the
/// letters than above them.
fn capital_middle(ui: &egui::Ui, font: egui::FontId) -> f32 {
    let capital = ui
        .painter()
        .layout_no_wrap("H".to_owned(), font, egui::Color32::PLACEHOLDER);
    capital.mesh_bounds.center().y
}

/// A dialog's frame: the flyout surface, 24 inside, rounded 12, a hairline
/// and the window shadow.
pub fn dialog_frame(style: &egui::Style) -> egui::Frame {
    let v = &style.visuals;
    egui::Frame::new()
        .fill(v.window_fill)
        .stroke(egui::Stroke::new(1.0, crate::theme::control_line(v)))
        .corner_radius(12)
        .inner_margin(24)
        .shadow(v.window_shadow)
}

/// A list as high as its rows, `height` at most. (By itself egui makes it as
/// high as the window or menu around it was the last time, however little
/// was in it then.)
pub fn list_area(height: f32) -> egui::ScrollArea {
    egui::ScrollArea::vertical()
        .max_height(height)
        .min_scrolled_height(height)
}

/// A dialog's list, or all between its title and its buttons, `most` points
/// high at most, and never so high that what is under it leaves the window.
/// `edges` is the dialog's frame, above and below. Call `end` of the answer
/// at the end of the dialog.
pub fn dialog_list(ui: &egui::Ui, edges: f32, most: f32) -> DialogList {
    let id = ui.scope_id().with("under the list");
    let below = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or(0.0);
    let above = ui.min_rect().height();
    let room = ui.ctx().content_rect().height() - 16.0 - edges - above - below;
    DialogList {
        id,
        below,
        height: room.min(most).max(0.0),
    }
}

pub struct DialogList {
    /// The most the list may be high.
    pub height: f32,
    id: egui::Id,
    below: f32,
}

impl DialogList {
    /// `list_end` is how high the dialog's content was up to the list's end
    /// (its `min_rect`). When what is under the list has another height than
    /// the last time, the frame is drawn again.
    pub fn end(self, ui: &egui::Ui, list_end: f32) {
        let below = ui.min_rect().height() - list_end;
        if (below - self.below).abs() > 0.5 {
            ui.data_mut(|d| d.insert_temp(self.id, below));
            ui.ctx()
                .request_discard("what is under a dialog's list changed");
            ui.ctx().request_repaint();
        }
    }
}

/// Inside a dialog: fields, boxes and buttons get edges, the focused field
/// the accent, and controls room to aim at.
pub fn dialog_style(ui: &mut egui::Ui) {
    let line = crate::theme::control_line(ui.visuals());
    let accent = crate::theme::accent(ui.visuals());
    let style = ui.style_mut();
    style.visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, line);
    style.visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, line);
    style.visuals.selection.stroke = egui::Stroke::new(1.0, accent);
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(14.0, 6.0);
    style.spacing.interact_size.y = 32.0;
}

/// A dialog's title: semibold 17, 16 above what follows.
pub fn dialog_title(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(egui::RichText::new(text.into()).font(semibold(17.0)));
    ui.add_space(12.0);
}

/// The one button that does the dialog's job: filled in the strong text
/// colour, its label in the surface's.
pub fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let v = ui.visuals();
    let label = egui::RichText::new(text)
        .font(semibold(14.0))
        .color(v.window_fill);
    let button = egui::Button::new(label)
        .fill(v.strong_text_color())
        .stroke(egui::Stroke::NONE)
        .min_size(egui::vec2(96.0, 32.0));
    ui.add_enabled(enabled, button)
}

/// A field in the dialog style: framed, 32 tall.
pub fn field<'t>(text: &'t mut String) -> egui::TextEdit<'t> {
    egui::TextEdit::singleline(text).margin(egui::vec2(10.0, 7.0))
}

/// The sign for filters: three lines, each shorter, like a funnel. Drawn, as
/// not every system has an icon font.
pub fn filter_mark(painter: &egui::Painter, center: egui::Pos2, color: egui::Color32) {
    for (i, half) in [6.0, 4.0, 1.5].into_iter().enumerate() {
        let y = center.y + (i as f32 - 1.0) * 4.0;
        painter.hline(
            center.x - half..=center.x + half,
            y,
            egui::Stroke::new(1.5, color),
        );
    }
}

/// Whether `ui` itself is what lies at `at`: no menu, drop-down, palette or
/// dialog is over it there.
pub fn uncovered(ui: &egui::Ui, at: egui::Pos2) -> bool {
    ui.ctx().layer_id_at(at) == Some(ui.layer_id())
}

/// The 3 px mark beside a chosen row, in the accent.
pub fn row_mark(painter: &egui::Painter, row: egui::Rect, visuals: &egui::Visuals) {
    let mark = egui::Rect::from_min_size(
        egui::pos2(row.left(), row.center().y - 8.0),
        egui::vec2(3.0, 16.0),
    );
    painter.rect_filled(mark, 1.5, crate::theme::accent(visuals));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It looks as egui's, and is drawn at the pace of a [`TICK`].
    #[test]
    fn a_spinner_does_not_draw_at_the_displays_rate() {
        let ctx = egui::Context::default();
        let frame = |time: f64, draw: &dyn Fn(&mut egui::Ui)| {
            let input = egui::RawInput {
                time: Some(time),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| draw(ui));
            out.textures_delta.clear();
            let delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            let line = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Path(p) => Some(p.clone()),
                _ => None,
            });
            (delay, line.unwrap())
        };
        for time in [0.5, 1.7, 100.25] {
            let (_, theirs) = frame(time, &|ui| drop(ui.spinner()));
            let _ = frame(time, &|ui| spinner(ui));
            let (delay, ours) = frame(time, &|ui| spinner(ui));
            assert_eq!(delay, TICK);
            assert_eq!(ours.stroke, theirs.stroke);
            assert_eq!(ours.points.len(), theirs.points.len());
            for (a, b) in ours.points.iter().zip(&theirs.points) {
                assert!(a.distance(*b) < 0.01, "{a} is not {b}");
            }
        }
    }

    /// A press on a menu over a pane is the menu's; beside it, the pane's.
    /// Under a dialog nothing is the pane's.
    #[test]
    fn popups_cover_what_is_under_them() {
        let ctx = egui::Context::default();
        let on_menu = egui::pos2(120.0, 120.0);
        let beside = egui::pos2(400.0, 400.0);
        let frame = |menu: bool, dialog: bool| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            let mut seen = (false, false);
            let mut out = ctx.run_ui(input, |ui| {
                if menu {
                    egui::Area::new(egui::Id::unique("a menu"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(egui::pos2(100.0, 100.0))
                        .show(ui.ctx(), |ui| ui.allocate_space(egui::vec2(90.0, 90.0)));
                }
                if dialog {
                    egui::Modal::new(egui::Id::unique("a dialog"))
                        .show(ui.ctx(), |ui| ui.allocate_space(egui::vec2(50.0, 50.0)));
                }
                seen = (uncovered(ui, on_menu), uncovered(ui, beside));
            });
            out.textures_delta.clear();
            seen
        };
        assert_eq!(frame(false, false), (true, true));
        frame(true, false);
        assert_eq!(frame(true, false), (false, true));
        // Closed, it is still there for the frame the press came in.
        assert_eq!(frame(false, false), (false, true));
        assert_eq!(frame(false, false), (true, true));
        frame(false, true);
        assert_eq!(frame(false, true), (false, false));
    }

    /// A dialog drawn in a window `size` big until it has settled: where it
    /// is (its frame too).
    fn dialog(size: egui::Vec2, id: &str, mut draw: impl FnMut(&egui::Context)) -> egui::Rect {
        let ctx = egui::Context::default();
        for i in 0..6 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                time: Some(f64::from(i) * 0.1),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| draw(ui.ctx()));
            out.textures_delta.clear();
        }
        ctx.memory(|m| m.area_rect(egui::Id::unique(id)))
            .expect("the dialog is drawn")
    }

    /// The buttons are at the bottom of each dialog: they are in the window
    /// when the dialog is. In a high one it is as high as it needs.
    #[test]
    fn dialogs_fit_a_short_window() {
        use std::path::PathBuf;
        // The least the window can be made, and one with room.
        let (least, large) = (egui::vec2(480.0, 320.0), egui::vec2(1200.0, 900.0));
        let long = "a long name ".repeat(20);
        let path = PathBuf::from(&long);
        let fits = |id: &str, high: f32, draw: &mut dyn FnMut(&egui::Context)| {
            let window = egui::Rect::from_min_size(egui::Pos2::ZERO, least);
            let rect = dialog(least, id, &mut *draw);
            assert!(window.contains_rect(rect), "{id}: {rect:?}");
            let rect = dialog(large, id, draw);
            assert!(rect.height() >= high, "{id}: {rect:?}");
        };
        let ctx = egui::Context::default();

        let items = (0..40).map(|i| crowbar_fs_engine::rename::Item {
            path: PathBuf::from(format!("{i}.txt")),
            is_dir: false,
        });
        let mut batch = crate::batch_rename::BatchRename::open(items.collect(), &ctx).unwrap();
        fits("batch rename", 600.0, &mut |ctx| {
            batch_rename::show(ctx, &mut batch);
        });
        let failed = (0..9).map(|_| (path.clone(), "in use".to_owned()));
        batch.stage = crate::batch_rename::Stage::Undone {
            failed: failed.collect(),
        };
        fits("batch rename", 600.0, &mut |ctx| {
            batch_rename::show(ctx, &mut batch);
        });

        let mut who = crate::locks::Locks::open(vec![path.clone()], &ctx);
        fits("who is using it", 100.0, &mut |ctx| {
            locks::show(ctx, &who);
        });
        let program = |pid| crowbar_fs_engine::locks::Locker {
            pid,
            started: 1,
            name: "Word".into(),
            service: None,
            kind: crowbar_fs_engine::locks::LockerKind::Window,
            windowed: true,
            exe: None,
        };
        who.looking = false;
        who.found = Some(Ok(crowbar_fs_engine::locks::Found {
            lockers: (1..20).map(program).collect(),
            capped: true,
            skipped: 3,
            unseen: true,
            ..Default::default()
        }));
        let why = "the program belongs to someone else, or it is not running any more";
        who.note = Some(Err(format!("Cannot close Word: {why}")));
        // Its list 320 high, though it was drawn first with nothing found.
        let mut frames = 0;
        fits("who is using it", 320.0 + 200.0, &mut |ctx| {
            let found = (frames % 6 == 0).then(|| who.found.take());
            locks::show(ctx, &who);
            who.found = found.unwrap_or(who.found.take());
            frames += 1;
        });

        #[cfg(target_os = "linux")]
        {
            let mut props = crate::properties::Properties::open(vec![path.clone()], true, &ctx);
            fits("properties", 500.0, &mut |ctx| {
                properties::show(ctx, &mut props, None);
            });
            props.error = Some(format!("Cannot rename {long}"));
            fits("properties", 500.0, &mut |ctx| {
                properties::show(ctx, &mut props, None);
            });
        }

        let forever = trash::Question::Forever(vec![path.clone()]);
        fits("delete from the trash", 150.0, &mut |ctx| {
            trash::show(ctx, &forever);
        });
        let other = std::ffi::OsString::from("Some other file manager");
        fits("open folders in crowbar", 150.0, &mut |ctx| {
            explorer_switch::show(ctx, Some(&other));
        });
        let run = launch::Question {
            item: path,
            program: None,
        };
        fits("launch", 150.0, &mut |ctx| {
            launch::show(ctx, &run, None);
        });
    }

    /// The letters are in the middle of the key, also with a font that sits
    /// high in its line, as Windows' mono fonts do.
    #[test]
    fn keycap_letters_are_centred() {
        for shift in [-0.2, 0.0, 0.2] {
            let mut fonts = egui::FontDefinitions::default();
            for data in fonts.font_data.values_mut() {
                std::sync::Arc::make_mut(data).tweak.y_offset_factor = shift;
            }
            let ctx = egui::Context::default();
            ctx.set_fonts(fonts);
            let mut out = ctx.run_ui(Default::default(), |ui| {
                keycap(ui, 20.0, 50.0, "F3");
            });
            out.textures_delta.clear();
            let letters = out
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.mesh_bounds.translate(t.pos.to_vec2())),
                    _ => None,
                })
                .unwrap();
            let off = letters.center().y - 50.0;
            assert!(off.abs() <= 0.75, "shift {shift}: {off} px off");
        }
    }
}
