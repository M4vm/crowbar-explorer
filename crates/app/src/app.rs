//! The eframe application: owns the open folder and its history, and draws
//! the window.
//!
//! The open folder is watched. A change re-lists it in the background (see
//! [`RefreshTimer`]) into a second model, which replaces the shown one once it
//! is listed and sorted, carrying the selection over by name. The scroll
//! position is egui's and simply stays.
//!
//! File commands (open, delete, rename, copy/cut/paste) are in [`commands`].
//!
//! Searching shows results in place of the folder: typing in the search box
//! starts a search into the second model (like a refresh), which replaces the
//! shown list once it has results; the folder is put aside and comes back
//! with its selection when the search ends (Esc, Back, or any navigation).

mod commands;
mod palette;

use crate::folder::{FolderModel, LoadState};
use crate::icons::Icons;
use crate::nav::History;
use crate::perf::{BenchStep, FrameTimes, ScrollBench, Summary};
use crate::refresh::RefreshTimer;
use crate::search::{Scope, Searcher, Source};
use crate::selection::{find_flat, Mods, Rows, Selection, TypeAhead};
use crate::sort::{SortKey, SortWorker};
use crate::thumbs::Thumbs;
use crate::ui;
use crate::ui::address::{AddressBar, NavCommand, NavState};
use crate::ui::grid;
use crate::ui::rename::Rename;
use crate::ui::search_box::{SearchAsk, SearchBox};
use crate::ui::status::IndexAsk;
use crate::ui::table::{Marks, Scroll};
use commands::{CutMarks, MenuAsk, WantSelect};
use crowbar_fs_engine::{default_lister, watch_folder, FileOps, Lister, OpId, WatchEvent, Watcher};
use egui::{
    FontData, FontDefinitions, FontFamily, FontId, Key, Modifiers, PointerButton, TextStyle,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

/// How the list is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum View {
    Details,
    /// Thumbnail tiles, the picture this many points square.
    Grid(f32),
}

impl View {
    /// One Ctrl+scroll step: bigger tiles for `zoom_in`, else smaller; the
    /// smallest tiles go back to details, and details zooms into tiles.
    pub fn zoomed(self, zoom_in: bool) -> View {
        let edges = grid::EDGES;
        match (self, zoom_in) {
            (View::Details, true) => View::Grid(edges[0]),
            (View::Details, false) => View::Details,
            (View::Grid(edge), true) => {
                View::Grid(edges.iter().copied().find(|&e| e > edge).unwrap_or(edge))
            }
            (View::Grid(edge), false) => match edges.iter().rev().copied().find(|&e| e < edge) {
                Some(e) => View::Grid(e),
                None => View::Details,
            },
        }
    }
}

/// Whether the open folder updates by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchStatus {
    Starting,
    Watching,
    /// Not watching, and why (F5 still refreshes).
    Off(String),
    /// Inside an archive: nothing to watch, and read-only.
    Archive,
}

pub struct CrowbarApp {
    lister: Arc<dyn Lister>,
    folder: FolderModel,
    /// A fresh listing of the same folder, swapped in once it is settled.
    pending: Option<FolderModel>,
    watcher: Option<Watcher>,
    watch: WatchStatus,
    refresh: RefreshTimer,
    /// Whether the first listing was compared with the watcher's start yet.
    gap_checked: bool,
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
    /// The window (an `HWND`), for the clipboard and shell dialogs; 0 if unknown.
    hwnd: isize,
    ops: FileOps,
    /// Operations not finished yet, and what they are called in messages.
    running: Vec<(OpId, &'static str)>,
    rename: Option<Rename>,
    cut: Option<CutMarks>,
    /// Items the last operation creates, to select when they show up.
    want: Option<WantSelect>,
    /// A paste that moves cut files, and the clipboard it read them from.
    paste_move: Option<(OpId, u32)>,
    /// Copies and moves (paste, drop): none if its thread could not start,
    /// and then Windows' own copy does them.
    copy_queue: Option<crowbar_fs_engine::CopyQueue>,
    /// The queue's panel is shown.
    queue_open: bool,
    /// Queue jobs not ended at the last look, and what to do when they end.
    queue_watch: Vec<commands::QueueWatch>,
    /// The "Who's using it?" window, when open.
    locks: Option<crate::locks::Locks>,
    /// The batch rename window, while open.
    batch_rename: Option<crate::batch_rename::BatchRename>,
    /// Items being extracted from archives.
    extractions: crate::archives::Extractions,
    /// The last command's error, until the next command.
    message: Option<String>,
    /// A right-click menu to show next frame.
    menu: Option<MenuAsk>,
    /// How long the last menu took to build (F12 overlay).
    menu_build: Option<std::time::Duration>,
    /// The shell extensions were loaded in the background.
    menu_warmed: bool,
    /// The focused row and the list's top-left corner as last drawn (window
    /// points), where a keyboard-opened menu appears.
    focus_rect: Option<egui::Rect>,
    list_origin: Option<egui::Pos2>,
    /// A drag out of the window to start next frame.
    drag: Option<commands::DragAsk>,
    /// A drag just ended: egui must hear the left button's release it took.
    release_left: bool,
    /// The logo in the title row.
    logo: ui::title_bar::Logo,
    /// What the drop target sees of the window, and the drops it sends.
    zone: Arc<std::sync::Mutex<crate::shell::dragdrop::Zone>>,
    drops: crossbeam_channel::Receiver<crate::shell::dragdrop::Dropped>,
    /// Our drop target on the window; revoked when the app goes.
    _drop_target: Option<crate::shell::dragdrop::Registration>,
    searcher: Searcher,
    search_box: SearchBox,
    /// The search shown, or about to be: its text and scope.
    query: Option<(String, Scope)>,
    /// The folder put aside while results are shown, and its selection.
    saved: Option<(FolderModel, Selection)>,
    /// An admin prompt for the helper is open; its outcome arrives here.
    installing: Option<crossbeam_channel::Receiver<std::io::Result<Option<u32>>>>,
    view: View,
    /// Items per row as last drawn (1 in details), for the arrow keys.
    columns: usize,
    /// Ctrl+scroll zoom gathered until it makes one step.
    zoom: f32,
    thumbs: Thumbs,
    icons: Icons,
    /// The preview pane is open (Alt+P), and the large picture it wants.
    preview: bool,
    preview_want: Option<crowbar_thumbs::Request>,
    /// Every thumbnail on screen is drawn (or has none): for the benchmark.
    thumbs_settled: bool,
    /// The open folder's sizes, from the index.
    sizes: crate::sizes::SizesWatch,
    /// The scroll benchmark waits for folder sizes (`--wait-sizes`).
    bench_waits_for_sizes: bool,
    /// Windows' accent colour, followed while the app runs.
    accent: crate::theme::AccentWatch,
    /// Quick access and the drives, for the nav pane.
    places: crate::places::PlacesWatch,
    /// The command bar's open tab.
    tab: ui::command_bar::Tab,
    /// Files changed lately, for the nav pane.
    recent: crate::recent::RecentWatch,
    /// The command palette (Ctrl+P).
    palette: crate::palette::Palette,
    /// Searches kept in the nav pane.
    saved_searches: crate::saved::SavedSearches,
    /// A file to select once its folder (just opened) lists it, and when to
    /// stop waiting.
    select_after: Option<(PathBuf, Vec<std::ffi::OsString>, Instant)>,
    nav_pane: bool,
}

/// Room for the scope toggle and the search box at the toolbar's right end.
const SEARCH_WIDTH: f32 = 330.0;

impl CrowbarApp {
    /// Windows' icons instead of the Material ones (`--windows-icons`).
    pub fn use_windows_icons(&mut self) {
        self.icons.set_material(false);
    }

