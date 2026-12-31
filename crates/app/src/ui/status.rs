//! Status bar: item count, load progress, errors and the last command's
//! error; at the right, the search index and the offers to set it up.

use crate::app::WatchStatus;
use crate::folder::{FolderModel, LoadState};
use crate::format::thousands;
use crate::search::{NoIndex, Source};
use crowbar_index::proto::{VolumeState, VolumeStatus};
use egui::Ui;
use std::time::{Duration, Instant};

/// How long a notice shows before it fades, and how long the fade takes.
const NOTICE_SHOWN: Duration = Duration::from_secs(3);
const NOTICE_FADE: Duration = Duration::from_millis(600);

/// What the bar says after the rest: the last command's error, or else a
/// notice.
#[derive(Debug, Clone, Copy)]
pub enum Said<'a> {
    Error(&'a str),
    Notice(&'a Notice),
}

/// A short note that something worked ("Copied the path"): muted, gone
/// after a few seconds. Errors stay, in red, until the next command.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    text: String,
    at: Instant,
}

impl Notice {
    pub fn new(text: impl Into<String>, now: Instant) -> Self {
        Self {
            text: text.into(),
            at: now,
        }
    }

    /// Whether it still shows at `now`.
    pub fn alive(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.at) < NOTICE_SHOWN + NOTICE_FADE
    }

    /// 1 while shown, then down to 0 over the fade.
    fn opacity(&self, now: Instant) -> f32 {
        let age = now.saturating_duration_since(self.at);
        let into_fade = age.saturating_sub(NOTICE_SHOWN);
        1.0 - (into_fade.as_secs_f32() / NOTICE_FADE.as_secs_f32()).min(1.0)
    }
}

/// The whole bar: `right` (drawn right to left) takes the room it needs, and
/// `left` has what remains, so that no text pushes the buttons off the window.
pub fn bar(ui: &mut Ui, right: impl FnOnce(&mut Ui), left: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            right(ui);
            ui.add_space(12.0);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), left);
        });
    });
}

/// Draws `add` in a bar `width` wide, and returns each text drawn with where
/// it starts and ends.
#[cfg(test)]
pub(crate) fn drawn(width: f32, mut add: impl FnMut(&mut Ui)) -> Vec<(String, egui::Rangef)> {
    let ctx = egui::Context::default();
    let mut fonts = egui::FontDefinitions::default();
    let ours = fonts.families[&egui::FontFamily::Proportional].clone();
    for name in [crate::ui::command_bar::ICON_FAMILY, crate::ui::SEMIBOLD] {
        let family = egui::FontFamily::Name(name.into());
        fonts.families.insert(family, ours.clone());
    }
    ctx.set_fonts(fonts);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 60.0));
    let mut texts = Vec::new();
    // The first frame only learns the sizes.
    for _ in 0..2 {
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, &mut add);
        out.textures_delta.clear(); // no GPU here
        texts = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) if !t.galley.text().is_empty() => {
                    let rows: String = t.galley.rows.iter().map(|r| r.text()).collect();
                    Some((rows, t.visual_bounding_rect().x_range()))
                }
                _ => None,
            })
            .collect();
    }
    texts
}

/// Text cut with an ellipsis where the room ends; all of it is on its tip.
fn cut(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    ui.add(egui::Label::new(text).truncate())
}

