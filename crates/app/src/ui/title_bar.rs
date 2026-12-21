//! The window's own title row, in place of the system title bar (off in
//! main.rs): the app's logo on the left, the tabs and a "+" for a new one,
//! room to drag the window, and
//! minimize, maximize/restore and close on the right, sized like Windows
//! 11's (46 x 32). The system's own behaviour comes through the window
//! manager: a drag moves the window with Snap, a double-click maximizes,
//! and the edges resize it (`resize_edges`).

use crate::ui::command_bar::{have_icons, ICON_FAMILY};
use egui::{
    Align2, Color32, CursorIcon, FontFamily, FontId, Id, Rect, ResizeDirection, Sense,
    TextureHandle, TextureOptions, Ui, Vec2, ViewportCommand,
};

/// The row's height, in points.
pub const HEIGHT: f32 = 40.0;
const BUTTON_WIDTH: f32 = 46.0;
/// The logo's side, in points.
const LOGO: f32 = 18.0;
/// Windows' "danger" red, behind a hovered close button.
const CLOSE_RED: Color32 = Color32::from_rgb(0xC4, 0x2B, 0x1C);
/// The strip along each edge that resizes the window, in points.
const EDGE: f32 = 5.0;
/// Where the tabs start: right of the logo.
const TABS_LEFT: f32 = 40.0;
/// A tab's width at most and at least, the "+" button's, and room kept to
/// drag the window by.
const TAB_MAX: f32 = 190.0;
const TAB_MIN: f32 = 36.0;
const NEW_TAB: f32 = 32.0;
const DRAG_ROOM: f32 = 48.0;

/// What a tab shows.
pub struct TabLabel {
    /// The folder's name (both, for a split tab).
    pub title: String,
    /// The full path, for the tip.
    pub tip: String,
}

/// A click on the tabs, or a tab dragged to another place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabAsk {
    Show(usize),
    Close(usize),
    New,
    Move { from: usize, to: usize },
}

/// What the row did this frame.
#[derive(Debug, Default)]
pub struct TitleOut {
    /// A drag handed the window to the system to move (see `show`).
    pub moving: bool,
    pub tab: Option<TabAsk>,
}

/// Each tab's width: shared out between `left` and `right`, the "+" after
/// them.
fn tab_width(count: usize, left: f32, right: f32) -> f32 {
    let room = (right - left - NEW_TAB - DRAG_ROOM).max(0.0);
    (room / count.max(1) as f32).clamp(TAB_MIN, TAB_MAX)
}

/// The place a tab dragged to `x` takes: the slot under the pointer.
fn drop_slot(x: f32, left: f32, width: f32, count: usize) -> usize {
    let slot = ((x - left) / width.max(1.0)).floor().max(0.0) as usize;
    slot.min(count.saturating_sub(1))
}

/// The logo drawn for the screen's pixel density, redrawn when it changes.
#[derive(Default)]
pub struct Logo {
    texture: Option<(TextureHandle, u32)>,
}

impl Logo {
    fn texture(&mut self, ctx: &egui::Context) -> Option<&TextureHandle> {
        let px = (LOGO * ctx.pixels_per_point()).round().max(1.0) as u32;
        if self.texture.as_ref().is_none_or(|(_, at)| *at != px) {
            let image = draw_logo(px)?;
            let texture = ctx.load_texture("crowbar logo", image, TextureOptions::LINEAR);
            self.texture = Some((texture, px));
        }
        self.texture.as_ref().map(|(t, _)| t)
    }
}

/// The app icon at `px` square: the simplified drawing made for small
/// sizes up to 24 px, the full one above.
fn draw_logo(px: u32) -> Option<egui::ColorImage> {
    use resvg::{tiny_skia, usvg};
    let svg: &[u8] = if px <= 24 {
        include_bytes!("../../../../assets/icon-small.svg")
    } else {
        include_bytes!("../../../../assets/icon.svg")
    };
    let tree =
        usvg::Tree::from_data(svg, &usvg::Options::default(), &usvg::Resolvers::default()).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(px, px)?;
    let s = tree.size();
    let scale = px as f32 / s.width().max(s.height());
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(egui::ColorImage::from_rgba_premultiplied(
        [px as usize, px as usize],
        pixmap.data(),
    ))
}

/// A window button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Minimize,
    Maximize,
    Restore,
    Close,
}