    pub fn new(
        cc: &eframe::CreationContext<'_>,
        start: PathBuf,
        fonts: crate::Fonts,
        scroll_bench: bool,
        grid: bool,
        wait_sizes: bool,
        mut accent: crate::theme::AccentWatch,
    ) -> std::io::Result<Self> {
        install_fonts(&cc.egui_ctx, fonts);
        crate::theme::apply(&cc.egui_ctx, &accent.first(&cc.egui_ctx));
        // Archives list as folders.
        let lister: Arc<dyn Lister> =
            Arc::new(crowbar_fs_engine::archive::WithArchives(default_lister()));
        let ctx = cc.egui_ctx.clone();
        let sort = SortWorker::spawn(move || ctx.request_repaint())?;
        let folder = open_folder(&cc.egui_ctx, &lister, start.clone(), SortKey::default());
        set_title(&cc.egui_ctx, &folder);
        let (watcher, watch) = start_watch(&cc.egui_ctx, &start);
        let hwnd = window_handle(cc);
        crate::window_icon::use_exe_icon(hwnd);
        ui::title_bar::round_corners(hwnd);
        let ops = commands::spawn_ops(&cc.egui_ctx, hwnd)?;
        let zone = Arc::new(std::sync::Mutex::new(
            crate::shell::dragdrop::Zone::default(),
        ));
        let (drop_sender, drops) = crossbeam_channel::unbounded();
        let (drop_target, message) = match crate::shell::dragdrop::register(
            hwnd,
            Arc::clone(&zone),
            drop_sender,
            cc.egui_ctx.clone(),
        ) {
            Ok(registration) => (Some(registration), None),
            Err(e) => (None, Some(format!("Dropping files here is off: {e}"))),
        };
        let notify = cc.egui_ctx.clone();
        let elevated = crate::search::is_elevated();
        let searcher = Searcher::start(elevated, Arc::clone(&lister), move || {
            notify.request_repaint()
        });
        let thumbs = match &cc.wgpu_render_state {
            Some(state) => {
                let notify = cc.egui_ctx.clone();
                let gpu = crate::thumbs::Gpu::new(state);
                Thumbs::new(Some(Box::new(gpu)), move || {
                    crate::thumbs::start_pool(move || notify.request_repaint())
                })
            }
            None => Thumbs::off(),
        };
        Ok(Self {
            lister,
            folder,
            pending: None,
            watcher,
            watch,
            refresh: RefreshTimer::default(),
            gap_checked: false,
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
            hwnd,
            ops,
            running: Vec::new(),
            rename: None,
            cut: None,
            want: None,
            paste_move: None,
            copy_queue: crowbar_fs_engine::CopyQueue::start({
                let notify = cc.egui_ctx.clone();
                move || notify.request_repaint()
            })
            .ok(),
            queue_open: false,
            queue_watch: Vec::new(),
            locks: None,
            batch_rename: None,
            extractions: crate::archives::Extractions::new(&cc.egui_ctx),
            message,
            menu: None,
            menu_build: None,
            menu_warmed: false,
            focus_rect: None,
            list_origin: None,
            drag: None,
            release_left: false,
            logo: ui::title_bar::Logo::default(),
            zone,
            drops,
            _drop_target: drop_target,
            searcher,
            search_box: SearchBox::default(),
            query: None,
            saved: None,
            installing: None,
            view: if grid {
                View::Grid(grid::LARGE)
            } else {
                View::Details
            },
            columns: 1,
            zoom: 1.0,
            thumbs,
            icons: Icons::new(&cc.egui_ctx),
            preview: false,
            preview_want: None,
            thumbs_settled: true,
            sizes: crate::sizes::SizesWatch::default(),
            bench_waits_for_sizes: wait_sizes,
            accent,
            tab: ui::command_bar::Tab::default(),
            recent: crate::recent::RecentWatch::default(),
            palette: crate::palette::Palette::default(),
            select_after: None,
            nav_pane: true,
            saved_searches: crate::saved::SavedSearches::start({
                let notify = cc.egui_ctx.clone();
                move || notify.request_repaint()
            }),
            places: crate::places::PlacesWatch::start({
                let notify = cc.egui_ctx.clone();
                move || notify.request_repaint()
            }),
        })
    }