/// The left of the bar: how many items, what is selected, then anything
/// going on. How long listing and sorting took shows on the count's tip.
pub fn show(
    ui: &mut Ui,
    folder: &FolderModel,
    selected: usize,
    selected_bytes: Option<u64>,
    watch: &WatchStatus,
    said: Option<Said<'_>>,
    busy: Option<&str>,
) {
    ui.spacing_mut().item_spacing.x = 8.0;
    let gap = 20.0;
    let n = folder.len();
    let count = match folder.search_total() {
        Some(total) => results_count(n as u64, total),
        None if folder.count() > n => format!(
            "{} of {} items",
            thousands(n as u64),
            thousands(folder.count() as u64)
        ),
        None => format!(
            "{} {}",
            thousands(n as u64),
            if n == 1 { "item" } else { "items" }
        ),
    };
    let weak = ui.visuals().weak_text_color();
    let count = cut(ui, egui::RichText::new(count).color(weak));
    if let Some(times) = timings(folder) {
        count.on_hover_text(times);
    }
    if selected > 0 {
        ui.add_space(gap);
        let mut text = format!("{} selected", thousands(selected as u64));
        if let Some(bytes) = selected_bytes {
            text.push_str(&format!(" \u{B7} {}", crate::format::total(bytes)));
        }
        cut(ui, egui::RichText::new(text).color(weak));
    }
    match folder.state() {
        LoadState::Loading => {
            ui.add_space(gap);
            crate::ui::spinner(ui);
            ui.label("Loading");
        }
        LoadState::Done if folder.len() > 0 && !folder.fully_sorted() => {
            ui.add_space(gap);
            ui.weak("Sorting");
        }
        LoadState::Done => {}
        LoadState::Failed(err) => {
            ui.add_space(gap);
            let red = ui.visuals().error_fg_color;
            cut(ui, egui::RichText::new(err).color(red));
        }
    }
    match watch {
        WatchStatus::Off(why) => {
            ui.add_space(gap);
            cut(
                ui,
                egui::RichText::new("Not watching (F5 to refresh)").weak(),
            )
            .on_hover_text(format!("Changes do not show up by themselves: {why}"));
        }
        WatchStatus::Archive => {
            ui.add_space(gap);
            cut(ui, egui::RichText::new("Archive: read-only").weak())
                .on_hover_text("Open or copy items to work with them, or use Extract all");
        }
        WatchStatus::Starting | WatchStatus::Watching => {}
    }
    if let Some(busy) = busy {
        ui.add_space(gap);
        crate::ui::spinner(ui);
        ui.scope(|ui| {
            // What was said last is read too.
            if said.is_some() {
                ui.set_max_width(ui.available_width() / 2.0);
            }
            cut(ui, busy);
        });
    }
    match said {
        Some(Said::Error(message)) => {
            ui.add_space(gap);
            let red = ui.visuals().error_fg_color;
            cut(ui, egui::RichText::new(message).color(red));
        }
        Some(Said::Notice(notice)) => notice_label(ui, notice, gap),
        None => {}
    }
}

/// A notice in the muted colour, fading out at the end.
fn notice_label(ui: &mut Ui, notice: &Notice, gap: f32) {
    let now = Instant::now();
    let opacity = notice.opacity(now);
    if opacity <= 0.0 {
        return;
    }
    ui.add_space(gap);
    let color = ui.visuals().weak_text_color().gamma_multiply(opacity);
    cut(ui, egui::RichText::new(&notice.text).color(color));
    // Wake for the fade, then smoothly through it.
    let age = now.saturating_duration_since(notice.at);
    ui.ctx().request_repaint_after(if age < NOTICE_SHOWN {
        NOTICE_SHOWN - age
    } else {
        Duration::from_millis(16)
    });
}

/// "Listed in 0.6 ms (first rows 0.5 ms), sorted in 0.1 ms".
fn timings(folder: &FolderModel) -> Option<String> {
    let verb = if folder.is_results() {
        "Searched"
    } else {
        "Listed"
    };
    let (first, done) = (folder.first_rows_after()?, folder.done_after()?);
    let mut text = format!("{verb} in {} (first rows {})", ms(done), ms(first));
    if let Some(took) = folder.sort_took().filter(|_| folder.fully_sorted()) {
        text.push_str(&format!(", sorted in {}", ms(took)));
    }
    Some(text)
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

/// What the user asked for from the new-version offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAsk {
    /// Open the release page.
    Open,
    /// Not this version.
    Dismiss,
}