impl Button {
    /// Segoe Fluent Icons' glyph, and text without the icon font.
    fn glyph(self) -> (char, &'static str) {
        match self {
            Button::Minimize => ('\u{E921}', "\u{2013}"),
            Button::Maximize => ('\u{E922}', "\u{25A1}"),
            Button::Restore => ('\u{E923}', "\u{2750}"),
            Button::Close => ('\u{E8BB}', "\u{2715}"),
        }
    }

    fn tip(self) -> &'static str {
        match self {
            Button::Minimize => "Minimize",
            Button::Maximize => "Maximize",
            Button::Restore => "Restore down",
            Button::Close => "Close",
        }
    }

    fn command(self) -> ViewportCommand {
        match self {
            Button::Minimize => ViewportCommand::Minimized(true),
            Button::Maximize => ViewportCommand::Maximized(true),
            Button::Restore => ViewportCommand::Maximized(false),
            Button::Close => ViewportCommand::Close,
        }
    }
}

/// The buttons, right to left as drawn.
fn buttons(maximized: bool) -> [Button; 3] {
    let middle = if maximized {
        Button::Restore
    } else {
        Button::Maximize
    };
    [Button::Close, middle, Button::Minimize]
}

/// Draws the row into `ui` (a panel `HEIGHT` tall, no margin), with `tabs`
/// (`active` the one shown). `moving` is set when a drag handed the window
/// to the system to move: its loop takes the button's release, which egui
/// then has to be told of.
pub fn show(ui: &mut Ui, logo: &mut Logo, tabs: &[TabLabel], active: usize) -> TitleOut {
    let mut moving = false;
    let ctx = ui.ctx().clone();
    let rect = ui.max_rect();
    let (maximized, focused) = ctx.input(|i| {
        let v = i.viewport();
        (v.maximized.unwrap_or(false), v.focused.unwrap_or(true))
    });

    // The whole row drags the window; the logo and buttons, added after,
    // take their clicks first.
    let row = ui.interact(rect, Id::unique("title bar drag"), Sense::click_and_drag());
    if row.double_clicked() {
        ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
    } else if row.drag_started_by(egui::PointerButton::Primary) {
        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        moving = true;
    }

    if let Some(texture) = logo.texture(&ctx) {
        let at = Rect::from_center_size(
            egui::pos2(rect.left() + 12.0 + LOGO / 2.0, rect.center().y),
            Vec2::splat(LOGO),
        );
        let tint = if focused {
            Color32::WHITE
        } else {
            Color32::from_white_alpha(150)
        };
        ui.painter().image(
            texture.id(),
            at,
            Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            tint,
        );
    }

    let text = ui.visuals().text_color();
    let text = if focused {
        text
    } else {
        text.gamma_multiply(0.5)
    };
    let buttons_left = rect.right() - BUTTON_WIDTH * 3.0;
    let tabs_right = if crowbar_fs_engine::is_root() {
        root_badge(ui, rect, buttons_left)
    } else {
        buttons_left
    };
    let tab = draw_tabs(ui, rect, tabs_right, tabs, active, text);
    let mut right = rect.right();
    for button in buttons(maximized) {
        let at = Rect::from_min_max(
            egui::pos2(right - BUTTON_WIDTH, rect.top()),
            egui::pos2(right, rect.bottom()),
        );
        right -= BUTTON_WIDTH;
        let response = ui
            .interact(
                at,
                Id::unique(("window button", button as u8)),
                Sense::click(),
            )
            .on_hover_text(button.tip());
        let (fill, color) = match (
            button,
            response.is_pointer_button_down_on(),
            response.hovered(),
        ) {
            (Button::Close, true, _) => (CLOSE_RED.gamma_multiply(0.8), Color32::WHITE),
            (Button::Close, false, true) => (CLOSE_RED, Color32::WHITE),
            (_, true, _) => (ui.visuals().widgets.active.weak_bg_fill, text),
            (_, false, true) => (ui.visuals().widgets.hovered.weak_bg_fill, text),
            _ => (Color32::TRANSPARENT, text),
        };
        ui.painter().rect_filled(at, 0.0, fill);
        let (glyph, fallback) = button.glyph();
        let (label, font) = if have_icons() {
            (
                glyph.to_string(),
                FontId::new(10.0, FontFamily::Name(ICON_FAMILY.into())),
            )
        } else {
            (fallback.to_owned(), FontId::proportional(13.0))
        };
        ui.painter()
            .text(at.center(), Align2::CENTER_CENTER, label, font, color);
        if response.clicked() {
            ctx.send_viewport_cmd(button.command());
        }
    }
    TitleOut { moving, tab }
}