    fn run(&mut self, ctx: &egui::Context, command: NavCommand) {
        // Searching: F5 searches again; Back ends the search; anything else
        // ends it and then goes where it was asked to.
        if self.query.is_some() || self.saved.is_some() {
            if command == NavCommand::Refresh {
                return self.refresh_now(ctx);
            }
            let restored = self.end_search(ctx);
            if restored && command == NavCommand::Back {
                return;
            }
        }
        let target = match command {
            NavCommand::Back => self.history.go_back().map(|p| p.to_path_buf()),
            NavCommand::Forward => self.history.go_forward().map(|p| p.to_path_buf()),
            NavCommand::Up => self
                .history
                .parent()
                .filter(|parent| self.history.navigate(parent.clone())),
            NavCommand::Refresh => return self.refresh_now(ctx),
            // Going to the folder you are in refreshes it, like Explorer.
            NavCommand::Go(path) => {
                if !self.history.navigate(path) {
                    return self.refresh_now(ctx);
                }
                Some(self.history.current().to_path_buf())
            }
        };
        if let Some(path) = target {
            self.show_folder(ctx, path);
        }
    }

    /// Replaces the open folder. The old listing and watcher stop when dropped.
    fn show_folder(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.folder = open_folder(ctx, &self.lister, path.clone(), self.folder.sort_key());
        self.pending = None;
        (self.watcher, self.watch) = start_watch(ctx, &path);
        self.refresh = RefreshTimer::default();
        self.gap_checked = false;
        self.selection = Selection::default();
        self.type_ahead.reset();
        self.scroll = Scroll::Top;
        self.reset_commands();
        set_title(ctx, &self.folder);
    }

    /// The search text or scope changed: search (again), or end the search
    /// when the box is blank. The walker waits for a pause in typing; the
    /// index answers each keystroke.
    fn search_changed(&mut self, ctx: &egui::Context, now: Instant) {
        let text = self.search_box.text().trim().to_owned();
        if text.is_empty() {
            self.end_search(ctx);
            return;
        }
        let scope = if self.search_box.all_drives() {
            Scope::AllDrives
        } else {
            Scope::Folder(self.history.current().to_path_buf())
        };
        self.query = Some((text, scope));
        match self.searcher.source() {
            Source::Helper | Source::InProcess => self.refresh.now(now),
            Source::Starting | Source::Walk(_) => self.refresh.changed(now),
        }
        ctx.request_repaint();
    }

    /// The search shown, as it would be saved.
    fn current_search(&self) -> Option<crate::saved::SavedSearch> {
        let (text, scope) = self.query.as_ref()?;
        Some(crate::saved::SavedSearch {
            text: text.clone(),
            scope: scope.clone(),
        })
    }

    /// Keeps the search shown in the nav pane (and shows the pane).
    pub(super) fn save_search(&mut self) {
        if let Some(search) = self.current_search() {
            if self.saved_searches.add(search) {
                self.nav_pane = true;
            }
        }
    }

    /// Opens a saved search: its folder first, for a folder's search.
    fn open_saved(&mut self, ctx: &egui::Context, search: crate::saved::SavedSearch) {
        let all_drives = match search.scope {
            Scope::AllDrives => true,
            Scope::Folder(path) => {
                if self.history.current() != path {
                    self.run(ctx, NavCommand::Go(path));
                }
                false
            }
        };
        self.search_box.set(&search.text, all_drives);
        self.search_changed(ctx, Instant::now());
    }

    /// Starts a search into a new results model.
    fn start_search(&self, ctx: &egui::Context, text: &str, scope: &Scope) -> FolderModel {
        let notify = ctx.clone();
        let run = self
            .searcher
            .search(text, scope, move || notify.request_repaint());
        let mut model = FolderModel::search(run);
        if self.folder.is_results() {
            // Searching again keeps the order the user chose for results.
            model.set_sort_key(self.folder.sort_key());
        }
        model
    }

    /// Ends the search: the folder comes back as it was, then refreshes.
    /// Returns whether results were shown (and the folder came back).
    fn end_search(&mut self, ctx: &egui::Context) -> bool {
        self.query = None;
        self.search_box.clear();
        if self.pending.as_ref().is_some_and(FolderModel::is_results) {
            self.pending = None;
        }
        let Some((folder, selection)) = self.saved.take() else {
            return false;
        };
        self.folder = folder;
        self.selection = selection;
        self.reset_commands();
        self.type_ahead.reset();
        // The folder's own table remembers where it was scrolled.
        self.scroll = Scroll::Keep;
        set_title(ctx, &self.folder);
        self.refresh_now(ctx);
        true
    }

    /// Carries out an offer from the index line.
    fn index_ask(&mut self, ctx: &egui::Context, ask: IndexAsk) {
        self.message = None;
        let result = match ask {
            IndexAsk::Install => self.install_helper(ctx),
            IndexAsk::Restart => restart_as_admin(ctx, self.history.current()),
        };
        if let Err(e) = result {
            self.message = Some(e);
        }
    }

