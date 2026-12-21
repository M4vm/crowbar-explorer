//! Colours that follow Windows: light or dark mode, and the accent colour.
//!
//! egui already follows the system's light/dark setting (winit reports it,
//! and changes to it); this module gives both themes Windows 11's neutral
//! colours and the user's accent colour. The accent is read with WinRT's
//! `UISettings` (in memory, no disk access) and kept current through its
//! `ColorValuesChanged` event, which arrives on a thread pool thread.

use std::sync::{Arc, OnceLock};
#[cfg(test)]
use std::time::Duration;

use crossbeam_channel::Receiver;
use egui::{Color32, CornerRadius, Stroke, Theme, Visuals};

/// How long the first frame waits for the accent before using the default
/// blue (the real one then follows as a change).
#[cfg(test)]
const FIRST_WAIT: Duration = Duration::from_millis(200);

/// The accent colour and its shades, as Windows computes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accent {
    pub base: Color32,
    /// Light1, Light2, Light3: lighter shades, for text and lines on dark.
    pub light: [Color32; 3],
    /// Dark1, Dark2, Dark3: darker shades, for text and lines on light.
    pub dark: [Color32; 3],
}

impl Default for Accent {
    /// Windows' default blue.
    fn default() -> Self {
        Accent {
            base: Color32::from_rgb(0x00, 0x78, 0xD4),
            light: [
                Color32::from_rgb(0x00, 0x91, 0xF8),
                Color32::from_rgb(0x4C, 0xC2, 0xFF),
                Color32::from_rgb(0x99, 0xEB, 0xFF),
            ],
            dark: [
                Color32::from_rgb(0x00, 0x67, 0xC0),
                Color32::from_rgb(0x00, 0x3E, 0x92),
                Color32::from_rgb(0x00, 0x1A, 0x68),
            ],
        }
    }
}

impl Accent {
    /// Crowbar's own: signal orange, the safety paint on a steel bar.
    pub fn signal() -> Accent {
        Accent {
            base: Color32::from_rgb(0xE8, 0x6A, 0x1E),
            light: [
                Color32::from_rgb(0xF5, 0x7F, 0x2E),
                Color32::from_rgb(0xFF, 0x8A, 0x3D),
                Color32::from_rgb(0xFF, 0xB0, 0x7A),
            ],
            dark: [
                Color32::from_rgb(0xC2, 0x41, 0x0C),
                Color32::from_rgb(0x9A, 0x34, 0x12),
                Color32::from_rgb(0x7C, 0x2D, 0x12),
            ],
        }
    }
}

/// The neutral colours of one theme: one graphite ramp. The frame around
/// the work (title row, bars, nav pane, status bar) is the deeper step; the
/// list and the preview sit on a lighter sheet, like work under a lamp.
struct Neutrals {
    /// The sheet: the file list and the preview pane.
    content: Color32,
    /// The frame around the sheet: bars, nav pane, status bar.
    chrome: Color32,
    /// The title row (tabs), the deepest step.
    title: Color32,
    /// The preview pane and the copy queue.
    side: Color32,
    /// The lines between the list's rows.
    row_line: Color32,
    /// Menus and pop-ups.
    flyout: Color32,
    /// Text fields, raised a step off the frame.
    field: Color32,
    /// Hairlines between areas.
    line: Color32,
    /// Outlines of boxes and framed buttons.
    control_line: Color32,
    hover: Color32,
    row_hover: Color32,
    pressed: Color32,
    /// The selection: a raised step, the accent marks it.
    selected: Color32,
    stripe: Color32,
    text: Color32,
    strong: Color32,
    weak: Color32,
    /// Meta and captions only.
    muted: Color32,
    warn: Color32,
    error: Color32,
}

