//! Panels and widgets. Each module draws one part of the window.

pub mod address;
pub mod batch_rename;
pub mod command_bar;
pub mod grid;
pub mod locks;
pub mod marquee;
pub mod nav_pane;
pub mod palette;
pub mod preview;
pub mod queue;
pub mod rename;
pub mod search_box;
pub mod status;
pub mod suggest;
pub mod table;
pub mod title_bar;

use std::sync::atomic::{AtomicBool, Ordering};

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
    let text = ui
        .painter()
        .layout_no_wrap(keys.to_owned(), font, crate::theme::muted(visuals));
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
    let at = rect.center() - text.size() / 2.0;
    painter.galley(at, text, crate::theme::muted(visuals));
    size.x
}