    /// Runs `crowbar-helper install --user <SID>` as administrator, on its
    /// own thread (the prompt and the install take a while).
    fn install_helper(&mut self, ctx: &egui::Context) -> Result<(), String> {
        use crate::shell::elevate;
        use std::ffi::OsStr;
        let sid = current_user_sid().map_err(|e| format!("Cannot install the index: {e}"))?;
        // A missing helper is reported by the shell (no disk access here).
        let exe = elevate::helper_exe().map_err(|e| format!("Cannot find the helper: {e}"))?;
        let (done, outcome) = crossbeam_channel::bounded(1);
        let notify = ctx.clone();
        std::thread::Builder::new()
            .name("crowbar-install-helper".into())
            .spawn(move || {
                let args = [
                    OsStr::new("install"),
                    OsStr::new("--user"),
                    OsStr::new(&sid),
                ];
                let result = elevate::run_as_admin(&exe, &args, true).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        std::io::Error::new(
                            e.kind(),
                            "crowbar-helper.exe is not next to crowbar.exe",
                        )
                    } else {
                        e
                    }
                });
                let _ = done.send(result);
                notify.request_repaint();
            })
            .map_err(|e| format!("Cannot install the index: {e}"))?;
        self.installing = Some(outcome);
        Ok(())
    }

    /// The helper install finished: connect to it.
    fn poll_install(&mut self) {
        let Some(outcome) = &self.installing else {
            return;
        };
        let Ok(result) = outcome.try_recv() else {
            return;
        };
        self.installing = None;
        match result {
            Ok(Some(0) | None) => self.searcher.connect(),
            Ok(Some(code)) => {
                self.message = Some(format!(
                    "Installing the index failed (exit code {code}): see helper.log in C:\\ProgramData\\Crowbar Explorer"
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => self.message = Some(format!("Cannot install the index: {e}")),
        }
    }

    /// F5: re-list the folder now, keeping the selection; restarts a watcher
    /// that had stopped.
    fn refresh_now(&mut self, ctx: &egui::Context) {
        if self.watcher.is_none() {
            (self.watcher, self.watch) = start_watch(ctx, self.folder.path());
        }
        self.gap_checked = true;
        self.refresh.now(Instant::now());
        ctx.request_repaint();
    }

    /// Reads the watcher's events into the refresh timer.
    fn poll_watcher(&mut self, now: Instant) {
        let Some(watcher) = &self.watcher else {
            return;
        };
        let events: Vec<WatchEvent> = watcher.events().try_iter().collect();
        for event in events {
            match event {
                WatchEvent::Started => self.watch = WatchStatus::Watching,
                // While searching, the folder put aside refreshes when it
                // comes back; a change there must not re-run the search.
                WatchEvent::Changed if self.query.is_none() => self.refresh.changed(now),
                WatchEvent::Changed => {}
                WatchEvent::Stopped(e) => {
                    self.watch = WatchStatus::Off(e.to_string());
                    self.watcher = None;
                    // The folder may be gone: a re-list shows what is there.
                    self.refresh.changed(now);
                }
            }
        }
        // The listing and the watcher start together. If the listing ended
        // before the watcher was armed, a change in between was missed.
        if !self.gap_checked {
            let armed = self.watcher.as_ref().and_then(Watcher::armed_at);
            if let (Some(listed), Some(armed)) = (self.folder.listed_at(), armed) {
                self.gap_checked = true;
                if listed < armed {
                    self.refresh.now(now);
                }
            }
        }
    }

    /// The scroll offset that keeps the first visible item where it is when
    /// `new` replaces the shown list, so items added or removed above the
    /// view do not shift it. `None` keeps the offset: at the very top (new
    /// items there should show), or when that item is gone.
    fn anchored_offset(&self, new: &FolderModel) -> Option<f32> {
        let view = self.viewport.filter(|v| v.offset > 0.0 && v.stride > 0.0)?;
        let columns = view.columns.max(1);
        let line = (view.offset / view.stride) as usize;
        let within = view.offset - line as f32 * view.stride;
        let row = line * columns;
        let flat = (row < self.folder.len()).then(|| self.folder.flat(row))?;
        let name = self.folder.flat_name(flat)?;
        let new_line = new.row_of(find_flat(new, name, flat)?) / columns;
        (new_line != line).then_some(new_line as f32 * view.stride + within)
    }

    /// Starts a due refresh, and swaps a settled one in.
    fn step_refresh(&mut self, ctx: &egui::Context, now: Instant) {
        // A new search replaces one still running (dropping it cancels it).
        let busy = self.pending.is_some() && self.query.is_none();
        if self.refresh.take_due(now, busy) {
            self.pending = Some(match &self.query {
                Some((text, scope)) => self.start_search(ctx, text, scope),
                None => {
                    let path = self.folder.path().to_path_buf();
                    open_folder(ctx, &self.lister, path, self.folder.sort_key())
                }
            });
        }
        let ready = |p: &FolderModel| p.is_settled() || p.results_ready();
        if self.pending.as_ref().is_some_and(ready) {
            if let Some(new) = self.pending.take() {
                if new.is_results() && !self.folder.is_results() {
                    // The first results: the folder is put aside.
                    let folder = std::mem::replace(&mut self.folder, new);
                    let selection = std::mem::take(&mut self.selection);
                    self.saved = Some((folder, selection));
                    self.reset_commands();
                    self.type_ahead.reset();
                    self.scroll = Scroll::Top;
                    self.set_search_title(ctx);
                } else {
                    if let Some(offset) = self.anchored_offset(&new) {
                        self.scroll = Scroll::Offset(offset);
                    }
                    self.selection = self.selection.carry_over(&self.folder, &new);
                    self.carry_marks(&new);
                    self.folder = new;
                    self.type_ahead.reset();
                    self.try_select(now);
                }
            }
        }
        // A pending listing wakes the UI itself; otherwise wake for the timer.
        if self.pending.is_none() {
            if let Some(due) = self.refresh.due_in(now) {
                ctx.request_repaint_after(due);
            }
        }
    }

    fn set_search_title(&self, ctx: &egui::Context) {
        let place = match &self.query {
            Some((_, Scope::AllDrives)) => "all drives".to_owned(),
            _ => folder_name(self.history.current()),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "Search results in {place} - Crowbar Explorer"
        )));
    }

    /// Keyboard and mouse shortcuts that work anywhere outside the address field.
    fn shortcut(&mut self, ui: &mut egui::Ui) -> Option<NavCommand> {
        let pressed = |ui: &mut egui::Ui, mods: Modifiers, key: Key| {
            ui.input_mut(|i| i.consume_key(mods, key))
        };
        // The command palette: Ctrl+P (or Ctrl+Shift+P), from anywhere but
        // a rename; again to close it.
        if self.rename.is_none() {
            let palette = pressed(ui, Modifiers::COMMAND | Modifiers::SHIFT, Key::P)
                || pressed(ui, Modifiers::COMMAND, Key::P);
            if palette {
                if self.palette.is_open() {
                    self.palette.close();
                } else {
                    self.palette.open();
                }
                return None;
            }
        }
        if self.palette.is_open() || self.locks.is_some() || self.batch_rename.is_some() {
            return None;
        }
        // Search: Ctrl+F or Ctrl+E, also from inside the search box.
        if !self.address.is_editing() && self.rename.is_none() {
            let find =
                pressed(ui, Modifiers::COMMAND, Key::F) || pressed(ui, Modifiers::COMMAND, Key::E);
            if find {
                self.search_box.focus();
                return None;
            }
            // Ctrl+S keeps the search shown, also from the search box.
            if self.query.is_some() && pressed(ui, Modifiers::COMMAND, Key::S) {
                self.save_search();
                return None;
            }
        }
        if self.typing() {
            return None;
        }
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
        } else if pressed(ui, Modifiers::ALT, Key::P) {
            self.preview = !self.preview;
            None
        } else if pressed(ui, Modifiers::NONE, Key::F12) {
            self.overlay = !self.overlay;
            None
        } else if pressed(ui, Modifiers::NONE, Key::F5) {
            Some(NavCommand::Refresh)
        } else {
            if let Some(view) = view_key(ui) {
                self.set_view(view);
            }
            None
        }
    }

    /// Switches the view, keeping the focused item (or the first one shown)
    /// in sight.
    fn set_view(&mut self, view: View) {
        if view == self.view {
            return;
        }
        let first_shown = self
            .viewport
            .map(|v| (v.offset / v.stride.max(1.0)).ceil() as usize * v.columns.max(1));
        let keep = self
            .selection
            .focus_row(&self.folder)
            .or(first_shown)
            .unwrap_or(0);
        self.view = view;
        // The new layout puts it on another row: measured afresh.
        self.viewport = None;
        self.scroll = if keep == 0 {
            Scroll::Top
        } else {
            Scroll::Anchor(keep)
        };
    }

    /// Ctrl+scroll: one view step per notch.
    fn zoom_keys(&mut self, ui: &egui::Ui) {
        if self.typing() {
            return;
        }
        let delta = ui.input(|i| i.zoom_delta());
        if delta == 1.0 {
            return;
        }
        self.zoom *= delta;
        if self.zoom > 1.05 || self.zoom < 1.0 / 1.05 {
            let zoom_in = self.zoom > 1.0;
            self.zoom = 1.0;
            self.set_view(self.view.zoomed(zoom_in));
        }
    }

    /// Arrows, PgUp/PgDn, Home/End (with Shift and Ctrl), Ctrl+A, Ctrl+Space,
    /// Esc, and type-to-select.
    fn selection_keys(&mut self, ui: &egui::Ui) {
        if self.typing() {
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
                    let across = self.columns.max(1);
                    let grid = matches!(self.view, View::Grid(_));
                    let target = match key {
                        Key::ArrowDown => Some(focus.map_or(0, |r| r + across)),
                        Key::ArrowUp => Some(focus.map_or(0, |r| r.saturating_sub(across))),
                        Key::ArrowRight if grid => Some(focus.map_or(0, |r| r + 1)),
                        Key::ArrowLeft if grid => Some(focus.map_or(0, |r| r.saturating_sub(1))),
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
        let now = Instant::now();
        if let Some(accent) = self.accent.changed() {
            crate::theme::apply(ctx, &accent);
        }
        self.folder.poll();
        self.thumbs.poll();
        self.icons.poll();
        if let Some(pending) = &mut self.pending {
            pending.poll();
        }
        self.show_menu(ctx, now);
        self.drag_out(ctx);
        self.poll_drops();
        self.warm_up_menu();
        self.poll_watcher(now);
        self.poll_ops(now);
        self.poll_queue(ctx, now);
        self.poll_install();
        for result in self.sort.try_results() {
            match (&mut self.pending, &mut self.saved) {
                (Some(pending), _) if pending.id() == result.folder_id => {
                    pending.apply_sort(result)
                }
                (_, Some((saved, _))) if saved.id() == result.folder_id => saved.apply_sort(result),
                _ => self.folder.apply_sort(result),
            }
        }
        for model in std::iter::once(&mut self.folder).chain(self.pending.as_mut()) {
            if let Some(request) = model.take_sort_request(now) {
                self.sort.request(request);
            } else if let Some(due) = model.sort_due_in(now) {
                ctx.request_repaint_after(due);
            }
        }
        self.step_refresh(ctx, now);
        self.sizes.step(&mut self.folder, &self.searcher, ctx, now);
        self.recent.step(&self.searcher, ctx, now);
        self.saved_searches.poll();
        self.select_waiting(now);
        self.bench_step(ctx, previous_frame);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // After a drag out, the release the drag took (where the pointer was
        // last seen; it is no click, the pointer moved since the press).
        if std::mem::take(&mut self.release_left) {
            let pos = ctx.input(|i| i.pointer.latest_pos()).unwrap_or_default();
            raw_input.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
        // Clipboard keys go to a focused text field (address bar, rename).
        if ctx.text_edit_focused() {
            let hwnd = self.hwnd;
            commands::text_field_clipboard(&mut raw_input.events, || {
                crate::shell::clipboard::text(hwnd)
            });
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let mut command = self.shortcut(ui);
        if let Some(c) = self.file_keys(ui) {
            command = Some(c);
        }
        self.selection_keys(ui);
        self.zoom_keys(ui);
        let title = egui::Panel::top("title bar")
            .exact_size(ui::title_bar::HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::NONE.fill(ui.visuals().panel_fill))
            .show(ui, |ui| ui::title_bar::show(ui, &mut self.logo));
        if title.inner {
            self.release_left = true;
        }
        egui::Panel::top("commands").show(ui, |ui| {
            ui.add_space(3.0);
            let state = self.bar_state();
            if let Some(ask) = ui::command_bar::show(ui, &mut self.tab, &state) {
                if let Some(c) = self.command_bar(&ctx, ask) {
                    command = Some(c);
                }
            }
            ui.add_space(3.0);
        });
        egui::Panel::top("address").show(ui, |ui| {
            ui.add_space(4.0);
            let state = NavState {
                can_back: self.history.can_go_back(),
                can_forward: self.history.can_go_forward(),
                can_up: self.history.parent().is_some(),
            };
            let current = self.history.current();
            let place = folder_name(current);
            let mut search = None;
            let search_box = &mut self.search_box;
            let nav = self.address.show(ui, current, &state, SEARCH_WIDTH, |ui| {
                let width = ui.available_width().min(SEARCH_WIDTH);
                search = search_box.show(ui, &place, width);
            });
            if let Some(c) = nav {
                command = Some(c);
            }
            match search {
                Some(SearchAsk::Text(_) | SearchAsk::Scope) => {
                    self.search_changed(&ctx, Instant::now())
                }
                Some(SearchAsk::Clear) => {
                    self.end_search(&ctx);
                }
                Some(SearchAsk::ToResults)
                    if self.selection.count() == 0 && self.folder.len() > 0 =>
                {
                    self.selection.move_to(&self.folder, 0, Mods::default());
                    self.scroll = Scroll::Row(0);
                }
                Some(SearchAsk::ToResults) | None => {}
            }
            ui.add_space(4.0);
        });
        let mut index_ask = None;
        let jobs = self
            .copy_queue
            .as_ref()
            .map(crowbar_fs_engine::CopyQueue::jobs)
            .unwrap_or_default();
        let queue_reminder = (!self.queue_open)
            .then(|| ui::queue::status_text(&jobs))
            .flatten();
        let mut show_queue = false;
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                let message = self.message.as_deref();
                let busy = self.extractions.busy();
                ui::status::show(
                    ui,
                    &self.folder,
                    self.selection.count(),
                    &self.watch,
                    message,
                    busy.as_deref(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(view) = ui::status::view_buttons(ui, self.view) {
                        self.set_view(view);
                    }
                    if ui::status::preview_button(ui, self.preview) {
                        self.preview = !self.preview;
                    }
                    ui.separator();
                    let (source, volumes) = (self.searcher.source(), self.searcher.volumes());
                    let busy = self.installing.is_some();
                    index_ask = ui::status::index(ui, &source, &volumes, busy);
                    if let Some(text) = &queue_reminder {
                        ui.separator();
                        if ui
                            .button(text)
                            .on_hover_text("Show the copy queue")
                            .clicked()
                        {
                            show_queue = true;
                        }
                    }
                });
            });
        });
        if show_queue {
            self.queue_open = true;
        }
        if self.queue_open && !jobs.is_empty() {
            let mut ask = None;
            let verify = self.copy_queue.as_ref().is_some_and(|q| q.verify());
            egui::Panel::bottom("copy queue").show(ui, |ui| {
                ask = ui::queue::show(ui, &jobs, verify);
            });
            if let Some(ask) = ask {
                self.queue_ask(&ctx, ask, &jobs);
            }
        }
        if let Some(ask) = index_ask {
            self.index_ask(&ctx, ask);
        }
        let places = self.places.get();
        let (mut open_saved, mut unsave) = (None, None);
        if self.nav_pane {
            let pane = egui::Frame::side_top_panel(ui.style())
                .fill(crate::theme::content_fill(ui.visuals()))
                .inner_margin(0.0);
            egui::Panel::left("nav")
                .frame(pane)
                .resizable(true)
                .default_size(210.0)
                .min_size(140.0)
                .max_size(420.0)
                .show(ui, |ui| {
                    let shown = ui::nav_pane::Shown {
                        folder: self.history.current(),
                        search: self.query.as_ref(),
                    };
                    let recent = self.recent.items();
                    let saved = self.saved_searches.list();
                    match ui::nav_pane::show(ui, &places, saved, recent, shown, &mut self.icons) {
                        Some(ui::nav_pane::Pick::Saved(i)) => {
                            open_saved = saved.get(i).cloned();
                        }
                        Some(ui::nav_pane::Pick::Unsave(i)) => unsave = Some(i),
                        Some(ui::nav_pane::Pick::Folder(path)) => {
                            command = Some(NavCommand::Go(path));
                        }
                        Some(ui::nav_pane::Pick::File(path)) => {
                            if let Some(c) = self.reveal(&path) {
                                command = Some(c);
                            }
                        }
                        None => {}
                    }
                });
        }
        self.preview_want = None;
        if self.preview {
            egui::Panel::right("preview")
                .resizable(true)
                .default_size(300.0)
                .min_size(200.0)
                .max_size(800.0)
                .show(ui, |ui| {
                    let art = ui::Art {
                        thumbs: &mut self.thumbs,
                        icons: &mut self.icons,
                    };
                    self.preview_want = ui::preview::show(ui, &self.folder, &self.selection, art);
                });
        }
        let content =
            egui::Frame::central_panel(ui.style()).fill(crate::theme::content_fill(ui.visuals()));
        egui::CentralPanel::default().frame(content).show(ui, |ui| {
            // Nothing listed at all: say why in the list area, not just the status bar.
            if let (LoadState::Failed(err), 0) = (self.folder.state(), self.folder.len()) {
                ui.centered_and_justified(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                });
                return;
            }
            let no_results = self.folder.is_results() && self.folder.len() == 0;
            if no_results && *self.folder.state() == LoadState::Done {
                ui.centered_and_justified(|ui| ui.weak("No items match your search."));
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
            let drop_on = self.drop_on();
            let marks = Marks {
                cut: self.cut.as_ref().map(|cut| &cut.items),
                rename: self.rename.as_mut(),
                drop_on,
            };
            let (folder, selection) = (&self.folder, &self.selection);
            let art = ui::Art {
                thumbs: &mut self.thumbs,
                icons: &mut self.icons,
            };
            let out = match self.view {
                View::Details => {
                    ui::table::show(ui, folder, selection, scroll, self.viewport, marks, art)
                }
                View::Grid(edge) => grid::show(
                    ui,
                    folder,
                    selection,
                    scroll,
                    self.viewport,
                    marks,
                    art,
                    edge,
                ),
            };
            self.want_thumbnails(&out);
            self.columns = out.columns;
            if let Some(end) = out.rename_end {
                self.end_rename(end);
            }
            // Explorer: a plain click on empty space clears the selection.
            let plain = ui.input(|i| !i.modifiers.command && !i.modifiers.shift);
            if background.clicked() && out.clicked.is_none() && plain {
                self.selection.clear();
                self.type_ahead.reset();
            }
            let shift = ui.input(|i| i.modifiers.shift);
            if let Some(row) = out.menu_on {
                self.row_menu(&ctx, row, shift);
            } else if background.secondary_clicked()
                && self.rename.is_none()
                && !self.folder.is_results()
            {
                self.background_menu(&ctx, shift);
            }
            self.page_rows = out.page_rows;
            self.viewport = out.viewport;
            self.focus_rect = out.focus_rect;
            self.update_zone(ctx.pixels_per_point(), &out.folder_rows);
            if let Some(row) = out.drag_from {
                self.row_drag(&ctx, row);
            }
            self.list_origin = Some(ui.max_rect().min);
            if let Some((row, mods)) = out.clicked {
                self.selection.click(&self.folder, row, mods);
                self.type_ahead.reset();
            }
            if let Some(column) = out.sort_clicked {
                let key = self.folder.sort_key().clicked(column);
                self.folder.set_sort_key(key);
                if let Some(pending) = &mut self.pending {
                    pending.set_sort_key(key);
                }
                // Send the request from `logic` on the next frame.
                ui.ctx().request_repaint();
            }
            if let Some(c) = out.activated.and_then(|flat| self.activate(flat)) {
                command = Some(c);
            }
        });
        if self.palette.is_open() {
            let entries = self.palette_entries();
            if let Some(entry) = ui::palette::show(&ctx, &mut self.palette, &entries) {
                if let Some(c) = self.run_palette(&ctx, entry.action) {
                    command = Some(c);
                }
            }
        }
        if let Some(locks) = &mut self.locks {
            let now = Instant::now();
            locks.poll(now);
            if let Some(ask) = ui::locks::show(&ctx, locks) {
                if !locks.ask(ask, now) {
                    self.locks = None;
                }
            }
        }
        for finished in self.extractions.poll() {
            if let Some(c) = self.extracted(finished) {
                command = Some(c);
            }
        }
        let mut renamed = Vec::new();
        if let Some(batch) = &mut self.batch_rename {
            batch.update();
            renamed = batch.take_landed();
            if let Some(ask) = ui::batch_rename::show(&ctx, batch) {
                if !batch.ask(ask) {
                    self.batch_rename = None;
                }
            }
        }
        if !renamed.is_empty() {
            self.select_landed(&renamed);
        }
        if let Some(command) = command {
            self.run(&ctx, command);
        }
        if let Some(i) = unsave {
            self.saved_searches.remove(i);
        }
        if let Some(search) = open_saved {
            self.open_saved(&ctx, search);
        }
        if self.overlay {
            self.show_overlay(&ctx);
        }
        if ui::title_bar::resize_edges(&ctx) {
            self.release_left = true;
        }
        self.last_app_ms = self.times.end().map(|d| d.as_secs_f32() * 1e3);
    }
}