const DARK: Neutrals = Neutrals {
    content: Color32::from_rgb(0x19, 0x19, 0x1B),
    chrome: Color32::from_rgb(0x12, 0x12, 0x14),
    title: Color32::from_rgb(0x0D, 0x0D, 0x0E),
    side: Color32::from_rgb(0x19, 0x19, 0x1B),
    row_line: Color32::from_rgb(0x21, 0x21, 0x24),
    flyout: Color32::from_rgb(0x1E, 0x1E, 0x21),
    field: Color32::from_rgb(0x1B, 0x1B, 0x1E),
    line: Color32::from_rgb(0x26, 0x26, 0x2A),
    control_line: Color32::from_rgb(0x30, 0x30, 0x35),
    hover: Color32::from_rgb(0x25, 0x25, 0x29),
    row_hover: Color32::from_rgb(0x1F, 0x1F, 0x22),
    pressed: Color32::from_rgb(0x2C, 0x2C, 0x31),
    selected: Color32::from_rgb(0x29, 0x29, 0x2E),
    stripe: Color32::from_rgb(0x1C, 0x1C, 0x1E),
    text: Color32::from_rgb(0xED, 0xED, 0xED),
    strong: Color32::from_rgb(0xFA, 0xFA, 0xFA),
    weak: Color32::from_rgb(0xA1, 0xA1, 0xA6),
    muted: Color32::from_rgb(0x8A, 0x8A, 0x90),
    warn: Color32::from_rgb(0xF5, 0xC5, 0x4A),
    error: Color32::from_rgb(0xFF, 0x6B, 0x6E),
};

const LIGHT: Neutrals = Neutrals {
    content: Color32::WHITE,
    chrome: Color32::from_rgb(0xF4, 0xF4, 0xF5),
    title: Color32::from_rgb(0xE9, 0xE9, 0xEB),
    side: Color32::WHITE,
    row_line: Color32::from_rgb(0xF0, 0xF0, 0xF2),
    flyout: Color32::WHITE,
    field: Color32::WHITE,
    line: Color32::from_rgb(0xE4, 0xE4, 0xE7),
    control_line: Color32::from_rgb(0xD6, 0xD6, 0xDB),
    hover: Color32::from_rgb(0xEA, 0xEA, 0xEC),
    row_hover: Color32::from_rgb(0xF6, 0xF6, 0xF7),
    pressed: Color32::from_rgb(0xE2, 0xE2, 0xE5),
    selected: Color32::from_rgb(0xEC, 0xEC, 0xEF),
    stripe: Color32::from_rgb(0xFA, 0xFA, 0xFA),
    text: Color32::from_rgb(0x17, 0x17, 0x17),
    strong: Color32::BLACK,
    weak: Color32::from_rgb(0x52, 0x52, 0x56),
    muted: Color32::from_rgb(0x6E, 0x6E, 0x74),
    warn: Color32::from_rgb(0x9D, 0x5D, 0x00),
    error: Color32::from_rgb(0xDC, 0x26, 0x26),
};

fn neutrals(theme: Theme) -> &'static Neutrals {
    match theme {
        Theme::Dark => &DARK,
        Theme::Light => &LIGHT,
    }
}

/// `a` moved `t` of the way to `b` (0 = a, 1 = b).
#[cfg(test)]
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
    )
}

/// The accent shade for text and lines: lighter on dark, darker on light.
fn accent_ink(theme: Theme, accent: &Accent) -> Color32 {
    match theme {
        Theme::Dark => accent.light[1],
        Theme::Light => accent.dark[0],
    }
}

/// egui's colours for `theme` with this accent.
pub fn visuals(theme: Theme, accent: &Accent) -> Visuals {
    let n = neutrals(theme);
    let mut v = match theme {
        Theme::Dark => Visuals::dark(),
        Theme::Light => Visuals::light(),
    };
    let ink = accent_ink(theme, accent);
    let radius = CornerRadius::same(6);
    v.panel_fill = n.chrome;
    v.window_fill = n.flyout;
    v.window_stroke = Stroke::new(1.0, n.control_line);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(10);
    v.window_shadow = egui::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(if theme == Theme::Dark { 110 } else { 28 }),
    };
    v.popup_shadow = v.window_shadow;
    v.extreme_bg_color = n.field;
    v.faint_bg_color = n.stripe;
    v.weak_text_color = Some(n.weak);
    v.hyperlink_color = ink;
    v.warn_fg_color = n.warn;
    v.error_fg_color = n.error;
    v.text_cursor.stroke = Stroke::new(1.5, n.text);

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = n.chrome;
    w.noninteractive.weak_bg_fill = n.chrome;
    w.noninteractive.bg_stroke = Stroke::new(1.0, n.line);
    w.noninteractive.fg_stroke = Stroke::new(1.0, n.text);
    // Buttons are flat until the pointer is on them, as in Explorer's bars.
    w.inactive.bg_fill = n.field;
    w.inactive.weak_bg_fill = Color32::TRANSPARENT;
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0, n.text);
    w.hovered.bg_fill = n.hover;
    w.hovered.weak_bg_fill = n.hover;
    w.hovered.bg_stroke = Stroke::new(1.0, n.control_line);
    w.hovered.fg_stroke = Stroke::new(1.5, n.strong);
    w.active.bg_fill = n.pressed;
    w.active.weak_bg_fill = n.pressed;
    w.active.bg_stroke = Stroke::new(1.0, n.control_line);
    w.active.fg_stroke = Stroke::new(1.5, n.strong);
    w.open = w.hovered;
    for widget in [
        &mut w.noninteractive,
        &mut w.inactive,
        &mut w.hovered,
        &mut w.active,
        &mut w.open,
    ] {
        widget.corner_radius = radius;
        widget.expansion = 0.0;
    }

    // The selection is a raised step of the ramp, the names on it stay
    // the text colour; the accent is the mark beside it (`accent`).
    v.selection.bg_fill = n.selected;
    v.selection.stroke = Stroke::new(1.0, n.strong);
    v.table.hovered_row_fill = Some(n.row_hover);
    v
}