/// A red "Root" left of the window buttons (`right`), in a window that may
/// change anything; where the tabs must end.
fn root_badge(ui: &mut Ui, rect: Rect, right: f32) -> f32 {
    let at = Rect::from_center_size(
        egui::pos2(right - 34.0, rect.center().y),
        Vec2::new(52.0, 22.0),
    );
    ui.interact(at, Id::unique("root badge"), Sense::hover())
        .on_hover_text(
            "This window runs as root: it can change or delete any file, the \
             system's too. Files and programs do not open from here.",
        );
    ui.painter().rect_filled(at, 4.0, CLOSE_RED);
    ui.painter().text(
        at.center(),
        Align2::CENTER_CENTER,
        "Root",
        FontId::proportional(13.0),
        Color32::WHITE,
    );
    at.left() - 8.0
}

/// The tabs from the logo on, then "+". A click shows a tab, its x or a
/// middle click closes it.
fn draw_tabs(
    ui: &mut Ui,
    rect: Rect,
    right: f32,
    tabs: &[TabLabel],
    active: usize,
    text: Color32,
) -> Option<TabAsk> {
    let mut ask = None;
    let left = rect.left() + TABS_LEFT;
    let width = tab_width(tabs.len(), left, right);
    let visuals = ui.visuals().clone();
    let accent = crate::theme::accent(&visuals);
    let muted = crate::theme::muted(&visuals);
    let font = FontId::proportional(13.0);
    let (close_glyph, close_font) = if have_icons() {
        (
            '\u{E8BB}'.to_string(),
            FontId::new(8.0, FontFamily::Name(ICON_FAMILY.into())),
        )
    } else {
        ("\u{2715}".to_owned(), FontId::proportional(10.0))
    };
    let top = rect.top() + 7.0;
    let mut x = left;
    let mut drag_ask = None;
    // The tab being dragged and the slot it would take.
    let mut drop_at = None;
    for (i, tab) in tabs.iter().enumerate() {
        if x + TAB_MIN > right {
            break; // no room: Ctrl+Tab still reaches it
        }
        let at = Rect::from_min_max(
            egui::pos2(x, top),
            egui::pos2(x + width - 2.0, rect.bottom()),
        );
        x += width;
        let response = ui
            .interact(at, Id::unique(("tab", i)), Sense::click_and_drag())
            .on_hover_text(&tab.tip);
        // A dragged tab follows the pointer, over the others; let go, it
        // takes the slot under the pointer (the press is forgotten by then).
        let dragged = response.dragged();
        let pointer = ui.input(|input| input.pointer.latest_pos());
        if response.drag_stopped() {
            if let Some(to) = pointer {
                let slot = drop_slot(to.x, left, width, tabs.len());
                if slot != i {
                    drag_ask = Some(TabAsk::Move { from: i, to: slot });
                }
            }
        }
        let origin = ui.input(|input| input.pointer.press_origin());
        let (at, painter) = match (dragged, origin, pointer) {
            (true, Some(from), Some(to)) => {
                drop_at = Some((i, drop_slot(to.x, left, width, tabs.len())));
                let layer = egui::LayerId::new(egui::Order::Foreground, Id::unique("tab drag"));
                (
                    at.translate(Vec2::new(to.x - from.x, 0.0)),
                    ui.ctx().layer_painter(layer),
                )
            }
            _ => (at, ui.painter().clone()),
        };
        let is_active = i == active;
        // The pointer anywhere on the tab, its x included: `hovered()` turns
        // false once the x (a widget on top) has the pointer, which hid the x
        // of a tab not shown just as it was about to be clicked.
        let under = ui.rect_contains_pointer(at);
        // The shown tab takes the command bar's colour, so it runs into it.
        let fill = if is_active || dragged {
            visuals.panel_fill
        } else if under {
            visuals.widgets.hovered.weak_bg_fill.gamma_multiply(0.6)
        } else {
            Color32::TRANSPARENT
        };
        painter.rect_filled(
            at,
            egui::CornerRadius {
                nw: 8,
                ne: 8,
                sw: 0,
                se: 0,
            },
            fill,
        );
        let folder = Rect::from_center_size(
            egui::pos2(at.left() + 20.0, at.center().y),
            Vec2::new(16.0, 13.0),
        );
        // The folder in the text's colour, like every other icon.
        let ink = if is_active { text } else { muted };
        if have_icons() {
            painter.text(
                folder.center(),
                Align2::CENTER_CENTER,
                crate::ui::command_bar::glyph::FOLDER,
                FontId::new(16.0, FontFamily::Name(ICON_FAMILY.into())),
                ink,
            );
        } else {
            paint_folder(&painter, folder, ink);
        }
        // The x, on every tab (wide enough).
        let close = Rect::from_center_size(
            egui::pos2(at.right() - 14.0, at.center().y),
            Vec2::splat(18.0),
        );
        let show_close = at.width() > 80.0;
        let mut close_clicked = false;
        if show_close {
            let r = ui.interact(close, Id::unique(("tab close", i)), Sense::click());
            if r.hovered() {
                painter.rect_filled(close, 3.0, visuals.widgets.hovered.weak_bg_fill);
            }
            painter.text(
                close.center(),
                Align2::CENTER_CENTER,
                &close_glyph,
                close_font.clone(),
                if is_active || under {
                    text
                } else {
                    text.gamma_multiply(0.6)
                },
            );
            close_clicked = r.on_hover_text("Close tab (Ctrl+W)").clicked();
        }
        let text_right = if show_close {
            close.left() - 2.0
        } else {
            at.right() - 8.0
        };
        let galley = painter.layout(
            tab.title.clone(),
            font.clone(),
            if is_active {
                text
            } else {
                visuals.weak_text_color()
            },
            f32::INFINITY,
        );
        let room = Rect::from_min_max(
            egui::pos2(folder.right() + 8.0, at.top()),
            egui::pos2(text_right, at.bottom()),
        );
        let pos = egui::pos2(room.left(), at.center().y - galley.size().y / 2.0);
        painter.with_clip_rect(room).galley(pos, galley, text);
        if close_clicked || response.middle_clicked() {
            ask = Some(TabAsk::Close(i));
        } else if response.clicked() {
            ask = Some(TabAsk::Show(i));
        }
    }
    if let Some((from, slot)) = drop_at {
        if slot != from {
            // A line where the tab lands: before the slot's tab when moving
            // left, after it when moving right.
            let edge = left + width * (slot + usize::from(slot > from)) as f32 - 1.0;
            let mark = Rect::from_min_max(
                egui::pos2(edge - 1.0, top + 2.0),
                egui::pos2(edge + 1.0, rect.bottom() - 2.0),
            );
            ui.painter().rect_filled(mark, 1.0, accent);
        }
    }
    if drag_ask.is_some() {
        ask = drag_ask;
    }
    if x + NEW_TAB <= right {
        let at = Rect::from_center_size(
            egui::pos2(x + NEW_TAB / 2.0, (top + rect.bottom()) / 2.0),
            Vec2::splat(NEW_TAB - 4.0),
        );
        let r = ui
            .interact(at, Id::unique("new tab"), Sense::click())
            .on_hover_text("New tab (Ctrl+T)");
        if r.hovered() {
            ui.painter()
                .rect_filled(at, 4.0, visuals.widgets.hovered.weak_bg_fill);
        }
        let (plus, plus_font) = if have_icons() {
            (
                '\u{E710}'.to_string(),
                FontId::new(10.0, FontFamily::Name(ICON_FAMILY.into())),
            )
        } else {
            ("+".to_owned(), FontId::proportional(16.0))
        };
        ui.painter()
            .text(at.center(), Align2::CENTER_CENTER, plus, plus_font, text);
        if r.clicked() {
            ask = Some(TabAsk::New);
        }
    }
    ask
}