impl CrowbarApp {
    /// Asks for the visible thumbnails (tiles, or the small ones in details
    /// rows), then the next page's.
    fn want_thumbnails(&mut self, out: &ui::table::TableOutput) {
        // Inside an archive nothing is read for pictures.
        if !self.thumbs.is_on() || self.in_archive() {
            self.thumbs.want(std::iter::empty());
            self.thumbs_settled = true;
            return;
        }
        let visible = out.visible.clone();
        let on_screen = visible.len();
        let ahead = visible.end..(visible.end + visible.len()).min(self.folder.len());
        let folder = &self.folder;
        let wanted: Vec<_> = self
            .preview_want
            .clone()
            .into_iter()
            .chain(
                visible
                    .chain(ahead)
                    .filter_map(|row| folder.row(row))
                    .filter_map(|(_, entry)| grid::request(folder, entry, out.thumb_edge)),
            )
            .collect();
        // Folders take no request: count the visible files only.
        let files = visible_files(folder, out.visible.clone());
        let skip = usize::from(self.preview_want.is_some());
        self.thumbs_settled =
            on_screen > 0 && self.thumbs.settled(wanted.iter().skip(skip).take(files));
        self.thumbs.want(wanted);
    }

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
        // In the grid, also the first screen of thumbnails.
        // With --wait-sizes, also the folder sizes (bars in the Size column).
        let sized = !self.bench_waits_for_sizes || self.folder.totals().is_some();
        let ready = listed
            && self.folder.fully_sorted()
            && self.viewport.is_some()
            && self.thumbs_settled
            && sized;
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
                let (count, bytes) = self.thumbs.usage();
                println!(
                    "memory: thumbnails on the GPU {count}, {:.1} MB; {}",
                    bytes as f64 / (1 << 20) as f64,
                    bench.memory()
                );
                match (self.folder.totals(), self.sizes.took()) {
                    (Some(t), Some(took)) => println!(
                        "folder sizes: {} in all, answered in {:.1} ms ({:?})",
                        crate::format::total(t.total),
                        took.as_secs_f64() * 1e3,
                        self.searcher.source()
                    ),
                    _ => println!("folder sizes: none ({:?})", self.searcher.source()),
                }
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
                    let (count, bytes) = self.thumbs.usage();
                    ui.label(format!(
                        "thumbs {count} on the GPU, {:.1} MB",
                        bytes as f64 / (1 << 20) as f64
                    ));
                    if let Some(build) = self.menu_build {
                        ui.label(format!(
                            "menu   built in {:.1} ms",
                            build.as_secs_f64() * 1e3
                        ));
                    }
                });
            });
    }
}