/// The file list's background: a shade off the bars around it.
pub fn content_fill(visuals: &Visuals) -> Color32 {
    let theme = if visuals.dark_mode {
        Theme::Dark
    } else {
        Theme::Light
    };
    neutrals(theme).content
}

fn theme_of(visuals: &Visuals) -> Theme {
    if visuals.dark_mode {
        Theme::Dark
    } else {
        Theme::Light
    }
}

/// The title row's background (tabs not shown).
pub fn title_fill(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).title
}

/// The preview pane's and the copy queue's background.
pub fn side_fill(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).side
}

/// The one accent: for the selection's mark, focus, progress and the
/// boxes being typed in. A few percent of the screen at most.
pub fn accent(visuals: &Visuals) -> Color32 {
    visuals.hyperlink_color
}

/// Meta and captions: counts, dates, free space.
pub fn muted(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).muted
}

/// The frame around the sheet: bars, nav pane, status bar.
pub fn chrome_fill(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).chrome
}

/// Hairlines between areas.
pub fn hairline(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).line
}

/// A surface raised a step: a hovered row, the stage under a picture.
pub fn raised(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).row_hover
}

/// The line under each row of the list.
pub fn row_line(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).row_line
}

/// The outline of the address and search boxes and the framed buttons.
pub fn control_line(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).control_line
}

/// The item picked with the keys in a drop-down: the selection's step.
pub fn pick_fill(visuals: &Visuals) -> Color32 {
    visuals.selection.bg_fill
}

/// The gauges' fill (sizes, free space): the secondary text, quiet.
pub fn bar_fill(visuals: &Visuals) -> Color32 {
    neutrals(theme_of(visuals)).weak.gamma_multiply(0.55)
}

/// Gives both of egui's themes these colours.
pub fn apply(ctx: &egui::Context, accent: &Accent) {
    for theme in [Theme::Dark, Theme::Light] {
        ctx.set_visuals_of(theme, visuals(theme, accent));
    }
}

/// The accent colour, and its changes while the app runs.
pub struct AccentWatch {
    current: Accent,
    /// The first read, then every change.
    changes: Receiver<Accent>,
    /// Who to wake for a change, once there is a window.
    notify: Arc<OnceLock<egui::Context>>,
    /// The subscription, until it arrives from the reading thread.
    pending: Option<Receiver<Option<imp::Watch>>>,
    _watch: Option<imp::Watch>,
}

impl AccentWatch {
    /// Starts reading the accent on a thread of its own. Call it first
    /// thing: WinRT's start-up (5–6 ms) then overlaps opening the window.
    pub fn spawn() -> AccentWatch {
        let (send, changes) = crossbeam_channel::unbounded();
        let (keep, pending) = crossbeam_channel::bounded(1);
        let notify = Arc::new(OnceLock::<egui::Context>::new());
        let wake = Arc::clone(&notify);
        let spawned = std::thread::Builder::new()
            .name("crowbar-theme".into())
            .spawn(move || {
                let first = send.clone();
                let (accent, watch) = imp::start(move |accent| {
                    if send.send(accent).is_ok() {
                        if let Some(ctx) = wake.get() {
                            ctx.request_repaint();
                        }
                    }
                });
                let _ = first.send(accent);
                let _ = keep.send(watch);
            });
        AccentWatch {
            current: Accent::default(),
            changes,
            notify,
            pending: spawned.is_ok().then_some(pending),
            _watch: None,
        }
    }

