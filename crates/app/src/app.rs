//! The eframe application: owns the open folder and its history, and draws
//! the window.

use crate::folder::{FolderModel, LoadState};
use crate::nav::History;
use crate::perf::{BenchStep, FrameTimes, ScrollBench, Summary};
use crate::selection::{Mods, Selection, TypeAhead};
use crate::sort::{SortKey, SortWorker};
use crate::ui;
use crate::ui::address::{AddressBar, NavCommand, NavState};
use crate::ui::table::Scroll;
use crowbar_fs_engine::{default_lister, Lister};
use egui::{
    FontData, FontDefinitions, FontFamily, FontId, Key, Modifiers, PointerButton, TextStyle,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

pub struct CrowbarApp {
    lister: Arc<dyn Lister>,
    folder: FolderModel,
    history: History,
    address: AddressBar,
    sort: SortWorker,
    selection: Selection,
    type_ahead: TypeAhead,
    /// Rows per page in the table, from the last frame (for PgUp/PgDn).
    page_rows: usize,
    /// Where the table should scroll on the next frame.
    scroll: Scroll,
    /// The table's viewport as last drawn.
    viewport: Option<ui::table::Viewport>,
    times: FrameTimes,
    /// Our own logic + ui time for the last frame, in ms.
    last_app_ms: Option<f32>,
    /// F12 frame-time overlay.
    overlay: bool,
    /// `--scroll-bench`: scroll the folder, print frame times, quit.
    bench: Option<ScrollBench>,
}

impl CrowbarApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        start: PathBuf,
        ui_font: Option<Vec<u8>>,
        scroll_bench: bool,
    ) -> std::io::Result<Self> {
        install_fonts(&cc.egui_ctx, ui_font);
        let lister: Arc<dyn Lister> = Arc::from(default_lister());
        let ctx = cc.egui_ctx.clone();
        let sort = SortWorker::spawn(move || ctx.request_repaint())?;
        let folder = open_folder(&cc.egui_ctx, &lister, start.clone(), SortKey::default());
        set_title(&cc.egui_ctx, &folder);
        Ok(Self {
            lister,
            folder,
            history: History::new(start),
            address: AddressBar::default(),
            sort,
            selection: Selection::default(),
            type_ahead: TypeAhead::default(),
            page_rows: 1,
            scroll: Scroll::Top,
            viewport: None,
            times: FrameTimes::new(),
            last_app_ms: None,
            overlay: false,
            bench: scroll_bench.then(ScrollBench::new),
        })
    }

    fn run(&mut self, ctx: &egui::Context, command: NavCommand) {
        let target = match command {
            NavCommand::Back => self.history.go_back().map(|p| p.to_path_buf()),
            NavCommand::Forward => self.history.go_forward().map(|p| p.to_path_buf()),
            NavCommand::Up => self
                .history
                .parent()
                .filter(|parent| self.history.navigate(parent.clone())),
            NavCommand::Refresh => Some(self.history.current().to_path_buf()),
            // Going to the folder you are in refreshes it, like Explorer.
            NavCommand::Go(path) => {
                self.history.navigate(path);
                Some(self.history.current().to_path_buf())
            }
        };
        if let Some(path) = target {
            self.show_folder(ctx, path);
        }
    }

    /// Replaces the open folder. The old listing is cancelled when its model drops.
    fn show_folder(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.folder = open_folder(ctx, &self.lister, path, self.folder.sort_key());
        self.selection = Selection::default();
        self.type_ahead.reset();
        self.scroll = Scroll::Top;
        set_title(ctx, &self.folder);
    }

    /// The command for `flat` if it is a folder (files open in Phase 3).
    fn activate(&self, flat: usize) -> Option<NavCommand> {
        let entry = self.folder.get(flat)?;
        entry
            .is_dir
            .then(|| NavCommand::Go(self.folder.path().join(&entry.name)))
    }

    /// Keyboard and mouse shortcuts that work anywhere outside the address field.
    fn shortcut(&mut self, ui: &mut egui::Ui) -> Option<NavCommand> {
        if self.address.is_editing() {
            return None;
        }
        let pressed = |ui: &mut egui::Ui, mods: Modifiers, key: Key| {
            ui.input_mut(|i| i.consume_key(mods, key))
        };
        if pressed(ui, Modifiers::COMMAND, Key::L) || pressed(ui, Modifiers::ALT, Key::D) {
            self.address.start_editing(self.history.current());
            return None;
        }
        let back = pressed(ui, Modifiers::ALT, Key::ArrowLeft)
            || pressed(ui, Modifiers::NONE, Key::Backspace)
            || ui.input(|i| i.pointer.button_pressed(PointerButton::Extra1));
        let forward = pressed(ui, Modifiers::ALT, Key::ArrowRight)
            || ui.input(|i| i.pointer.button_pressed(PointerButton::Extra2));
        if back {
            Some(NavCommand::Back)
        } else if forward {
            Some(NavCommand::Forward)
        } else if pressed(ui, Modifiers::ALT, Key::ArrowUp) {
            Some(NavCommand::Up)
        } else if pressed(ui, Modifiers::NONE, Key::F12) {
            self.overlay = !self.overlay;
            None
        } else if pressed(ui, Modifiers::NONE, Key::F5) {
            Some(NavCommand::Refresh)
        } else if pressed(ui, Modifiers::NONE, Key::Enter) {
            let focus = self.selection.focus();
            focus
                .filter(|&flat| self.selection.contains(flat))
                .and_then(|flat| self.activate(flat))
        } else {
            None
        }
    }

    /// Arrows, PgUp/PgDn, Home/End (with Shift and Ctrl), Ctrl+A, Ctrl+Space,
    /// Esc, and type-to-select.
    fn selection_keys(&mut self, ui: &egui::Ui) {
        if self.address.is_editing() {
            return;
        }
        let events = ui.input(|i| i.events.clone());
        let now = Instant::now();
        for event in events {
            let rows = &self.folder;
            let n = rows.len();
            let focus = self.selection.focus_row(rows);
            match event {
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if !modifiers.alt => {
                    let mods = Mods {
                        ctrl: modifiers.command,
                        shift: modifiers.shift,
                    };
                    let page = self.page_rows;
                    let target = match key {
                        Key::ArrowDown => Some(focus.map_or(0, |r| r + 1)),
                        Key::ArrowUp => Some(focus.map_or(0, |r| r.saturating_sub(1))),
                        Key::PageDown => Some(focus.map_or(0, |r| r + page)),
                        Key::PageUp => Some(focus.map_or(0, |r| r.saturating_sub(page))),
                        Key::Home => Some(0),
                        Key::End => Some(n.saturating_sub(1)),
                        Key::A if mods.ctrl => {
                            self.selection.select_all(n);
                            None
                        }
                        Key::Space if mods.ctrl => {
                            self.selection.toggle_focus();
                            None
                        }
                        Key::Escape => {
                            self.selection.clear();
                            self.type_ahead.reset();
                            None
                        }
                        _ => None,
                    };
                    if let (Some(row), Some(last)) = (target, n.checked_sub(1)) {
                        self.selection.move_to(rows, row, mods);
                        self.scroll = Scroll::Row(row.min(last));
                        self.type_ahead.reset();
                    }
                }
                egui::Event::Text(text) => {
                    if let Some(row) = self.type_ahead.type_text(&text, now, rows, focus) {
                        self.selection.move_to(rows, row, Mods::default());
                        self.scroll = Scroll::Row(row);
                    }
                }
                _ => {}
            }
        }
    }
}