/// Explorer's view keys, Ctrl+Shift+1/2/3/6: extra large, large and medium
/// icons, details. Matched by the key's place: with Shift held, the key
/// itself reads "!" or "@" (and something else on other layouts).
fn view_key(ui: &egui::Ui) -> Option<View> {
    ui.input_mut(|i| {
        let mut found = None;
        i.events.retain(|e| match e {
            egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } if modifiers.command && modifiers.shift && !modifiers.alt => {
                let view = match physical_key.unwrap_or(*key) {
                    Key::Num1 => View::Grid(grid::EXTRA_LARGE),
                    Key::Num2 => View::Grid(grid::LARGE),
                    Key::Num3 => View::Grid(grid::MEDIUM),
                    Key::Num6 => View::Details,
                    _ => return true,
                };
                found = Some(view);
                false
            }
            _ => true,
        });
        found
    })
}

/// How many of the items in `rows` are files (they get thumbnails).
fn visible_files(folder: &FolderModel, rows: std::ops::Range<usize>) -> usize {
    rows.filter_map(|row| folder.row(row))
        .filter(|(_, entry)| !entry.is_dir)
        .count()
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

/// Starts watching `path`; a watcher that cannot even start is reported as off.
fn start_watch(ctx: &egui::Context, path: &std::path::Path) -> (Option<Watcher>, WatchStatus) {
    if crowbar_fs_engine::archive::is_inside(path) {
        return (None, WatchStatus::Archive);
    }
    let ctx = ctx.clone();
    match watch_folder(path.to_path_buf(), move || ctx.request_repaint()) {
        Ok(watcher) => (Some(watcher), WatchStatus::Starting),
        Err(e) => (None, WatchStatus::Off(e.to_string())),
    }
}

/// Our window's `HWND`, or 0 if it cannot be had (the clipboard then works
/// without an owner and shell dialogs are not parented).
#[cfg(windows)]
fn window_handle(cc: &eframe::CreationContext<'_>) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
        _ => 0,
    }
}