    /// The accent for the first frame: waits up to 200 ms for the read.
    #[cfg(test)]
    pub fn first(&mut self, ctx: &egui::Context) -> Accent {
        let _ = self.notify.set(ctx.clone());
        if self.pending.is_some() {
            if let Ok(accent) = self.changes.recv_timeout(FIRST_WAIT) {
                self.current = accent;
            }
        }
        self.current
    }

    /// Who to wake when Windows' accent changes; no waiting (the signal
    /// orange needs no read).
    pub fn attach(&mut self, ctx: &egui::Context) {
        let _ = self.notify.set(ctx.clone());
    }

    /// Windows' accent as last read.
    pub fn current(&self) -> Accent {
        self.current
    }

    /// The new accent, if it changed since the last call.
    pub fn changed(&mut self) -> Option<Accent> {
        if let Some(watch) = self.pending.as_ref().and_then(|p| p.try_recv().ok()) {
            self._watch = watch;
            self.pending = None;
        }
        let latest = self.changes.try_iter().last()?;
        if latest == self.current {
            return None;
        }
        self.current = latest;
        Some(latest)
    }
}

#[cfg(windows)]
mod imp {
    use super::Accent;
    use egui::Color32;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::ViewManagement::{UIColorType, UISettings};

    /// Keeps the event subscribed; unsubscribes when dropped.
    pub struct Watch {
        settings: UISettings,
        token: i64,
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            let _ = self.settings.RemoveColorValuesChanged(self.token);
        }
    }

    fn read(settings: &UISettings) -> windows_core::Result<Accent> {
        let get = |kind| {
            settings
                .GetColorValue(kind)
                .map(|c| Color32::from_rgb(c.R, c.G, c.B))
        };
        Ok(Accent {
            base: get(UIColorType::Accent)?,
            light: [
                get(UIColorType::AccentLight1)?,
                get(UIColorType::AccentLight2)?,
                get(UIColorType::AccentLight3)?,
            ],
            dark: [
                get(UIColorType::AccentDark1)?,
                get(UIColorType::AccentDark2)?,
                get(UIColorType::AccentDark3)?,
            ],
        })
    }

    /// The accent now, and a subscription that calls `changed` with each
    /// new one. Without WinRT (very old Windows): the default blue.
    pub fn start(changed: impl Fn(Accent) + Send + Sync + 'static) -> (Accent, Option<Watch>) {
        let Ok(settings) = UISettings::new() else {
            return (Accent::default(), None);
        };
        let current = read(&settings).unwrap_or_default();
        let handler =
            TypedEventHandler::<UISettings, windows_core::IInspectable>::new(move |sender, _| {
                if let Ok(settings) = sender.ok() {
                    if let Ok(accent) = read(settings) {
                        changed(accent);
                    }
                }
                Ok(())
            });
        let watch = settings
            .ColorValuesChanged(&handler)
            .ok()
            .map(|token| Watch { settings, token });
        (current, watch)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Accent;
    use crossbeam_channel::{RecvTimeoutError, Sender};
    use egui::Color32;
    use std::time::Duration;

    /// How often the desktop's settings files are looked at.
    const EVERY: Duration = Duration::from_secs(5);

    /// Stops the watching thread when dropped.
    pub struct Watch {
        _stop: Sender<()>,
    }

    /// The desktop's accent now, and a thread that calls `changed` with each
    /// new one.
    pub fn start(changed: impl Fn(Accent) + Send + Sync + 'static) -> (Accent, Option<Watch>) {
        let read = || crowbar_fs_engine::accent::accent().map_or_else(Accent::default, shades);
        let mut stamp = crowbar_fs_engine::accent::stamp();
        let first = read();
        let mut last = first;
        let (stop, stopped) = crossbeam_channel::bounded(0);
        let spawned = std::thread::Builder::new()
            .name("crowbar-accent".into())
            .spawn(move || {
                while stopped.recv_timeout(EVERY) == Err(RecvTimeoutError::Timeout) {
                    let now = crowbar_fs_engine::accent::stamp();
                    if now == stamp {
                        continue;
                    }
                    stamp = now;
                    let accent = read();
                    if accent != last {
                        last = accent;
                        changed(accent);
                    }
                }
            });
        (first, spawned.is_ok().then_some(Watch { _stop: stop }))
    }

    /// The colour's shades, about as far apart as Windows makes them.
    pub(super) fn shades([r, g, b]: [u8; 3]) -> Accent {
        let mix = |to: u8, share: f32| {
            let one = |c: u8| (f32::from(c) + (f32::from(to) - f32::from(c)) * share).round() as u8;
            Color32::from_rgb(one(r), one(g), one(b))
        };
        Accent {
            base: Color32::from_rgb(r, g, b),
            light: [mix(255, 0.15), mix(255, 0.35), mix(255, 0.6)],
            dark: [mix(0, 0.2), mix(0, 0.4), mix(0, 0.6)],
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::Accent;

    pub struct Watch;

    pub fn start(_changed: impl Fn(Accent) + Send + Sync + 'static) -> (Accent, Option<Watch>) {
        (Accent::default(), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG contrast ratio between two colours.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let luminance = |c: Color32| {
            let lin = |x: u8| {
                let x = x as f32 / 255.0;
                if x <= 0.04045 {
                    x / 12.92
                } else {
                    ((x + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
        };
        let (x, y) = (luminance(a), luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    fn accents() -> Vec<Accent> {
        // The default blue, and Windows' yellow and dark green, which are the
        // hardest for a dark and a light selection respectively.
        let solid = |base: Color32| Accent {
            base,
            light: [mix(base, Color32::WHITE, 0.3); 3],
            dark: [mix(base, Color32::BLACK, 0.3); 3],
        };
        vec![
            Accent::default(),
            solid(Color32::from_rgb(0xFF, 0xB9, 0x00)),
            solid(Color32::from_rgb(0x10, 0x7C, 0x10)),
        ]
    }

    #[test]
    fn names_stay_readable_on_the_selection() {
        for accent in accents() {
            for theme in [Theme::Dark, Theme::Light] {
                let v = visuals(theme, &accent);
                let ratio = contrast(v.text_color(), v.selection.bg_fill);
                assert!(ratio >= 4.5, "{theme:?} {accent:?}: contrast {ratio:.1}");
                assert_eq!(v.dark_mode, theme == Theme::Dark);
            }
        }
    }

    #[test]
    fn text_is_readable_on_every_background() {
        for theme in [Theme::Dark, Theme::Light] {
            let v = visuals(theme, &Accent::default());
            let n = neutrals(theme);
            for bg in [n.content, n.chrome, n.flyout, n.field, n.hover] {
                assert!(contrast(v.text_color(), bg) >= 7.0, "{theme:?} text");
                assert!(contrast(v.weak_text_color(), bg) >= 4.5, "{theme:?} weak");
            }
            assert_eq!(content_fill(&v), n.content);
        }
    }

    #[test]
    fn mix_goes_from_one_colour_to_the_other() {
        let (a, b) = (
            Color32::from_rgb(0, 100, 200),
            Color32::from_rgb(200, 0, 100),
        );
        assert_eq!(mix(a, b, 0.0), a);
        assert_eq!(mix(a, b, 1.0), b);
        assert_eq!(mix(a, b, 0.5), Color32::from_rgb(100, 50, 150));
        assert_eq!(mix(a, b, 7.0), b);
    }

    #[test]
    fn the_accent_is_read_from_windows() {
        let ctx = egui::Context::default();
        let t = std::time::Instant::now();
        let mut watch = AccentWatch::spawn();
        let accent = watch.first(&ctx);
        eprintln!("accent {accent:?} read in {:?}", t.elapsed());
        // Nothing changed since.
        assert_eq!(watch.changed(), None);
        // Fully opaque colours, and the shades really are lighter and darker.
        let sum = |c: Color32| c.r() as u32 + c.g() as u32 + c.b() as u32;
        assert!(sum(accent.light[2]) >= sum(accent.base));
        assert!(sum(accent.dark[2]) <= sum(accent.base));
    }
}