impl eframe::App for CrowbarApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let previous_frame = frame.info().cpu_usage;
        self.times.begin(previous_frame);
        self.folder.poll();
        if let Some(result) = self.sort.try_result() {
            self.folder.apply_sort(result);
        }
        let now = Instant::now();
        if let Some(request) = self.folder.take_sort_request(now) {
            self.sort.request(request);
        } else if let Some(due) = self.folder.sort_due_in(now) {
            ctx.request_repaint_after(due);
        }
        self.bench_step(ctx, previous_frame);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let mut command = self.shortcut(ui);
        self.selection_keys(ui);
        egui::Panel::top("address").show(ui, |ui| {
            ui.add_space(4.0);
            let state = NavState {
                can_back: self.history.can_go_back(),
                can_forward: self.history.can_go_forward(),
                can_up: self.history.parent().is_some(),
            };
            if let Some(c) = self.address.show(ui, self.history.current(), &state) {
                command = Some(c);
            }
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui::status::show(ui, &self.folder, self.selection.count());
        });
        egui::CentralPanel::default().show(ui, |ui| {
            // Nothing listed at all: say why in the list area, not just the status bar.
            if let (LoadState::Failed(err), 0) = (self.folder.state(), self.folder.len()) {
                ui.centered_and_justified(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                });
                return;
            }
            // Under the table: rows, headers and the scroll bar sit on top and
            // take their own clicks, so this only sees clicks on empty space.
            let background = ui.interact(
                ui.max_rect(),
                ui.scope_id().with("table-background"),
                egui::Sense::CLICK,
            );
            let scroll = std::mem::replace(&mut self.scroll, Scroll::Keep);
            let out = ui::table::show(ui, &self.folder, &self.selection, scroll, self.viewport);
            // Explorer: a plain click on empty space clears the selection.
            let plain = ui.input(|i| !i.modifiers.command && !i.modifiers.shift);
            if background.clicked() && out.clicked.is_none() && plain {
                self.selection.clear();
                self.type_ahead.reset();
            }
            self.page_rows = out.page_rows;
            self.viewport = out.viewport;
            if let Some((row, mods)) = out.clicked {
                self.selection.click(&self.folder, row, mods);
                self.type_ahead.reset();
            }
            if let Some(column) = out.sort_clicked {
                let key = self.folder.sort_key().clicked(column);
                self.folder.set_sort_key(key);
                // Send the request from `logic` on the next frame.
                ui.ctx().request_repaint();
            }
            if let Some(c) = out.activated.and_then(|flat| self.activate(flat)) {
                command = Some(c);
            }
        });
        if let Some(command) = command {
            self.run(&ctx, command);
        }
        if self.overlay {
            self.show_overlay(&ctx);
        }
        self.last_app_ms = self.times.end().map(|d| d.as_secs_f32() * 1e3);
    }
}