#[cfg(not(windows))]
fn window_handle(_cc: &eframe::CreationContext<'_>) -> isize {
    0
}

/// A folder's name for display: the last component, or the whole path for a
/// drive root.
pub(crate) fn folder_name(path: &std::path::Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Relaunches Crowbar in `folder` as administrator (it then indexes in
/// process) and closes this window once the new one is starting.
fn restart_as_admin(ctx: &egui::Context, folder: &std::path::Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("Cannot restart: {e}"))?;
    match crate::shell::elevate::run_as_admin(&exe, &[folder.as_os_str()], false) {
        Ok(_) => {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(()),
        Err(e) => Err(format!("Cannot restart as administrator: {e}")),
    }
}

#[cfg(windows)]
fn current_user_sid() -> std::io::Result<String> {
    crowbar_index::pipe::current_user_sid()
}

#[cfg(not(windows))]
fn current_user_sid() -> std::io::Result<String> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the index helper needs Windows",
    ))
}

fn set_title(ctx: &egui::Context, folder: &FolderModel) {
    let name = folder_name(folder.path());
    ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
        "{name} - Crowbar Explorer"
    )));
}

/// Segoe UI first when available; egui's own fonts and the system fallback
/// (CJK, Arabic, ...) still cover what it lacks.
fn install_fonts(ctx: &egui::Context, loaded: crate::Fonts) {
    let mut fonts = FontDefinitions::default();
    if let Some(bytes) = loaded.ui {
        fonts
            .font_data
            .insert("Segoe UI".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "Segoe UI".into());
    }
    if let Some(bytes) = loaded.icons {
        let name = ui::command_bar::ICON_FAMILY;
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .insert(FontFamily::Name(name.into()), vec![name.into()]);
        ui::command_bar::icons_installed();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_steps_through_tile_sizes_and_details() {
        assert_eq!(View::Details.zoomed(true), View::Grid(48.0));
        assert_eq!(View::Details.zoomed(false), View::Details);
        assert_eq!(View::Grid(48.0).zoomed(true), View::Grid(64.0));
        assert_eq!(View::Grid(48.0).zoomed(false), View::Details);
        assert_eq!(View::Grid(96.0).zoomed(false), View::Grid(80.0));
        assert_eq!(View::Grid(256.0).zoomed(true), View::Grid(256.0));
        // A size between steps goes to the next one.
        assert_eq!(View::Grid(100.0).zoomed(true), View::Grid(128.0));
    }
}