/// "Crowbar Explorer 1.7.0 is out", in the accent colour, and a ✕; drawn
/// right to left, to the left of the index line.
pub fn update_offer(ui: &mut Ui, version: crate::updates::Version) -> Option<UpdateAsk> {
    let mut ask = None;
    ui.add_space(12.0);
    let close = egui::Button::new(crate::ui::command_bar::icon(ui, '\u{E711}', "\u{2715}"))
        .small()
        .frame(false);
    if ui.add(close).on_hover_text("Not this version").clicked() {
        ask = Some(UpdateAsk::Dismiss);
    }
    let text = egui::RichText::new(format!("Crowbar Explorer {version} is out"))
        .color(crate::theme::accent(ui.visuals()));
    if ui
        .link(text)
        .on_hover_text(
            "Opens the release page on GitHub. Crowbar asks GitHub for new versions once a \
             day; turn that off in the command palette (Ctrl+P): \"Updates\".",
        )
        .clicked()
    {
        ask = Some(UpdateAsk::Open);
    }
    ask
}

/// What the user asked for from the offer to fix keys left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleAsk {
    /// Point the keys at this Crowbar.
    Fix,
    /// Remove them: folders open in File Explorer again.
    TurnOff,
    /// Not now (asked again at the next start).
    Dismiss,
}

/// "Folders open in a Crowbar that is gone  Fix · Turn off  ✕", in the
/// warning colour; drawn right to left, like the new-version offer.
pub fn stale_offer(ui: &mut Ui, stale: &crate::explorer_switch::Stale) -> Option<StaleAsk> {
    use crate::explorer_switch::Stale;
    let mut ask = None;
    ui.add_space(12.0);
    let close = egui::Button::new(crate::ui::command_bar::icon(ui, '\u{E711}', "\u{2715}"))
        .small()
        .frame(false);
    if ui.add(close).on_hover_text("Not now").clicked() {
        ask = Some(StaleAsk::Dismiss);
    }
    if ui
        .link("Turn off")
        .on_hover_text(if cfg!(windows) {
            "Folders, drives and Win+E open in File Explorer again"
        } else {
            "Folders open in the desktop's file manager again"
        })
        .clicked()
    {
        ask = Some(StaleAsk::TurnOff);
    }
    let accent = crate::theme::accent(ui.visuals());
    if ui
        .link(egui::RichText::new("Fix").color(accent))
        .on_hover_text(if cfg!(windows) {
            "Open folders, drives and Win+E in this Crowbar"
        } else {
            "Open folders from other programs in this Crowbar"
        })
        .clicked()
    {
        ask = Some(StaleAsk::Fix);
    }
    let (text, tip) = match stale {
        Stale::Gone(exe) => (
            "Folders are set to open in a Crowbar that is gone".to_owned(),
            format!(
                "{} is not there any more: {}.",
                exe.display(),
                if cfg!(windows) {
                    "opening a folder or drive shows \"Application not found\""
                } else {
                    "\"Show in folder\" in other programs may do nothing"
                }
            ),
        ),
        Stale::Partial => (
            "Open folders in Crowbar is half set up".to_owned(),
            if cfg!(windows) {
                "Some of its registry keys are missing or were changed since."
            } else {
                "\"Show in folder\" in other programs comes to Crowbar, but another \
                 program opens folders."
            }
            .to_owned(),
        ),
    };
    let warn = ui.visuals().warn_fg_color;
    ui.label(egui::RichText::new(text).color(warn))
        .on_hover_text(tip);
    ask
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
            let muted = crate::theme::muted(ui.visuals());
            let label = ui
                .label(egui::RichText::new(&text).color(muted))
                .on_hover_text(tip);
            // A live dot: green when every drive is current, amber while
            // one is being read.
            let current = |v: &VolumeStatus| v.state == VolumeState::Ready;
            let ready = !volumes.is_empty() && volumes.iter().all(current);
            let dark = ui.visuals().dark_mode;
            let color = match (ready, dark) {
                (true, true) => egui::Color32::from_rgb(0x4C, 0xC3, 0x8A),
                (true, false) => egui::Color32::from_rgb(0x16, 0xA3, 0x4A),
                (false, _) => ui.visuals().warn_fg_color,
            };
            let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 16.0), egui::Sense::hover());
            ui.painter().circle_filled(dot.center(), 3.0, color);
            if cfg!(target_os = "linux") {
                label.on_hover_text(LOCAL_TIP);
            } else if *source == Source::InProcess {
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
            if !cfg!(target_os = "linux") {
                offers(ui, "Reinstall the helper (admin prompt)", &mut ask);
            }
            ui.colored_label(ui.visuals().warn_fg_color, "Index unavailable")
                .on_hover_text(why);
        }
        Source::Walk(NoIndex::Off) => {
            ui.weak("Index off: search walks the open folder")
                .on_hover_text("Turn it on in the command palette (Ctrl+Shift+P): Search index");
        }
        Source::Walk(NoIndex::Unsupported) => {}
    }
    ask
}