impl CrowbarApp {
    /// One frame of `--scroll-bench`.
    fn bench_step(&mut self, ctx: &egui::Context, previous_frame: Option<f32>) {
        let Some(bench) = &mut self.bench else {
            return;
        };
        if let LoadState::Failed(err) = self.folder.state() {
            eprintln!("scroll-bench: cannot list the folder: {err}");
            self.bench = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let listed = *self.folder.state() == LoadState::Done;
        if listed && self.folder.len() == 0 {
            // No rows means no viewport, so it would wait forever.
            eprintln!("scroll-bench: the folder is empty, nothing to scroll");
            self.bench = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let ready = listed && self.folder.fully_sorted() && self.viewport.is_some();
        let (rows, page) = (self.folder.len(), self.page_rows);
        match bench.step(
            ready,
            rows,
            page,
            previous_frame.map(|s| s * 1e3),
            self.last_app_ms,
        ) {
            BenchStep::Wait => {}
            BenchStep::ScrollTo(row) => self.scroll = Scroll::Row(row),
            BenchStep::Done => {
                println!("{}", bench.report(rows, page));
                self.bench = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        // Draw continuously while benchmarking.
        ctx.request_repaint();
    }

    /// F12: frame times over the last frames drawn (the UI only redraws when
    /// something changes, so idle time is not counted).
    fn show_overlay(&self, ctx: &egui::Context) {
        let line = |name: &str, s: Option<Summary>| match s {
            Some(s) => format!(
                "{name}  p50 {:.2}  p99 {:.2}  max {:.2} ms",
                s.p50, s.p99, s.max
            ),
            None => format!("{name}  -"),
        };
        egui::Area::new(egui::Id::unique("perf-overlay"))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -36.0])
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.style_mut().override_text_style = Some(TextStyle::Monospace);
                    ui.label(format!("last {} frames (F12)", FrameTimes::WINDOW));
                    ui.label(line("frame", self.times.frame.summary()));
                    ui.label(line("app  ", self.times.app.summary()));
                });
            });
    }
}

fn open_folder(
    ctx: &egui::Context,
    lister: &Arc<dyn Lister>,
    path: PathBuf,
    key: SortKey,
) -> FolderModel {
    let ctx = ctx.clone();
    FolderModel::open(path, key, Arc::clone(lister), move || ctx.request_repaint())
}

fn set_title(ctx: &egui::Context, folder: &FolderModel) {
    let name = folder.path().file_name().map_or_else(
        || folder.path().display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
        "{name} - Crowbar Explorer"
    )));
}

/// Segoe UI first when available; egui's own fonts and the system fallback
/// (CJK, Arabic, ...) still cover what it lacks.
fn install_fonts(ctx: &egui::Context, ui_font: Option<Vec<u8>>) {
    let mut fonts = FontDefinitions::default();
    if let Some(bytes) = ui_font {
        fonts
            .font_data
            .insert("Segoe UI".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "Segoe UI".into());
    }
    ctx.set_fonts(fonts);
    ctx.all_styles_mut(|style| {
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(11.0));
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::proportional(18.0));
    });
}