/// A filled folder: a tab on the back, the body in front.
pub fn paint_folder(painter: &egui::Painter, r: Rect, color: Color32) {
    let tab = Rect::from_min_size(r.min, Vec2::new(r.width() * 0.45, r.height() * 0.4));
    let body = Rect::from_min_max(egui::pos2(r.left(), r.top() + r.height() * 0.2), r.max);
    painter.rect_filled(tab, 1.5, color.gamma_multiply(0.85));
    painter.rect_filled(body, 1.5, color);
}

/// Which way an edge or corner at `pos` resizes a window filling `screen`,
/// if `pos` is within `EDGE` of one.
fn edge_at(screen: Rect, pos: egui::Pos2) -> Option<ResizeDirection> {
    if !screen.contains(pos) {
        return None;
    }
    // Corners take a little more room, as Windows' do.
    let corner = EDGE * 3.0;
    let left = pos.x - screen.left() < EDGE;
    let right = screen.right() - pos.x < EDGE;
    let top = pos.y - screen.top() < EDGE;
    let bottom = screen.bottom() - pos.y < EDGE;
    let near_left = pos.x - screen.left() < corner;
    let near_right = screen.right() - pos.x < corner;
    let near_top = pos.y - screen.top() < corner;
    let near_bottom = screen.bottom() - pos.y < corner;
    Some(match () {
        _ if (top && near_left) || (left && near_top) => ResizeDirection::NorthWest,
        _ if (top && near_right) || (right && near_top) => ResizeDirection::NorthEast,
        _ if (bottom && near_left) || (left && near_bottom) => ResizeDirection::SouthWest,
        _ if (bottom && near_right) || (right && near_bottom) => ResizeDirection::SouthEast,
        _ if top => ResizeDirection::North,
        _ if bottom => ResizeDirection::South,
        _ if left => ResizeDirection::West,
        _ if right => ResizeDirection::East,
        _ => return None,
    })
}