/// What the Linux index is, under its line.
const LOCAL_TIP: &str = "The names, sizes and dates of the files on this computer's disks, for \
     instant search. It is kept in your own data folder, for you only. Changes in your home \
     folder show within a second, elsewhere within about 20 minutes. Folders on USB disks and \
     on the network are searched without it. Turn it off in the command palette \
     (Ctrl+Shift+P): Search index.";

/// The Linux index's line, and how it was made.
fn local_line(v: &VolumeStatus) -> (String, String) {
    let items = thousands(v.records);
    let text = match v.state {
        VolumeState::Loading => format!("Reading the disks \u{b7} {items} items so far"),
        VolumeState::Rebuilding => format!("Index: looking for changes \u{b7} {items} items"),
        VolumeState::Ready => format!("Index up to date \u{b7} {items} items"),
        VolumeState::Stopped => "Index stopped".to_owned(),
    };
    let tip = format!(
        "{items} items, {:.0} MB, {}",
        v.memory as f64 / 1e6,
        v.detail
    );
    (text, tip)
}

/// One line for the index's drives, and a tooltip with each one.
fn volumes_line(volumes: &[VolumeStatus]) -> (String, String) {
    if volumes.is_empty() {
        return ("Index: starting".into(), String::new());
    }
    if let ([v], true) = (volumes, cfg!(target_os = "linux")) {
        return local_line(v);
    }
    let records: u64 = volumes.iter().map(|v| v.records).sum();
    let busy: Vec<&str> = volumes
        .iter()
        .filter(|v| v.state != VolumeState::Ready)
        .map(|v| v.root.trim_end_matches('\\'))
        .collect();
    let text = if busy.is_empty() {
        format!("Index up to date \u{b7} {} items", thousands(records))
    } else {
        format!("Indexing {}", busy.join(" "))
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

#[cfg(test)]
mod tests {

    #[test]
    fn notices_show_then_fade_out() {
        let at = Instant::now();
        let n = Notice::new("Copied the path", at);
        assert_eq!(n.opacity(at), 1.0);
        assert_eq!(n.opacity(at + Duration::from_millis(2900)), 1.0);
        let half = n.opacity(at + NOTICE_SHOWN + NOTICE_FADE / 2);
        assert!((half - 0.5).abs() < 0.01, "{half}");
        assert!(n.alive(at + NOTICE_SHOWN));
        assert!(!n.alive(at + NOTICE_SHOWN + NOTICE_FADE));
        assert_eq!(n.opacity(at + Duration::from_secs(10)), 0.0);
    }
    use super::*;

    /// A long file name in a message left no room for the index line and its
    /// buttons: they were drawn past the window's edge.
    #[test]
    fn a_long_message_leaves_the_buttons_on_the_window() {
        let long = format!("Cannot rename {}: no space left", "a long name ".repeat(40));
        for width in [480.0, 800.0, 1100.0] {
            for text in ["Copied", &long] {
                let texts = drawn(width, |ui| {
                    let right = |ui: &mut Ui| {
                        ui.weak("Index up to date");
                        let _ = ui.button("Fix");
                    };
                    bar(ui, right, |ui| {
                        cut(ui, "12 items");
                        cut(ui, text);
                    });
                });
                assert_eq!(texts.len(), 4, "{texts:?}");
                let said = texts.iter().find(|(t, _)| t.starts_with("C")).unwrap();
                let fix = texts.iter().find(|(t, _)| t == "Fix").unwrap();
                assert!(said.1.max <= fix.1.min, "{width}: {texts:?}");
                assert_eq!(said.0.ends_with('\u{2026}'), text == long, "{texts:?}");
                assert!(texts.iter().any(|(t, _)| t == "Index up to date"));
                assert!(texts
                    .iter()
                    .all(|(_, x)| x.min >= -1.0 && x.max <= width + 1.0));
            }
        }
    }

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
        assert_eq!(
            volumes_line(&ready).0,
            "Index up to date \u{b7} 1,500 items"
        );
        let loading = [
            v("C:\\", VolumeState::Ready, 1),
            v("E:\\", VolumeState::Loading, 0),
        ];
        assert_eq!(volumes_line(&loading).0, "Indexing E:");
    }

    #[test]
    fn the_linux_index_says_how_far_it_is() {
        let v = |state| VolumeStatus {
            root: "/".into(),
            state,
            records: 1_500,
            memory: 2_000_000,
            detail: "read in 3.0 s".into(),
        };
        let line = |state| local_line(&v(state)).0;
        assert_eq!(
            line(VolumeState::Loading),
            "Reading the disks \u{b7} 1,500 items so far"
        );
        assert_eq!(
            line(VolumeState::Ready),
            "Index up to date \u{b7} 1,500 items"
        );
        assert_eq!(
            local_line(&v(VolumeState::Ready)).1,
            "1,500 items, 2 MB, read in 3.0 s"
        );
    }

    /// One frame of the offer, right to left as in the status bar.
    fn offer_frame(
        ctx: &egui::Context,
        stale: &crate::explorer_switch::Stale,
        events: Vec<egui::Event>,
    ) -> (Option<StaleAsk>, Vec<(String, egui::Rect)>) {
        let mut ask = None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 40.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ask = stale_offer(ui, stale);
            });
        });
        out.textures_delta.clear();
        let texts = out
            .shapes
            .into_iter()
            .filter_map(|s| match s.shape {
                egui::Shape::Text(t) => {
                    Some((t.galley.text().to_owned(), t.visual_bounding_rect()))
                }
                _ => None,
            })
            .collect();
        (ask, texts)
    }

    fn click(at: egui::Pos2) -> Vec<egui::Event> {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(at), button(true), button(false)]
    }

    #[test]
    fn the_stale_offer_says_what_and_fixes_or_turns_off() {
        use crate::explorer_switch::Stale;
        let gone = Stale::Gone(r"D:\old\crowbar.exe".into());
        for (word, want) in [("Fix", StaleAsk::Fix), ("Turn off", StaleAsk::TurnOff)] {
            let ctx = egui::Context::default();
            let (ask, texts) = offer_frame(&ctx, &gone, vec![]);
            assert_eq!(ask, None);
            assert!(
                texts
                    .iter()
                    .any(|(t, _)| t.contains("a Crowbar that is gone")),
                "{texts:?}"
            );
            let rect = texts
                .iter()
                .find(|(t, _)| t == word)
                .map(|(_, r)| *r)
                .unwrap();
            // Hover first, as a real pointer does, then click.
            offer_frame(&ctx, &gone, vec![egui::Event::PointerMoved(rect.center())]);
            let (ask, _) = offer_frame(&ctx, &gone, click(rect.center()));
            assert_eq!(ask, Some(want), "{word}");
        }
        let ctx = egui::Context::default();
        let (_, texts) = offer_frame(&ctx, &Stale::Partial, vec![]);
        assert!(
            texts.iter().any(|(t, _)| t.contains("half set up")),
            "{texts:?}"
        );
    }
}
