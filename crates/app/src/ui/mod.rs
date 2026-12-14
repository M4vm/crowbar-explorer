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