fn cursor(direction: ResizeDirection) -> CursorIcon {
    match direction {
        ResizeDirection::North => CursorIcon::ResizeNorth,
        ResizeDirection::South => CursorIcon::ResizeSouth,
        ResizeDirection::East => CursorIcon::ResizeEast,
        ResizeDirection::West => CursorIcon::ResizeWest,
        ResizeDirection::NorthEast => CursorIcon::ResizeNorthEast,
        ResizeDirection::SouthEast => CursorIcon::ResizeSouthEast,
        ResizeDirection::NorthWest => CursorIcon::ResizeNorthWest,
        ResizeDirection::SouthWest => CursorIcon::ResizeSouthWest,
    }
}

/// Resizes the window from its edges, as the system frame did: a thin
/// strip on top of everything else, so a press there resizes rather than
/// reaching the list under it. Not while maximized or full screen. True
/// when a resize started (the system's loop takes the button's release).
pub fn resize_edges(ctx: &egui::Context) -> bool {
    let (maximized, fullscreen) = ctx.input(|i| {
        let v = i.viewport();
        (v.maximized.unwrap_or(false), v.fullscreen.unwrap_or(false))
    });
    if maximized || fullscreen {
        return false;
    }
    let screen = ctx.content_rect();
    let Some(pos) = ctx.pointer_hover_pos() else {
        return false;
    };
    let Some(direction) = edge_at(screen, pos) else {
        return false;
    };
    let mut resizing = false;
    // A small area under the pointer, above everything: it takes the press.
    egui::Area::new(Id::unique("resize edge"))
        .order(egui::Order::Tooltip)
        .fixed_pos(pos - Vec2::splat(EDGE))
        .show(ctx, |ui| {
            let (_, response) = ui.allocate_exact_size(Vec2::splat(EDGE * 2.0), Sense::drag());
            let response = response.on_hover_cursor(cursor(direction));
            // On the press itself: the system's loop then has the mouse.
            if response.hovered() && ctx.input(|i| i.pointer.primary_pressed()) {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(direction));
                resizing = true;
            }
        });
    resizing
}

/// Windows 11 rounds the corners of a window without the system frame only
/// when asked; Windows 10 has no such setting and ignores it.
#[cfg(windows)]
pub fn round_corners(hwnd: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    let preference = DWMWCP_ROUND;
    // SAFETY: our own window, and a value of the attribute's type and size.
    let _ = unsafe {
        DwmSetWindowAttribute(
            HWND(hwnd as *mut _),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const preference).cast(),
            size_of_val(&preference) as u32,
        )
    };
}

#[cfg(not(windows))]
pub fn round_corners(_hwnd: isize) {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs frames of the tab row with the pointer at `at`, pressing and
    /// letting go on the last two; what the row asked for, last first.
    fn click_tabs_at(at: egui::Pos2, active: usize) -> Option<TabAsk> {
        let ctx = egui::Context::default();
        let tabs: Vec<TabLabel> = (0..3)
            .map(|i| TabLabel {
                title: format!("tab {i}"),
                tip: String::new(),
            })
            .collect();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 40.0));
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let frames = [
            vec![egui::Event::PointerMoved(at)],
            vec![],
            vec![],
            vec![button(true)],
            vec![button(false)],
        ];
        let mut last = None;
        for (n, events) in frames.into_iter().enumerate() {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                time: Some(n as f64 * 0.016),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                if let Some(ask) = draw_tabs(ui, screen, 1100.0, &tabs, active, Color32::WHITE) {
                    last = Some(ask);
                }
            });
            out.textures_delta.clear(); // no GPU here
        }
        last
    }

    #[test]
    fn the_x_closes_a_tab_that_is_not_shown() {
        let left = TABS_LEFT;
        let width = tab_width(3, left, 1100.0);
        // The x of each tab: 14 px in from its right edge, mid-height.
        let x_of = |i: usize| egui::pos2(left + width * (i as f32 + 1.0) - 2.0 - 14.0, 22.0);
        assert_eq!(click_tabs_at(x_of(1), 0), Some(TabAsk::Close(1)));
        assert_eq!(click_tabs_at(x_of(2), 0), Some(TabAsk::Close(2)));
        assert_eq!(
            click_tabs_at(x_of(0), 0),
            Some(TabAsk::Close(0)),
            "the shown one"
        );
        // Elsewhere on the tab: shown, not closed.
        let middle = egui::pos2(left + width * 1.5, 22.0);
        assert_eq!(click_tabs_at(middle, 0), Some(TabAsk::Show(1)));
    }

    #[test]
    fn the_middle_button_maximizes_or_restores() {
        assert_eq!(
            buttons(false),
            [Button::Close, Button::Maximize, Button::Minimize]
        );
        assert_eq!(buttons(true)[1], Button::Restore);
        assert_eq!(Button::Restore.command(), ViewportCommand::Maximized(false));
    }

    #[test]
    fn tabs_share_the_row_within_limits() {
        // Plenty of room: as wide as allowed.
        assert_eq!(tab_width(2, 40.0, 1800.0), TAB_MAX);
        // Many tabs: shared out, but never thinner than the least.
        let w = tab_width(8, 40.0, 1000.0);
        assert!(w < TAB_MAX && w > TAB_MIN, "{w}");
        assert_eq!(tab_width(30, 40.0, 600.0), TAB_MIN);
    }

    #[test]
    fn a_dragged_tab_lands_in_the_slot_under_the_pointer() {
        // Three 100-point tabs from x = 40.
        assert_eq!(drop_slot(45.0, 40.0, 100.0, 3), 0);
        assert_eq!(drop_slot(139.0, 40.0, 100.0, 3), 0);
        assert_eq!(drop_slot(141.0, 40.0, 100.0, 3), 1);
        assert_eq!(drop_slot(260.0, 40.0, 100.0, 3), 2);
        // Past either end: the first or the last.
        assert_eq!(drop_slot(0.0, 40.0, 100.0, 3), 0);
        assert_eq!(drop_slot(900.0, 40.0, 100.0, 3), 2);
    }

    #[test]
    fn edges_and_corners_resize_their_way() {
        let screen = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(800.0, 600.0));
        let at = |x, y| edge_at(screen, egui::pos2(x, y));
        assert_eq!(at(400.0, 300.0), None);
        assert_eq!(at(400.0, 1.0), Some(ResizeDirection::North));
        assert_eq!(at(400.0, 598.0), Some(ResizeDirection::South));
        assert_eq!(at(1.0, 300.0), Some(ResizeDirection::West));
        assert_eq!(at(799.0, 300.0), Some(ResizeDirection::East));
        assert_eq!(at(1.0, 1.0), Some(ResizeDirection::NorthWest));
        // Along the top edge, near the corner, is still the corner.
        assert_eq!(at(10.0, 2.0), Some(ResizeDirection::NorthWest));
        assert_eq!(at(798.0, 598.0), Some(ResizeDirection::SouthEast));
        assert_eq!(at(900.0, 300.0), None);
    }

    #[test]
    fn the_logo_draws_at_small_and_large_sizes() {
        for px in [18, 27, 36] {
            let image = draw_logo(px).expect("the logo draws");
            assert_eq!(image.resolution(), [px as usize; 2]);
            assert!(image.pixels().iter().any(|p| p.a() > 0));
        }
    }
}
