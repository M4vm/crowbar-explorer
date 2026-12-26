//! The eframe application: owns the tabs and their panes (see [`pane`]),
//! and draws the window. Below, "the open folder" is the focused pane's.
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
pub(crate) use commands::bin_of;
mod disk_map;
#[cfg(target_os = "linux")]
mod drag;
mod palette;
mod pane;
#[cfg(all(test, not(windows)))]
mod pane_tests;
mod quick_filter;

use pane::Pane;

use crate::batch_rename::BatchNote;
use crate::folder::{FolderModel, LoadState};
use crate::icons::Icons;
use crate::perf::{BenchStep, FrameTimes, ScrollBench, Summary};
use crate::refresh::RefreshTimer;
use crate::search::{Scope, Searcher};
use crate::selection::{find_flat, Mods, Rows, Selection};
use crate::sort::{SortKey, SortWorker};
use crate::thumbs::Thumbs;
use crate::ui;
use crate::ui::address::{NavCommand, NavState};
use crate::ui::grid;
use crate::ui::search_box::SearchAsk;
use crate::ui::status::IndexAsk;
use crate::ui::table::{Marks, Scroll};
use crate::undo::Action;
use commands::MenuAsk;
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
    /// The largest files and folders below, as a map.
    Map,
}

impl View {
    /// One Ctrl+scroll step: bigger tiles for `zoom_in`, else smaller; the
    /// smallest tiles go back to details, and details zooms into tiles.
    pub fn zoomed(self, zoom_in: bool) -> View {
        let edges = grid::EDGES;
        match (self, zoom_in) {
            (View::Map, _) => View::Map,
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
    sort: SortWorker,
    times: FrameTimes,
    /// Our own logic + ui time for the last frame, in ms.
    last_app_ms: Option<f32>,
    /// F12 frame-time overlay.
    overlay: bool,
    /// The graphics card, by name, or the processor (F12).
    drawn_by: Option<String>,
    /// `--scroll-bench`: scroll the folder, print frame times, quit.
    bench: Option<ScrollBench>,
    /// The window (an `HWND`), for the clipboard and shell dialogs; 0 if unknown.
    hwnd: isize,
    ops: FileOps,
    /// Operations not finished yet.
    running: Vec<commands::Running>,
    /// What Ctrl+Z and Ctrl+Y take back and do again, across every tab.
    history: crate::undo::History,
    /// A paste that moves cut files, and the clipboard it read them from.
    paste_move: Option<(OpId, u32)>,
    /// Deletes asked for on a map, to take off it once done.
    map_deletes: Vec<(OpId, PathBuf)>,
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
    /// A note that something worked, for a few seconds.
    notice: Option<ui::status::Notice>,
    /// New versions: what GitHub said, and the check under way.
    updates: crate::updates::Updates,
    /// "Open folders in Crowbar": read from and written to the registry.
    pub(crate) explorer_switch: crate::explorer_switch::ExplorerSwitch,
    /// Why another window could not be opened, from the threads that tried.
    window_trouble: (
        crossbeam_channel::Sender<String>,
        crossbeam_channel::Receiver<String>,
    ),
    /// Root windows opened from this one, or waiting for the password.
    #[cfg(target_os = "linux")]
    root_windows: Vec<crate::shell::elevate::root::Window>,
    /// A right-click menu to show next frame.
    menu: Option<MenuAsk>,
    /// The app's own right-click menu, open where the system has none.
    app_menu: Option<ui::context_menu::Menu>,
    /// The programs in the app menu's "Open with", in its order.
    menu_apps: Vec<crowbar_fs_engine::apps::App>,
    /// Those programs, still being looked up.
    apps_found: Option<crossbeam_channel::Receiver<Vec<crowbar_fs_engine::apps::App>>>,
    /// The template files that menu offers, and the look for them.
    menu_templates: Vec<PathBuf>,
    templates_found: Option<crossbeam_channel::Receiver<Vec<PathBuf>>>,
    /// A paste waiting for the clipboard to be read (Linux), the folder it
    /// goes into, and the pane it was asked for in.
    paste_wait: Option<(
        crossbeam_channel::Receiver<Option<crate::shell::clipboard::Files>>,
        PathBuf,
        u64,
    )>,
    /// The Properties window (Linux: the system has none).
    #[cfg(target_os = "linux")]
    properties: Option<crate::properties::Properties>,
    /// Asked before deleting from the trash for good.
    trash_question: Option<ui::trash::Question>,
    /// Programs and scripts being opened: each is asked about, one by one.
    launches: std::collections::VecDeque<ui::launch::Question>,
    /// How long the last menu took to build (F12 overlay).
    menu_build: Option<std::time::Duration>,
    /// The shell extensions were loaded in the background.
    menu_warmed: bool,
    /// A drag out of the window to start next frame.
    drag: Option<commands::DragAsk>,
    /// The files being dragged (Linux, where a drag spans many frames).
    #[cfg(target_os = "linux")]
    carry: Option<drag::Carry>,
    /// Drags to and from other programs (Linux).
    #[cfg(target_os = "linux")]
    desktop: crate::shell::dragdrop::linux::Desktop,
    /// The desktop's leave this was started with, until the window is there.
    #[cfg(target_os = "linux")]
    leave: Option<std::ffi::OsString>,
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
    /// The index of this computer's disks is on (Linux).
    search_index: bool,
    /// An admin prompt for the helper is open; its outcome arrives here.
    installing: Option<crossbeam_channel::Receiver<std::io::Result<Option<u32>>>>,
    thumbs: Thumbs,
    icons: Icons,
    /// The preview pane is open (Alt+P), and the large picture it wants.
    preview: bool,
    preview_want: Option<crowbar_thumbs::Request>,
    /// The preview pane's text, read off the UI thread.
    text_preview: crate::text_preview::TextPreview,
    /// Every thumbnail on screen is drawn (or has none): for the benchmark.
    thumbs_settled: bool,
    /// The scroll benchmark waits for folder sizes (`--wait-sizes`).
    bench_waits_for_sizes: bool,
    /// Where the window was in the last run.
    window_was: Option<crate::shell::placement::Placement>,
    /// Windows' accent colour, followed while the app runs.
    accent: crate::theme::AccentWatch,
    /// Windows' accent is followed; otherwise Crowbar's signal orange.
    windows_accent: bool,
    /// Quick access and the drives, for the nav pane.
    places: crate::places::PlacesWatch,
    /// Whether Windows' menus and dialogs were last set dark (none: not yet).
    menus_dark: Option<bool>,
    /// The window had the focus last frame: coming back to it reads Quick
    /// access again (something may have been pinned in Explorer).
    was_focused: bool,
    /// The tabs, kept for the next run as they change (only in a window
    /// started without a folder: see `keep_tabs`).
    session: crate::session::SessionSaver,
    /// Folders other Crowbars were started on (one_window.rs), and whether
    /// they come here as tabs.
    listener: Option<crate::one_window::Listener>,
    one_window: bool,
    /// The settings, kept for the next run as they change.
    settings: crate::settings::SettingsSaver,
    /// The nav and preview panes' widths, as last drawn.
    nav_width: f32,
    preview_width: f32,
    /// The command bar's open tab.

    /// Files changed lately, for the nav pane.
    recent: crate::recent::RecentWatch,
    /// The command palette (Ctrl+P).
    palette: crate::palette::Palette,
    /// Searches kept in the nav pane.
    saved_searches: crate::saved::SavedSearches,
    nav_pane: bool,
    /// The focused pane of the active tab (the others wait in `tabs`).
    pane: Pane,
    tabs: Vec<pane::Tab>,
    /// The tab shown.
    active: usize,
    /// The window title last set.
    title: String,
    /// Thumbnails asked for by the panes drawn this frame, asked at its end.
    wanted: Vec<crowbar_thumbs::Request>,
}

/// Room for the scope toggle and the search box at the toolbar's right end.
const SEARCH_WIDTH: f32 = 330.0;

impl CrowbarApp {
    /// Windows' icons instead of the Material ones (`--windows-icons`).
    pub fn use_windows_icons(&mut self) {
        self.icons.set_material(false);
    }

    /// The settings as they are now.
    fn settings_state(&self, ctx: &egui::Context) -> crate::settings::Settings {
        crate::settings::Settings {
            theme: crate::settings::Theme::of(ctx.options(|o| o.theme_preference)),
            windows_accent: self.windows_accent,
            material_icons: self.icons.material_on(),
            verify_copies: self.copy_queue.as_ref().is_some_and(|q| q.verify()),
            nav_pane: self.nav_pane,
            preview_pane: self.preview,
            nav_width: self.nav_width,
            preview_width: self.preview_width,
            window: crate::shell::placement::now(
                self.hwnd,
                ctx,
                self.settings.last().map_or(self.window_was, |s| s.window),
            ),
            updates: self.updates.enabled,
            updates_checked: self.updates.checked,
            updates_latest: self.updates.latest,
            updates_dismissed: self.updates.dismissed,
            search_index: self.search_index,
            one_window: self.one_window,
        }
    }

    /// The settings kept from the last run.
    pub fn apply_settings(&mut self, ctx: &egui::Context, s: &crate::settings::Settings) {
        ctx.set_theme(s.theme.preference());
        self.set_windows_accent(ctx, s.windows_accent);
        self.icons.set_material(s.material_icons);
        if let Some(queue) = &self.copy_queue {
            queue.set_verify(s.verify_copies);
        }
        self.nav_pane = s.nav_pane;
        self.preview = s.preview_pane;
        self.nav_width = s.nav_width;
        self.preview_width = s.preview_width;
        self.updates.enabled = s.updates;
        self.updates.checked = s.updates_checked;
        self.updates.latest = s.updates_latest;
        self.updates.dismissed = s.updates_dismissed;
        self.window_was = s.window;
        self.search_index = s.search_index;
        self.one_window = s.one_window;
        // The window is still hidden: placed now, it opens where it was.
        if let Some(window) = &s.window {
            crate::shell::placement::set(self.hwnd, ctx, window);
            if window.maximized {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            }
        }
    }

    /// Follows Windows' accent colour, or uses Crowbar's signal orange.
    pub fn set_windows_accent(&mut self, ctx: &egui::Context, on: bool) {
        self.windows_accent = on;
        let accent = if on {
            self.accent.current()
        } else {
            crate::theme::Accent::signal()
        };
        crate::theme::apply(ctx, &accent);
    }

    /// Asks GitHub for a newer version, if checking is on and a day passed.
    pub fn check_updates(&mut self, ctx: &egui::Context) {
        self.updates.start_if_due(ctx);
    }

    /// Starts the index of this computer's disks, unless it was turned off
    /// (Linux; Windows' helper needs no asking).
    #[cfg(target_os = "linux")]
    pub fn start_index(&mut self) {
        self.searcher.set_index(self.search_index);
    }

    /// Turns that index on or off, from now on.
    #[cfg(target_os = "linux")]
    fn set_search_index(&mut self, on: bool) {
        self.search_index = on;
        self.searcher.set_index(on);
        self.notice = Some(ui::status::Notice::new(
            if on {
                "The search index is on: the disks are being read"
            } else {
                "The search index is off, and what it kept is deleted"
            },
            Instant::now(),
        ));
    }

    /// Whether folders open in Crowbar: read on a thread, for the View
    /// menu's switch.
    pub fn read_explorer_switch(&mut self, ctx: &egui::Context) {
        self.explorer_switch.read(ctx);
    }

    /// From now on the settings are kept for the next run, as they change.
    pub fn keep_settings(&mut self, ctx: &egui::Context) {
        self.settings = crate::settings::SettingsSaver::start(crate::settings::default_file());
        // Written only once something changes.
        self.settings.known(self.settings_state(ctx));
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
        accent.attach(&cc.egui_ctx);
        crate::theme::apply(&cc.egui_ctx, &crate::theme::Accent::signal());
        // Clipboard checks run in the background and wake the window.
        #[cfg(not(windows))]
        crate::shell::clipboard::set_repaint(&cc.egui_ctx);
        // Archives list as folders.
        let lister: Arc<dyn Lister> =
            Arc::new(crowbar_fs_engine::archive::WithArchives(disk_lister()));
        let ctx = cc.egui_ctx.clone();
        let sort = SortWorker::spawn(move || ctx.request_repaint())?;
        let view = if grid {
            View::Grid(grid::LARGE)
        } else {
            View::Details
        };
        let pane = pane::Pane::new(&cc.egui_ctx, &lister, start, SortKey::default(), view);
        let hwnd = window_handle(cc);
        crate::window_icon::use_exe_icon(hwnd);
        ui::title_bar::round_corners(hwnd);
        let ops = commands::spawn_ops(&cc.egui_ctx, hwnd)?;
        let zone = Arc::new(std::sync::Mutex::new(
            crate::shell::dragdrop::Zone::default(),
        ));
        let (drop_sender, drops) = crossbeam_channel::unbounded();
        #[cfg(target_os = "linux")]
        let desktop = crate::shell::dragdrop::linux::Desktop::start(cc, &zone, &drop_sender);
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
                let bc7 = gpu.takes_bc7();
                Thumbs::new(Some(Box::new(gpu)), move || {
                    crate::thumbs::start_pool(bc7, move || notify.request_repaint())
                })
            }
            None => Thumbs::off(),
        };
        Ok(Self {
            pane,
            tabs: vec![pane::Tab {
                panes: vec![None],
                focus: 0,
            }],
            active: 0,
            title: String::new(),
            wanted: Vec::new(),
            lister,
            sort,
            times: FrameTimes::new(),
            last_app_ms: None,
            overlay: false,
            drawn_by: cc.wgpu_render_state.as_ref().map(drawn_by),
            bench: scroll_bench.then(ScrollBench::new),
            hwnd,
            ops,
            running: Vec::new(),
            history: crate::undo::History::default(),
            paste_move: None,
            map_deletes: Vec::new(),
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
            notice: None,
            updates: crate::updates::Updates::new(),
            explorer_switch: crate::explorer_switch::ExplorerSwitch::new(),
            window_trouble: crossbeam_channel::unbounded(),
            #[cfg(target_os = "linux")]
            root_windows: Vec::new(),
            menu: None,
            app_menu: None,
            menu_apps: Vec::new(),
            apps_found: None,
            menu_templates: Vec::new(),
            templates_found: None,
            paste_wait: None,
            #[cfg(target_os = "linux")]
            properties: None,
            trash_question: None,
            launches: Default::default(),
            menu_build: None,
            menu_warmed: false,
            drag: None,
            #[cfg(target_os = "linux")]
            carry: None,
            #[cfg(target_os = "linux")]
            desktop,
            #[cfg(target_os = "linux")]
            leave: None,
            release_left: false,
            logo: ui::title_bar::Logo::default(),
            zone,
            drops,
            _drop_target: drop_target,
            searcher,
            search_index: true,
            installing: None,
            thumbs,
            icons: Icons::new(&cc.egui_ctx),
            preview: true,
            preview_want: None,
            text_preview: {
                let notify = cc.egui_ctx.clone();
                crate::text_preview::TextPreview::new(move || notify.request_repaint())
            },
            thumbs_settled: true,
            bench_waits_for_sizes: wait_sizes,
            window_was: None,
            accent,
            windows_accent: false,
            recent: crate::recent::RecentWatch::default(),
            palette: crate::palette::Palette::default(),
            nav_pane: true,
            saved_searches: {
                let notify = cc.egui_ctx.clone();
                let notify = move || notify.request_repaint();
                match cfg!(test) {
                    true => crate::saved::SavedSearches::with_file(None, notify),
                    false => crate::saved::SavedSearches::start(notify),
                }
            },
            session: crate::session::SessionSaver::start(None),
            listener: None,
            one_window: true,
            settings: crate::settings::SettingsSaver::start(None),
            nav_width: crate::settings::NAV_WIDTH,
            preview_width: crate::settings::PREVIEW_WIDTH,
            menus_dark: None,
            was_focused: true,
            places: match cfg!(test) {
                true => crate::places::PlacesWatch::none(),
                false => crate::places::PlacesWatch::start({
                    let notify = cc.egui_ctx.clone();
                    move || notify.request_repaint()
                }),
            },
        })
    }

    fn run(&mut self, ctx: &egui::Context, command: NavCommand) {
        // Searching: F5 searches again; Back ends the search; anything else
        // ends it and then goes where it was asked to.
        if self.pane.query.is_some() || self.pane.saved.is_some() {
            if command == NavCommand::Refresh {
                return self.refresh_now(ctx);
            }
            let restored = self.end_search(ctx);
            if restored && command == NavCommand::Back {
                return;
            }
        }
        let target = match command {
            NavCommand::Back => self.pane.history.go_back().map(|p| p.to_path_buf()),
            NavCommand::Forward => self.pane.history.go_forward().map(|p| p.to_path_buf()),
            NavCommand::Up => self
                .pane
                .history
                .parent()
                .filter(|parent| self.pane.history.navigate(parent.clone())),
            NavCommand::Refresh => return self.refresh_now(ctx),
            // Going to the folder you are in refreshes it, like Explorer.
            NavCommand::Go(path) => {
                if !self.pane.history.navigate(path) {
                    return self.refresh_now(ctx);
                }
                Some(self.pane.history.current().to_path_buf())
            }
        };
        if let Some(path) = target {
            self.show_folder(ctx, path);
        }
    }

    /// Replaces the open folder. The old listing and watcher stop when dropped.
    fn show_folder(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.pane.folder =
            open_folder(ctx, &self.lister, path.clone(), self.pane.folder.sort_key());
        self.pane.pending = None;
        (self.pane.watcher, self.pane.watch) = start_watch(ctx, &path);
        self.pane.refresh = RefreshTimer::default();
        self.pane.gap_checked = false;
        self.pane.selection = Selection::default();
        self.pane.type_ahead.reset();
        self.pane.scroll = Scroll::Top;
        self.pane.suggest.close();
        self.pane.filter.close();
        self.reset_commands();
    }

    /// The search text or scope changed: search (again), or end the search
    /// when the box is blank. The walker waits for a pause in typing; the
    /// index answers each keystroke.
    fn search_changed(&mut self, ctx: &egui::Context, now: Instant) {
        let text = self.pane.search_box.text().trim().to_owned();
        if text.is_empty() {
            self.end_search(ctx);
            return;
        }
        // Only a filter still being typed ("size:"): the folder stays, and
        // so does the text.
        if crate::search::parse(&text).is_blank() {
            let typed = self.pane.search_box.text().to_owned();
            let all_drives = self.pane.search_box.all_drives();
            self.end_search(ctx);
            self.pane.search_box.set(&typed, all_drives);
            return;
        }
        let scope = if self.pane.search_box.all_drives() {
            Scope::AllDrives
        } else {
            Scope::Folder(self.pane.history.current().to_path_buf())
        };
        self.pane.query = Some((text, scope));
        if self.searcher.is_instant() {
            self.pane.refresh.now(now);
        } else {
            self.pane.refresh.changed_by_user(now);
        }
        ctx.request_repaint();
    }

    /// The search shown, as it would be saved.
    fn current_search(&self) -> Option<crate::saved::SavedSearch> {
        let (text, scope) = self.pane.query.as_ref()?;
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
                if self.pane.history.current() != path {
                    self.run(ctx, NavCommand::Go(path));
                }
                false
            }
        };
        self.pane.search_box.set(&search.text, all_drives);
        self.search_changed(ctx, Instant::now());
    }

    /// Starts a search into a new results model.
    fn start_search(&self, ctx: &egui::Context, text: &str, scope: &Scope) -> FolderModel {
        let notify = ctx.clone();
        let run = self
            .searcher
            .search(text, scope, move || notify.request_repaint());
        let mut model = FolderModel::search(run);
        if self.pane.folder.is_results() {
            // Searching again keeps the order the user chose for results.
            model.set_sort_key(self.pane.folder.sort_key());
        }
        model
    }

    /// Ends the search: the folder comes back as it was, then refreshes.
    /// Returns whether results were shown (and the folder came back).
    fn end_search(&mut self, ctx: &egui::Context) -> bool {
        let searched = self.pane.query.take().is_some();
        self.pane.search_box.clear();
        if self
            .pane
            .pending
            .as_ref()
            .is_some_and(FolderModel::is_results)
        {
            self.pane.pending = None;
        }
        let Some((folder, selection)) = self.pane.saved.take() else {
            if searched {
                // Changes were let go by while the search was on its way.
                self.pane.refresh.changed(Instant::now());
            }
            return false;
        };
        self.pane.folder = folder;
        self.pane.filter.close(); // it was over the results
        self.pane.selection = selection;
        self.reset_commands();
        self.pane.type_ahead.reset();
        // The folder's own table remembers where it was scrolled.
        self.pane.scroll = Scroll::Keep;
        self.refresh_now(ctx);
        true
    }

    /// Carries out an offer from the index line.
    fn index_ask(&mut self, ctx: &egui::Context, ask: IndexAsk) {
        self.message = None;
        let result = match ask {
            IndexAsk::Install => self.install_helper(ctx),
            IndexAsk::Restart => restart_as_admin(ctx, self.pane.history.current()),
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

    /// Opens the folder shown in a window of its own as root.
    #[cfg(target_os = "linux")]
    fn open_as_root(&mut self, ctx: &egui::Context) {
        self.message = None;
        let notify = ctx.clone();
        let folder = self.pane.folder.path().to_path_buf();
        match crate::shell::elevate::root::Window::open(folder, move || notify.request_repaint()) {
            Ok(window) => self.root_windows.push(window),
            Err(e) => self.message = Some(format!("Cannot open as root: {e}")),
        }
    }

    /// Root windows that closed, or never opened.
    #[cfg(target_os = "linux")]
    fn poll_root_windows(&mut self) {
        let mut said = None;
        self.root_windows.retain(|window| match window.poll() {
            Some(end) => {
                said = end.or(said.take());
                false
            }
            None => true,
        });
        if said.is_some() {
            self.message = said;
        }
    }

    /// F5: re-list the folder now, keeping the selection; restarts a watcher
    /// that had stopped.
    fn refresh_now(&mut self, ctx: &egui::Context) {
        self.thumbs.retry();
        if self.pane.watcher.is_none() {
            (self.pane.watcher, self.pane.watch) = start_watch(ctx, self.pane.folder.path());
        }
        self.pane.gap_checked = true;
        if self.on_map() {
            self.pane.map.again(Instant::now());
        }
        // A folder that could not be listed at all is listed again in
        // place, so the wait shows (a refresh would list it out of sight).
        let failed = matches!(self.pane.folder.state(), LoadState::Failed(_));
        if failed && self.pane.folder.count() == 0 && self.pane.query.is_none() {
            if let Some(watcher) = &self.pane.watcher {
                watcher.rearm();
            }
            let path = self.pane.folder.path().to_path_buf();
            self.pane.folder = open_folder(ctx, &self.lister, path, self.pane.folder.sort_key());
            self.pane.pending = None;
            self.pane.folder.set_narrow(self.pane.filter.text());
        } else {
            self.pane.refresh.now(Instant::now());
        }
        ctx.request_repaint();
    }

    /// Reads the watcher's events into the refresh timer.
    fn poll_watcher(&mut self, now: Instant) {
        let Some(watcher) = &self.pane.watcher else {
            return;
        };
        let events: Vec<WatchEvent> = watcher.events().try_iter().collect();
        for event in events {
            match event {
                WatchEvent::Started => self.pane.watch = WatchStatus::Watching,
                // While searching, the folder put aside refreshes when it
                // comes back; a change there must not re-run the search.
                WatchEvent::Changed(at) if self.pane.query.is_none() => {
                    self.pane.refresh.changed(at)
                }
                WatchEvent::Changed(_) => {}
                WatchEvent::Stopped(e) => {
                    self.pane.watch = WatchStatus::Off(e.to_string());
                    self.pane.watcher = None;
                    // The folder may be gone: a re-list shows what is there.
                    self.pane.refresh.changed_by_user(now);
                }
            }
        }
        // The listing and the watcher start together. If the listing ended
        // before the watcher was armed, a change in between was missed.
        if !self.pane.gap_checked {
            let armed = self.pane.watcher.as_ref().and_then(Watcher::armed_at);
            if let (Some(listed), Some(armed)) = (self.pane.folder.listed_at(), armed) {
                self.pane.gap_checked = true;
                if listed < armed {
                    self.pane.refresh.now(now);
                }
            }
        }
    }

    /// The scroll offset that keeps the first visible item where it is when
    /// `new` replaces the shown list, so items added or removed above the
    /// view do not shift it. `None` keeps the offset: at the very top (new
    /// items there should show), or when that item is gone.
    fn anchored_offset(&self, new: &FolderModel) -> Option<f64> {
        let view = self
            .pane
            .viewport
            .filter(|v| v.offset > 0.0 && v.stride > 0.0)?;
        let columns = view.columns.max(1);
        let stride = f64::from(view.stride);
        let line = (view.offset / stride) as usize;
        let within = view.offset - line as f64 * stride;
        let row = line * columns;
        let flat = (row < self.pane.folder.len()).then(|| self.pane.folder.flat(row))?;
        let name = self.pane.folder.flat_name(flat)?;
        let new_line = new.row_of(find_flat(new, name, flat)?) / columns;
        (new_line != line).then_some(new_line as f64 * stride + within)
    }

    /// Notes whether the pane swapped in is on screen. A hidden one that
    /// changed is refreshed when it is shown again (a search in it goes on).
    fn show_pane(&mut self, shown: bool, now: Instant) {
        let shown = shown || self.pane.query.is_some();
        if self.pane.refresh.set_shown(shown, now) {
            self.wait_again(now);
        }
    }

    /// After another tab was shown: its panes that changed while hidden
    /// refresh from this frame on.
    pub(super) fn catch_up(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let (tab, focus) = (self.active, self.tab().focus);
        for slot in 0..self.tab().panes.len() {
            self.focus_on(tab, slot);
            self.show_pane(true, now);
            self.step_refresh(ctx, now);
        }
        self.focus_on(tab, focus);
    }

    /// Starts a due refresh, and swaps a settled one in.
    fn step_refresh(&mut self, ctx: &egui::Context, now: Instant) {
        // A new search replaces one still running (dropping it cancels it).
        let busy = self.pane.pending.is_some() && self.pane.query.is_none();
        if self.pane.refresh.take_due(now, busy) {
            self.pane.pending = Some(match &self.pane.query {
                Some((text, scope)) => self.start_search(ctx, text, scope),
                None => {
                    if let Some(watcher) = &self.pane.watcher {
                        watcher.rearm();
                    }
                    let path = self.pane.folder.path().to_path_buf();
                    open_folder(ctx, &self.lister, path, self.pane.folder.sort_key())
                }
            });
        }
        let ready = |p: &FolderModel| p.is_settled() || p.results_ready();
        if self.pane.pending.as_ref().is_some_and(ready) {
            if let Some(mut new) = self.pane.pending.take() {
                if new.is_results() && !self.pane.folder.is_results() {
                    // The first results: the folder is put aside, whole.
                    self.pane.filter.close();
                    self.pane.folder.set_narrow("");
                    let folder = std::mem::replace(&mut self.pane.folder, new);
                    let selection = std::mem::take(&mut self.pane.selection);
                    self.pane.saved = Some((folder, selection));
                    self.reset_commands();
                    self.pane.type_ahead.reset();
                    self.pane.scroll = Scroll::Top;
                } else {
                    if let Some(text) = self.pane.folder.narrowed_by() {
                        new.set_narrow(text);
                        new.renew_rows();
                    }
                    if let Some(offset) = self.anchored_offset(&new) {
                        self.pane.scroll = Scroll::Offset(offset);
                    }
                    self.pane.selection = self.pane.selection.carry_over(&self.pane.folder, &new);
                    self.carry_marks(&new);
                    self.pane.folder = new;
                    self.pane.selection.keep_shown(&self.pane.folder);
                    self.pane.type_ahead.reset();
                    self.try_select(now);
                    if !self.pane.folder.is_results() {
                        self.pane.refresh.done(Instant::now());
                    }
                }
            }
        }
        // A pending listing wakes the UI itself; otherwise wake for the timer.
        if self.pane.pending.is_none() {
            if let Some(due) = self.pane.refresh.due_in(now) {
                ctx.request_repaint_after(due);
            }
        }
    }

    /// One frame of the pane swapped in: its listings, watcher, sorting,
    /// refresh and folder sizes (`shown`: it is on screen); of `results` it takes those for its lists.
    fn pane_logic(
        &mut self,
        ctx: &egui::Context,
        now: Instant,
        results: &mut [Option<crate::sort::SortResult>],
        shown: bool,
    ) {
        let pane = &mut self.pane;
        pane.folder.poll();
        if let Some(pending) = &mut pane.pending {
            pending.poll();
        }
        // A listing that sends nothing wakes nobody: look again to count
        // the wait, and to give up on a silent network folder in time.
        for model in std::iter::once(&pane.folder).chain(pane.pending.as_ref()) {
            if let Some(due) = model.wake_in(now) {
                ctx.request_repaint_after(due);
            }
        }
        for slot in results.iter_mut() {
            let Some(id) = slot.as_ref().map(|r| r.folder_id) else {
                continue;
            };
            let model = std::iter::once(&mut pane.folder)
                .chain(pane.pending.as_mut())
                .chain(pane.saved.as_mut().map(|(saved, _)| saved))
                .find(|m| m.id() == id);
            if let Some(model) = model {
                if let Some(result) = slot.take() {
                    model.apply_sort(result);
                }
            }
        }
        for model in std::iter::once(&mut pane.folder).chain(pane.pending.as_mut()) {
            if let Some(request) = model.take_sort_request(now) {
                self.sort.request(request);
            } else if let Some(due) = model.sort_due_in(now) {
                ctx.request_repaint_after(due);
            }
        }
        self.poll_watcher(now);
        self.show_pane(shown, now);
        self.step_refresh(ctx, now);
        self.step_map(ctx, now, shown);
        // Not on the map: a walk would go over the same folders twice.
        let listed = shown && !self.on_map();
        self.pane
            .sizes
            .step(&mut self.pane.folder, &self.searcher, listed, ctx, now);
        self.renew_rows();
        // Not from a list known to be old: its refresh comes when it is shown.
        if !self.pane.refresh.is_held() {
            self.select_waiting(now);
        }
    }

    /// Keyboard and mouse shortcuts that work anywhere outside the address field.
    fn shortcut(&mut self, ui: &mut egui::Ui) -> Option<NavCommand> {
        let pressed = |ui: &mut egui::Ui, mods: Modifiers, key: Key| {
            ui.input_mut(|i| i.consume_key(mods, key))
        };
        // The command palette: Ctrl+P (or Ctrl+Shift+P), from anywhere but
        // a rename or a dialog; again to close it.
        if self.pane.rename.is_none() && !self.dialog_open() {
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
        if self.palette.is_open() || self.dialog_open() {
            return None;
        }
        // Search: Ctrl+F or Ctrl+E, also from inside the search box.
        if !self.pane.address.is_editing() && self.pane.rename.is_none() {
            let find =
                pressed(ui, Modifiers::COMMAND, Key::F) || pressed(ui, Modifiers::COMMAND, Key::E);
            if find {
                self.pane.search_box.focus();
                return None;
            }
            // Ctrl+S keeps the search shown, also from the search box.
            if self.pane.query.is_some() && pressed(ui, Modifiers::COMMAND, Key::S) {
                self.save_search();
                return None;
            }
        }
        if self.typing() {
            return None;
        }
        if pressed(ui, Modifiers::COMMAND, Key::L) || pressed(ui, Modifiers::ALT, Key::D) {
            self.pane.address.start_editing(self.pane.history.current());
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
        if view == self.pane.view {
            return;
        }
        let first_shown = self
            .pane
            .viewport
            .map(|v| (v.offset / f64::from(v.stride.max(1.0))).ceil() as usize * v.columns.max(1));
        let keep = self
            .pane
            .selection
            .focus_row(&self.pane.folder)
            .or(first_shown)
            .unwrap_or(0);
        if view == View::Map {
            self.pane.before_map = self.pane.view;
            self.close_filter();
            self.begin_map();
        }
        self.pane.view = view;
        // The new layout puts it on another row: measured afresh.
        self.pane.viewport = None;
        if let Some(rename) = &mut self.pane.rename {
            rename.row = None;
        }
        self.pane.scroll = if keep == 0 {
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
        self.pane.zoom *= delta;
        if self.pane.zoom > 1.05 || self.pane.zoom < 1.0 / 1.05 {
            let zoom_in = self.pane.zoom > 1.0;
            self.pane.zoom = 1.0;
            self.set_view(self.pane.view.zoomed(zoom_in));
        }
    }

    /// Arrows, PgUp/PgDn, Home/End (with Shift and Ctrl), Ctrl+A, Ctrl+Space,
    /// Esc, and type-to-select.
    fn selection_keys(&mut self, ui: &egui::Ui) {
        if self.typing() || self.on_map() {
            return;
        }
        let events = ui.input(|i| i.events.clone());
        let now = Instant::now();
        for event in events {
            match &event {
                // No name has a slash, so it is free of type-to-select.
                egui::Event::Text(text) if text == "/" => {
                    self.open_filter();
                    return;
                }
                egui::Event::Key {
                    key: Key::Escape,
                    pressed: true,
                    ..
                } if self.pane.filter.is_open() => {
                    self.close_filter();
                    continue;
                }
                _ => {}
            }
            let rows = &self.pane.folder;
            let n = rows.len();
            let focus = self.pane.selection.focus_row(rows);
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
                    let page = self.pane.page_rows;
                    let across = self.pane.columns.max(1);
                    let grid = matches!(self.pane.view, View::Grid(_));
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
                            self.pane.selection.select_rows(rows);
                            None
                        }
                        Key::Space if mods.ctrl => {
                            self.pane.selection.toggle_focus();
                            None
                        }
                        Key::Escape => {
                            self.pane.selection.clear();
                            self.pane.type_ahead.reset();
                            None
                        }
                        _ => None,
                    };
                    if let (Some(row), Some(last)) = (target, n.checked_sub(1)) {
                        self.pane.selection.move_to(rows, row, mods);
                        self.pane.scroll = Scroll::Row(row.min(last));
                        self.pane.type_ahead.reset();
                    }
                }
                egui::Event::Text(text) => {
                    if let Some(row) = self.pane.type_ahead.type_text(&text, now, rows, focus) {
                        self.pane.selection.move_to(rows, row, Mods::default());
                        self.pane.scroll = Scroll::Row(row);
                    }
                }
                _ => {}
            }
        }
    }
}

/// The panes beside the list that there is room for, each with the most it
/// may be wide.
#[derive(Debug, PartialEq)]
struct SidePanes {
    nav: Option<f32>,
    preview: Option<f32>,
}

impl SidePanes {
    /// What the list keeps, in points.
    const LIST: f32 = 200.0;

    /// `nav` and `preview`: how wide they are, if they are on. In a narrow
    /// window the preview gives way first; both come back with the room.
    fn fit(window: f32, nav: Option<f32>, preview: Option<f32>) -> SidePanes {
        let fits = |width: &f32, room: f32| *width <= room + 1.0; // rounded when kept
        let room = window - Self::LIST;
        let nav = nav.filter(|w| fits(w, room));
        let preview = preview.filter(|w| fits(w, room - nav.unwrap_or(0.0)));
        SidePanes {
            nav: nav.map(|_| room - preview.unwrap_or(0.0)),
            preview: preview.map(|_| room - nav.unwrap_or(0.0)),
        }
    }
}

impl eframe::App for CrowbarApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let previous_frame = frame.info().cpu_usage;
        self.times.begin(previous_frame);
        let now = Instant::now();
        if ctx.input(|i| i.viewport().close_requested()) {
            // The last tabs and settings are on disk before the window goes.
            self.session.finish();
            self.settings.finish();
        }
        if let Some(accent) = self.accent.changed() {
            if self.windows_accent {
                crate::theme::apply(ctx, &accent);
            }
        }
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        if focused && !self.was_focused {
            self.places.refresh();
            // Looked at again: what is shown is right at once.
            self.skip_rests();
        }
        self.was_focused = focused;
        // Windows' menus and dialogs follow the app's light or dark look.
        let dark = ctx.global_style().visuals.dark_mode;
        if self.menus_dark != Some(dark) {
            crate::shell::dark::set(dark);
            self.menus_dark = Some(dark);
        }
        self.thumbs.poll();
        self.icons.poll();
        // The focused pane's: menus, drags and drops act on it.
        self.pane.folder.poll();
        self.show_menu(ctx, now);
        self.poll_paste();
        self.drag_out(ctx);
        #[cfg(target_os = "linux")]
        self.carry_on(ctx);
        self.poll_drops();
        self.warm_up_menu();
        self.poll_ops(now);
        self.poll_queue(ctx, now);
        self.poll_install();
        if let Ok(trouble) = self.window_trouble.1.try_recv() {
            self.message = Some(trouble);
        }
        #[cfg(target_os = "linux")]
        self.poll_root_windows();
        // Every pane's, shown or not: listings, watchers, sorting, refreshes.
        let mut results: Vec<Option<crate::sort::SortResult>> =
            self.sort.try_results().map(Some).collect();
        let active = self.active;
        self.each_pane(|app| {
            let shown = app.active == active;
            app.pane_logic(ctx, now, &mut results, shown);
        });
        // In the nav pane, and among what the palette finds.
        let recent = (self.nav_pane && ui::nav_pane::recent_open(ctx)) || self.palette.is_open();
        self.recent.step(&self.searcher, recent, ctx, now);
        self.saved_searches.poll();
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
        // Tabs and panes: not while a window over the list or a rename
        // has the keys.
        let busy = self.palette.is_open()
            || self.app_menu.is_some()
            || self.dialog_open()
            || self.pane.rename.is_some();
        if !busy {
            if let Some(key) = pane::tab_key(ui) {
                self.tab_command(&ctx, key);
            }
            self.open_handed(&ctx);
        }
        // First, so its Escape and clicks are taken before the list's.
        let mut command = self.show_app_menu(&ctx);
        if let Some(c) = self.shortcut(ui) {
            command = Some(c);
        }
        if let Some(c) = self.file_keys(ui) {
            command = Some(c);
        }
        self.selection_keys(ui);
        self.zoom_keys(ui);
        let title = egui::Panel::top("title bar")
            .exact_size(ui::title_bar::HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::NONE.fill(crate::theme::title_fill(ui.visuals())))
            .show(ui, |ui| {
                let labels = self.tab_labels();
                ui::title_bar::show(ui, &mut self.logo, &labels, self.active)
            });
        if title.inner.moving {
            self.release_left = true;
        }
        if let Some(ask) = title.inner.tab {
            let key = match ask {
                ui::title_bar::TabAsk::Show(i) => pane::TabKey::Show(i),
                ui::title_bar::TabAsk::Close(i) => pane::TabKey::CloseAt(i),
                ui::title_bar::TabAsk::New => pane::TabKey::New,
                ui::title_bar::TabAsk::Move { from, to } => pane::TabKey::Move(from, to),
            };
            self.tab_command(&ctx, key);
        }
        let bar = egui::Frame::NONE
            .fill(ui.visuals().panel_fill)
            .inner_margin(egui::Margin::symmetric(8, 6));
        egui::Panel::top("commands")
            .frame(bar)
            .show_separator_line(false)
            .show(ui, |ui| {
                let state = self.bar_state();
                if let Some(ask) = ui::command_bar::show(ui, &state) {
                    if let Some(c) = self.command_bar(&ctx, ask) {
                        command = Some(c);
                    }
                }
            });
        // One address row over everything; a split has one in each pane.
        if !self.tab().split() {
            let row = egui::Frame::NONE
                .fill(ui.visuals().panel_fill)
                .inner_margin(egui::Margin::symmetric(8, 0));
            egui::Panel::top("address")
                .frame(row)
                .show_separator_line(false)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    if let Some(c) = self.toolbar(ui, &ctx, SEARCH_WIDTH) {
                        command = Some(c);
                    }
                    ui.add_space(8.0);
                });
        }
        let mut index_ask = None;
        let jobs = self
            .copy_queue
            .as_ref()
            .map(crowbar_fs_engine::CopyQueue::jobs)
            .unwrap_or_default();
        let status = egui::Frame::NONE
            .fill(ui.visuals().panel_fill)
            .inner_margin(egui::Margin::symmetric(16, 6));
        let selected_bytes = self.selected_bytes();
        egui::Panel::bottom("status")
            .frame(status)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let now = Instant::now();
                    match self.updates.poll() {
                        Some(Ok(note)) => self.notice = Some(ui::status::Notice::new(note, now)),
                        Some(Err(error)) => self.message = Some(error),
                        None => {}
                    }
                    if self.notice.as_ref().is_some_and(|n| !n.alive(now)) {
                        self.notice = None;
                    }
                    let said = match (&self.message, &self.notice) {
                        (Some(error), _) => Some(ui::status::Said::Error(error)),
                        (None, Some(notice)) => Some(ui::status::Said::Notice(notice)),
                        (None, None) => None,
                    };
                    let busy = self.extractions.busy();
                    ui::status::show(
                        ui,
                        &self.pane.folder,
                        self.pane.selection.count(),
                        selected_bytes,
                        &self.pane.watch,
                        said,
                        busy.as_deref(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (source, volumes) = (self.searcher.source(), self.searcher.volumes());
                        let busy = self.installing.is_some();
                        index_ask = ui::status::index(ui, &source, &volumes, busy);
                        if let Some(stale) = self.explorer_switch.offer() {
                            match ui::status::stale_offer(ui, stale) {
                                Some(ui::status::StaleAsk::Fix) => {
                                    self.explorer_switch.turn(&ctx, true)
                                }
                                Some(ui::status::StaleAsk::TurnOff) => {
                                    self.explorer_switch.turn(&ctx, false)
                                }
                                Some(ui::status::StaleAsk::Dismiss) => {
                                    self.explorer_switch.dismiss()
                                }
                                None => {}
                            }
                        }
                        let offer = self.updates.offer();
                        // Its page would open in a browser run as root.
                        if let Some(version) = offer.filter(|_| !crowbar_fs_engine::is_root()) {
                            match ui::status::update_offer(ui, version) {
                                Some(ui::status::UpdateAsk::Open) => {
                                    crate::updates::open_in_browser(crate::updates::page(version));
                                    self.updates.dismissed = Some(version);
                                }
                                Some(ui::status::UpdateAsk::Dismiss) => {
                                    self.updates.dismissed = Some(version);
                                }
                                None => {}
                            }
                        }
                    });
                });
            });
        if !jobs.is_empty() {
            let mut ask = None;
            let verify = self.copy_queue.as_ref().is_some_and(|q| q.verify());
            let docked = egui::Frame::NONE
                .fill(ui.visuals().panel_fill)
                .inner_margin(egui::Margin::symmetric(16, 8));
            let open = self.queue_open;
            egui::Panel::bottom("copy queue")
                .frame(docked)
                .show(ui, |ui| {
                    ask = if open {
                        ui::queue::show(ui, &jobs, verify)
                    } else {
                        ui::queue::line(ui, &jobs)
                    };
                });
            if let Some(ask) = ask {
                self.queue_ask(&ctx, ask, &jobs);
            }
        }
        if let Some(ask) = index_ask {
            self.index_ask(&ctx, ask);
        }
        self.pinned();
        let places = self.places.get();
        let (mut open_saved, mut unsave, mut new_tab, mut unpin) = (None, None, None, None);
        let (mut empty_trash, mut open_map) = (None, None);
        let sides = SidePanes::fit(
            ui.available_width(),
            self.nav_pane.then_some(self.nav_width),
            // The map needs the room, and has nothing selected to show.
            (self.preview && !self.on_map()).then_some(self.preview_width),
        );
        if let Some(most) = sides.nav {
            let pane = egui::Frame::side_top_panel(ui.style())
                .fill(ui.visuals().panel_fill)
                .inner_margin(0.0);
            let shown_nav = egui::Panel::left("nav")
                .frame(pane)
                .show_separator_line(false)
                .resizable(true)
                .default_size(self.nav_width)
                .min_size(140.0)
                .max_size(most.clamp(140.0, 420.0))
                .show(ui, |ui| {
                    let shown = ui::nav_pane::Shown {
                        folder: self.pane.history.current(),
                        search: self.pane.query.as_ref(),
                    };
                    let recent = self.recent.items();
                    let saved = self.saved_searches.list();
                    match ui::nav_pane::show(ui, &places, saved, recent, shown, &mut self.icons) {
                        Some(ui::nav_pane::Pick::Saved(i)) => {
                            open_saved = saved.get(i).cloned();
                        }
                        Some(ui::nav_pane::Pick::Unsave(i)) => unsave = Some(i),
                        Some(ui::nav_pane::Pick::DiskMap(root)) => open_map = Some(root),
                        Some(ui::nav_pane::Pick::Folder(path)) => {
                            // From here a folder's files are wanted.
                            self.leave_map();
                            command = Some(NavCommand::Go(path));
                        }
                        Some(ui::nav_pane::Pick::NewTab(path)) => new_tab = Some(path),
                        Some(ui::nav_pane::Pick::Unpin(path)) => unpin = Some(path),
                        Some(ui::nav_pane::Pick::Mount(device)) => {
                            self.message = None;
                            self.places.mount(device);
                        }
                        Some(ui::nav_pane::Pick::EmptyTrash(path)) => empty_trash = Some(path),
                        Some(ui::nav_pane::Pick::File(path)) => {
                            if let Some(c) = self.reveal(&path) {
                                command = Some(c);
                            }
                        }
                        None => {}
                    }
                });
            self.nav_width = shown_nav.response.rect.width();
        }
        match self.places.take_mounted() {
            Some(Ok(path)) => command = Some(NavCommand::Go(path)),
            Some(Err(e)) => self.message = Some(format!("Cannot mount it: {e}")),
            None => {}
        }
        if let Some(path) = unpin {
            self.unpin(&path);
        }
        if let Some(path) = empty_trash {
            self.ask_empty_trash(Some(path));
        }
        self.preview_want = None;
        if let Some(most) = sides.preview {
            let side = egui::Frame::side_top_panel(ui.style())
                .fill(crate::theme::side_fill(ui.visuals()))
                .inner_margin(egui::Margin::symmetric(16, 12));
            let shown_preview = egui::Panel::right("preview")
                .frame(side)
                .resizable(true)
                .default_size(self.preview_width)
                .min_size(200.0)
                .max_size(most.clamp(200.0, 800.0))
                .show(ui, |ui| {
                    let art = ui::Art {
                        thumbs: &mut self.thumbs,
                        icons: &mut self.icons,
                    };
                    self.preview_want = ui::preview::show(
                        ui,
                        &self.pane.folder,
                        &self.pane.selection,
                        art,
                        &mut self.text_preview,
                    );
                });
            self.preview_width = shown_preview.response.rect.width();
        }
        // The sheet the work sits on, set into the frame: its corners round
        // where it meets the nav pane.
        let corner = if sides.nav.is_some() { 12 } else { 0 };
        // The frame's colour behind the sheet, so its corners show it.
        let behind = ui.available_rect_before_wrap();
        ui.painter()
            .rect_filled(behind, 0.0, crate::theme::chrome_fill(ui.visuals()));
        let content = egui::Frame::central_panel(ui.style())
            .fill(crate::theme::content_fill(ui.visuals()))
            .corner_radius(egui::CornerRadius {
                nw: corner,
                sw: corner,
                ne: 0,
                se: 0,
            });
        self.wanted.clear();
        self.thumbs_settled = true;
        egui::CentralPanel::default().frame(content).show(ui, |ui| {
            self.begin_zone(ctx.pixels_per_point());
            if self.tab().split() {
                self.split_panes(ui, &ctx);
            } else {
                let id = self.pane.id;
                if let Some(c) = ui.push_id(id, |ui| self.pane_list(ui, &ctx)).inner {
                    command = Some(c);
                }
            }
            #[cfg(target_os = "linux")]
            self.end_zone();
        });
        // Every pane drawn asked for its thumbnails: all asked at once (each
        // ask replaces the last), the preview's large picture first.
        let wanted: Vec<_> = self
            .preview_want
            .clone()
            .into_iter()
            .chain(std::mem::take(&mut self.wanted))
            .collect();
        self.thumbs.want(wanted);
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
        #[cfg(target_os = "linux")]
        self.show_properties(&ctx);
        self.show_trash_question(&ctx);
        self.show_launch_question(&ctx);
        match self.explorer_switch.poll() {
            Some(crate::explorer_switch::Note::Done(text)) => {
                self.notice = Some(ui::status::Notice::new(text, Instant::now()));
            }
            Some(crate::explorer_switch::Note::Failed(text)) => self.message = Some(text),
            None => {}
        }
        if self.explorer_switch.asking {
            let taken = self.explorer_switch.taken_by().cloned();
            match ui::explorer_switch::show(&ctx, taken.as_deref()) {
                Some(ui::explorer_switch::Answer::TurnOn) => self.explorer_switch.turn(&ctx, true),
                Some(ui::explorer_switch::Answer::Cancel) => self.explorer_switch.asking = false,
                None => {}
            }
        }
        let mut note = None;
        for mut finished in self.extractions.poll() {
            note = finished.note.take().or(note);
            self.extracted(&ctx, finished);
        }
        let mut renamed = Vec::new();
        if let Some(batch) = &mut self.batch_rename {
            batch.update();
            renamed = batch.take_landed();
            match batch.take_note() {
                Some(BatchNote::Renamed(renamed)) => {
                    self.history.record(Action::Rename { renamed })
                }
                Some(BatchNote::Undone(renamed)) => {
                    self.history.forget(&Action::Rename { renamed })
                }
                None => {}
            }
            if let Some(ask) = ui::batch_rename::show(&ctx, batch) {
                if !batch.ask(ask) {
                    self.batch_rename = None;
                }
            }
        }
        if !renamed.is_empty() {
            // The window keeps the keys in the pane it was opened in.
            let folders = commands::Folders::with(&renamed);
            self.changed_by_user(&folders, self.pane.id, Instant::now());
            self.select_landed(&renamed, None);
        }
        if let Some(command) = command {
            self.run(&ctx, command);
        }
        // Going to a new folder clears what was said before.
        if note.is_some() {
            self.message = note;
        }
        if let Some(path) = new_tab {
            self.open_behind(&ctx, path);
        }
        if let Some(root) = open_map {
            self.open_map(&ctx, root);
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
        #[cfg(target_os = "linux")]
        self.show_drag_label(&ctx);
        if ui::title_bar::resize_edges(&ctx) {
            self.release_left = true;
        }
        self.update_title(&ctx);
        if self.session.is_on() {
            let state = self.session_state();
            self.session.save(state);
        }
        if self.settings.is_on() {
            let state = self.settings_state(&ctx);
            self.settings.save(state);
        }
        self.last_app_ms = self.times.end().map(|d| d.as_secs_f32() * 1e3);
    }
}

impl CrowbarApp {
    /// The pane's row of Back, Forward, Up, the address and the search box;
    /// the search box at most `search_width` wide.
    fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        search_width: f32,
    ) -> Option<NavCommand> {
        let state = NavState {
            can_back: self.pane.history.can_go_back(),
            can_forward: self.pane.history.can_go_forward(),
            can_up: self.pane.history.parent().is_some(),
        };
        let current = self.pane.history.current();
        let place = folder_name(current);
        let mut search = None;
        let search_box = &mut self.pane.search_box;
        let dropdown = self.pane.suggest.has_items();
        let deck = self.pane.suggest.deck_open();
        let nav = self
            .pane
            .address
            .show(ui, current, &state, search_width, |ui| {
                let width = ui.available_width().min(search_width);
                search = search_box.show(ui, &place, width, dropdown, deck);
            });
        let mut command = nav;
        match search {
            Some(SearchAsk::Text(text)) => {
                if text.trim().is_empty() {
                    self.pane.suggest.close();
                    // A blank box ends the search shown.
                    if self.pane.query.is_some() {
                        self.end_search(ctx);
                    }
                    // Blank again: the filters are offered again.
                    self.pane.suggest.set_deck(true);
                } else {
                    self.pane.suggest.set_deck(false);
                    self.update_suggest(ctx, &text);
                }
            }
            Some(SearchAsk::Entered) => self.pane.suggest.set_deck(true),
            Some(SearchAsk::Filters) => self.pane.suggest.set_deck(!deck),
            Some(SearchAsk::Scope) => {
                if self.pane.query.is_some() {
                    self.search_changed(ctx, Instant::now());
                }
            }
            Some(SearchAsk::Clear) => {
                self.pane.suggest.close();
                self.end_search(ctx);
            }
            Some(SearchAsk::Down) if dropdown => {
                let picked = self.pane.suggest.step(1);
                self.show_picked(picked);
            }
            Some(SearchAsk::Up) => {
                let picked = self.pane.suggest.step(-1);
                self.show_picked(picked);
            }
            Some(SearchAsk::Enter) => match self.pane.suggest.picked() {
                Some(item) => command = self.open_suggested(ctx, item),
                None => {
                    self.pane.suggest.close();
                    if !self.pane.search_box.text().trim().is_empty() {
                        self.search_changed(ctx, Instant::now());
                    }
                }
            },
            Some(SearchAsk::Down) => {
                self.pane.suggest.close();
                self.focus_results();
            }
            None => {}
        }
        // The drop-down, under the box; a press anywhere else closes it.
        self.pane.suggest.poll();
        if let Some(under) = self.pane.search_box.rect() {
            let (clicked, area) = {
                let text = self.pane.search_box.text();
                ui::suggest::show(ui, under, &mut self.pane.suggest, text)
            };
            if let Some(item) = clicked {
                command = self.open_suggested(ctx, item).or(command);
            } else if let Some(area) = area {
                let pressed = ui.input(|i| {
                    i.pointer
                        .any_pressed()
                        .then(|| i.pointer.interact_pos())
                        .flatten()
                });
                if pressed.is_some_and(|p| !area.contains(p) && !under.contains(p)) {
                    self.pane.suggest.close();
                }
            }
        }
        command
    }

    /// The size of the selected files, for the status bar; left out past
    /// 5,000 items, so a big selection costs nothing per frame.
    fn selected_bytes(&self) -> Option<u64> {
        let count = self.pane.selection.count();
        if count == 0 || count > 5_000 {
            return None;
        }
        let mut bytes = 0;
        let mut files = 0;
        for entry in self
            .pane
            .selection
            .flats()
            .filter_map(|flat| self.pane.folder.get(flat))
        {
            if !entry.is_dir {
                bytes += entry.size;
                files += 1;
            }
        }
        (files > 0).then_some(bytes)
    }

    /// The first result gets the keys (Down from the search box).
    fn focus_results(&mut self) {
        if self.pane.selection.count() == 0 && self.pane.folder.len() > 0 {
            self.pane
                .selection
                .move_to(&self.pane.folder, 0, Mods::default());
            self.pane.scroll = Scroll::Row(0);
        }
    }

    /// Matches `text` again for the drop-down: in the folder shown (the one
    /// under the results, while results are shown).
    fn update_suggest(&mut self, ctx: &egui::Context, text: &str) {
        let folder = match &self.pane.saved {
            Some((folder, _)) => Some(folder),
            None => (!self.pane.folder.is_results()).then_some(&self.pane.folder),
        };
        let notify = ctx.clone();
        self.pane.suggest.update(
            text,
            folder,
            self.saved_searches.list(),
            &self.searcher,
            move || notify.request_repaint(),
        );
    }

    /// A match picked with the keys: one of the folder's is selected in the
    /// list too, while the list shows the folder.
    fn show_picked(&mut self, picked: Option<ui::suggest::Item>) {
        if let Some(ui::suggest::Item::Here(name)) = picked {
            if !self.pane.folder.is_results() {
                self.choose_named(&name);
            }
        }
    }

    /// Selects the item called `name` in the folder shown, if it is still
    /// there.
    fn choose_named(&mut self, name: &std::ffi::OsStr) {
        if let Some(flat) = find_flat(&self.pane.folder, name, 0) {
            self.uncover(&[flat]);
            self.pane.selection.choose([flat], flat);
            self.pane.scroll = Scroll::Row(self.pane.folder.row_of(flat));
        }
    }

    /// Opens a match from the drop-down.
    fn open_suggested(
        &mut self,
        ctx: &egui::Context,
        item: ui::suggest::Item,
    ) -> Option<NavCommand> {
        if let ui::suggest::Item::Filter(text) = item {
            // Typed for the user, who goes on from there.
            self.pane.search_box.complete(&text);
            let deck = self.pane.suggest.deck_open();
            self.update_suggest(ctx, &text);
            self.pane.suggest.set_deck(deck);
            return None;
        }
        self.pane.suggest.close();
        match item {
            ui::suggest::Item::Filter(_) => None,
            ui::suggest::Item::Results => {
                self.search_changed(ctx, Instant::now());
                None
            }
            ui::suggest::Item::QuickFilter => {
                self.open_filter();
                None
            }
            ui::suggest::Item::Here(name) => {
                self.leave_map();
                // Back to the folder (if results were shown), the item selected.
                self.end_search(ctx);
                self.pane.search_box.clear();
                self.choose_named(&name);
                None
            }
            ui::suggest::Item::Everywhere(path) => {
                self.end_search(ctx);
                self.pane.search_box.clear();
                self.reveal(&path)
            }
            ui::suggest::Item::Saved(search) => {
                self.open_saved(ctx, search);
                None
            }
        }
    }

    /// The pane's list (details or tiles), filling `ui`; what a
    /// double-click asks to go to.
    fn pane_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> Option<NavCommand> {
        self.filter_bar(ui);
        // The list under it, under the same id whether the bar is there.
        let list = ui.available_rect_before_wrap();
        let list = egui::UiBuilder::new()
            .id_salt("list")
            .max_rect(list)
            .layout(egui::Layout::top_down(egui::Align::Min));
        self.list(&mut ui.new_child(list), ctx)
    }

    fn list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> Option<NavCommand> {
        let area = ui.max_rect();
        // Nothing listed at all: say why in the list area, not just the status bar.
        if let (LoadState::Failed(err), 0) = (self.pane.folder.state(), self.pane.folder.count()) {
            let err = err.clone();
            let mut again = false;
            #[cfg(target_os = "linux")]
            let mut as_root = false;
            // Root windows get none: root was refused, so it would not help.
            #[cfg(target_os = "linux")]
            let offer_root = self.pane.folder.denied() && !crowbar_fs_engine::is_root();
            #[cfg(target_os = "linux")]
            let has_root = {
                let path = self.pane.folder.path();
                self.root_windows.iter().any(|w| w.folder == path)
            };
            ui.vertical_centered(|ui| {
                ui.add_space((area.height() * 0.4 - 30.0).max(0.0));
                ui.colored_label(ui.visuals().error_fg_color, err);
                ui.add_space(10.0);
                let line = crate::theme::control_line(ui.visuals());
                let button = egui::Button::new("Try again").stroke(egui::Stroke::new(1.0, line));
                again = ui.add(button).on_hover_text("F5").clicked();
                #[cfg(target_os = "linux")]
                if offer_root {
                    ui.add_space(6.0);
                    let button =
                        egui::Button::new("Open as root").stroke(egui::Stroke::new(1.0, line));
                    as_root = ui
                        .add_enabled(!has_root, button)
                        .on_hover_text("Opens this folder in a new window. Asks for your password.")
                        .on_disabled_hover_text("Already open as root, or waiting for the password")
                        .clicked();
                }
            });
            #[cfg(target_os = "linux")]
            if as_root {
                self.open_as_root(ctx);
            }
            return again.then_some(NavCommand::Refresh);
        }
        if self.on_map() {
            // No list, so no field to go on typing in.
            self.pane.rename = None;
            // Files dropped here go into the folder, as on the list.
            self.update_zone(area, &[]);
            return self.map(ui);
        }
        // Nothing yet, for a while: say what it waits for.
        if let Some(waited) = self.pane.folder.waiting_for(Instant::now()) {
            let root = self.pane.folder.root_name();
            ui.vertical_centered(|ui| {
                ui.add_space((area.height() * 0.4 - 30.0).max(0.0));
                ui::spinner(ui);
                ui.add_space(8.0);
                ui.weak(format!("Waiting for {root} \u{B7} {} s", waited.as_secs()));
            });
            return None;
        }
        let no_results = self.pane.folder.is_results() && self.pane.folder.count() == 0;
        if no_results && *self.pane.folder.state() == LoadState::Done {
            ui.centered_and_justified(|ui| ui.weak("No items match your search."));
            return None;
        }
        // Under the table: rows, headers and the scroll bar sit on top and
        // take their own clicks, so this only sees clicks on empty space.
        let background = ui.interact(
            ui.max_rect(),
            ui.scope_id().with("table-background"),
            egui::Sense::CLICK | egui::Sense::DRAG,
        );
        let mut scroll = std::mem::replace(&mut self.pane.scroll, Scroll::Keep);
        // The renamed row is on its way into view, or a refresh or a sort
        // moved it: the list goes along. (Scrolled away by the user, the
        // rename is over.)
        if let Some(rename) = &self.pane.rename {
            let row = self.pane.folder.row_of(rename.flat);
            if rename.row != Some(row) {
                scroll = scroll.with_row(row, self.pane.viewport);
            }
        }
        let drop_on = self.drop_on();
        let marks = Marks {
            cut: self.pane.cut.as_ref().map(|cut| &cut.items),
            rename: self.pane.rename.as_mut(),
            drop_on,
        };
        let (folder, selection) = (&self.pane.folder, &self.pane.selection);
        let art = ui::Art {
            thumbs: &mut self.thumbs,
            icons: &mut self.icons,
        };
        let out = match self.pane.view {
            // Results and archives have no map.
            View::Details | View::Map => ui::table::show(
                ui,
                folder,
                selection,
                scroll,
                self.pane.viewport,
                marks,
                art,
            ),
            View::Grid(edge) => grid::show(
                ui,
                folder,
                selection,
                scroll,
                self.pane.viewport,
                marks,
                art,
                edge,
            ),
        };
        // All of it hidden by the quick filter: say so, under the headers.
        if self.pane.folder.len() == 0 && self.pane.folder.count() > 0 {
            let line = egui::Rect::from_center_size(
                egui::pos2(area.center().x, area.top() + area.height() * 0.4),
                egui::vec2(area.width() - 32.0, 24.0),
            );
            let text = format!("Nothing here fits \"{}\"", self.pane.filter.text().trim());
            let label = egui::RichText::new(text).weak();
            ui.put(line, egui::Label::new(label).truncate());
        }
        self.want_thumbnails(&out);
        self.pane.columns = out.columns;
        if let Some(end) = out.rename_end {
            self.end_rename(end);
        }
        let box_start = out.box_start || background.drag_started_by(egui::PointerButton::Primary);
        self.marquee(ui, box_start, out.space);
        // Explorer: a plain click on empty space clears the selection.
        let plain = ui.input(|i| !i.modifiers.command && !i.modifiers.shift);
        if background.clicked() && out.clicked.is_none() && plain {
            self.pane.selection.clear();
            self.pane.type_ahead.reset();
        }
        let shift = ui.input(|i| i.modifiers.shift);
        if let Some(row) = out.menu_on {
            self.row_menu(ctx, row, shift);
        } else if background.secondary_clicked()
            && self.pane.rename.is_none()
            && !self.pane.folder.is_results()
        {
            self.background_menu(ctx, shift);
        }
        self.pane.page_rows = out.page_rows;
        self.pane.viewport = out.viewport;
        self.pane.focus_rect = out.focus_rect;
        self.update_zone(area, &out.folder_rows);
        if let Some(row) = out.drag_from {
            self.row_drag(ctx, row);
        }
        self.pane.list_origin = Some(ui.max_rect().min);
        if let Some((row, mods)) = out.clicked {
            self.pane.selection.click(&self.pane.folder, row, mods);
            self.pane.type_ahead.reset();
        }
        if let Some(column) = out.sort_clicked {
            let key = self.pane.folder.sort_key().clicked(column);
            self.pane.folder.set_sort_key(key);
            if let Some(pending) = &mut self.pane.pending {
                pending.set_sort_key(key);
            }
            // Send the request from `logic` on the next frame.
            ui.ctx().request_repaint();
        }
        if let Some(flat) = out.middle_on {
            self.open_flat_behind(ui.ctx(), flat);
        }
        out.activated.and_then(|flat| self.activate(flat))
    }

    /// The selection box: started by a drag from empty space (or a row
    /// away from its name), it selects what it touches until the button is
    /// let go, and scrolls the list when the pointer goes past its edges.
    fn marquee(&mut self, ui: &egui::Ui, start: bool, space: Option<ui::marquee::Space>) {
        let Some(space) = space else {
            // No rows measured this frame (the table is laid out anew): the
            // box goes on with the next one, while the button is held.
            if !ui.input(|i| i.pointer.primary_down()) {
                self.pane.marquee = None;
            }
            return;
        };
        let (down, pressed_at, pointer, modifiers) = ui.input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.press_origin(),
                i.pointer.latest_pos(),
                i.modifiers,
            )
        });
        if start && self.pane.marquee.is_none() && self.pane.rename.is_none() {
            if let Some(at) = pressed_at {
                self.pane.marquee = Some(ui::marquee::Marquee {
                    start: space.to_content(at),
                    base: self.pane.selection.clone(),
                    mods: Mods {
                        ctrl: modifiers.command,
                        shift: modifiers.shift,
                    },
                });
                self.pane.type_ahead.reset();
            }
        }
        let Some(marquee) = &self.pane.marquee else {
            return;
        };
        let (true, Some(pointer)) = (down, pointer) else {
            self.pane.marquee = None;
            return;
        };
        self.pane.selection = crate::selection::Selection::boxed(
            &marquee.base,
            &self.pane.folder,
            space.items_in(marquee.start, space.to_content(pointer)),
            marquee.mods,
        );
        let visuals = ui.visuals();
        let on_screen = egui::Rect::from_two_pos(space.to_screen(marquee.start), pointer);
        let painter = ui.painter().with_clip_rect(space.clip);
        painter.rect_filled(
            on_screen,
            0.0,
            crate::theme::accent(visuals).gamma_multiply(0.08),
        );
        painter.rect_stroke(
            on_screen,
            0.0,
            egui::Stroke::new(1.0, crate::theme::accent(visuals)),
            egui::StrokeKind::Inside,
        );
        // As far per second at any frame rate (the step is per 60th).
        let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.1);
        let step = space.edge_scroll(pointer.y) * dt * 60.0;
        if step != 0.0 {
            if let Some(v) = self.pane.viewport {
                self.pane.scroll = Scroll::Offset((v.offset + f64::from(step)).max(0.0));
            }
        }
        // Keep drawing while the button is held: the box follows the pointer
        // and the list keeps scrolling with it still.
        ui.ctx().request_repaint();
    }

    /// A split tab: the two panes side by side, each with its own address
    /// row. A press in one gives it the keys (not one on a menu, the palette
    /// or a dialog over it: those are for the pane that has them); what each
    /// asks for (going somewhere) is done at once, in that pane.
    fn split_panes(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let rect = ui.max_rect();
        let gap = 7.0;
        let half = ((rect.width() - gap) / 2.0).max(0.0);
        let (active, focus) = (self.active, self.tab().focus);
        let mut new_focus = focus;
        let accent = crate::theme::accent(ui.visuals());
        let line = ui.visuals().widgets.noninteractive.bg_stroke;
        for slot in 0..self.tab().panes.len().min(2) {
            self.focus_on(active, slot);
            let left = rect.left() + slot as f32 * (half + gap);
            let column = egui::Rect::from_min_max(
                egui::pos2(left, rect.top()),
                egui::pos2(left + half, rect.bottom()),
            );
            let pressed = ctx.input(|i| {
                let at = i.pointer.interact_pos();
                at.filter(|&p| i.pointer.any_pressed() && column.contains(p))
            });
            if pressed.is_some_and(|at| ui::uncovered(ui, at)) {
                new_focus = slot;
            }
            let id = self.pane.id;
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(column)
                    .id_salt(("pane", id))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            child.set_clip_rect(column.intersect(ui.clip_rect()));
            // The pane with the keys: a line in the accent over it.
            if slot == focus {
                let mark = egui::Rect::from_min_size(column.min, egui::vec2(half, 2.0));
                child.painter().rect_filled(mark, 0.0, accent);
            }
            child.add_space(5.0);
            let width = (half * 0.38).min(SEARCH_WIDTH);
            let mut command = self.toolbar(&mut child, ctx, width);
            child.add_space(4.0);
            let list = child.available_rect_before_wrap();
            let mut list_ui = child.new_child(
                egui::UiBuilder::new()
                    .max_rect(list)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            if let Some(c) = self.pane_list(&mut list_ui, ctx) {
                command = Some(c);
            }
            if let Some(c) = command {
                self.run(ctx, c);
            }
        }
        // The line between the panes.
        let x = rect.left() + half + gap / 2.0;
        ui.painter().vline(x, rect.y_range(), line);
        self.focus_on(active, focus);
        if new_focus != focus {
            self.leave_pane();
            self.focus_on(active, new_focus);
        }
    }

    /// Gathers the pane's visible thumbnails (tiles, or the small ones in
    /// details rows), then the next page's: all panes' are asked for at the
    /// frame's end.
    fn want_thumbnails(&mut self, out: &ui::table::TableOutput) {
        // Inside an archive nothing is read for pictures.
        if !self.thumbs.is_on() || self.in_archive() {
            return;
        }
        let visible = out.visible.clone();
        let on_screen = visible.len();
        let ahead = visible.end..(visible.end + visible.len()).min(self.pane.folder.len());
        let folder = &self.pane.folder;
        let wanted: Vec<_> = visible
            .chain(ahead)
            .filter_map(|row| folder.row(row))
            .filter_map(|(_, entry)| grid::request(folder, entry, out.thumb_edge))
            .collect();
        // Folders take no request: count the visible files only.
        let files = visible_files(folder, out.visible.clone());
        self.thumbs_settled &= on_screen > 0 && self.thumbs.settled(wanted.iter().take(files));
        self.wanted.extend(wanted);
    }

    /// One frame of `--scroll-bench`.
    fn bench_step(&mut self, ctx: &egui::Context, previous_frame: Option<f32>) {
        let Some(bench) = &mut self.bench else {
            return;
        };
        if let LoadState::Failed(err) = self.pane.folder.state() {
            eprintln!("scroll-bench: cannot list the folder: {err}");
            self.bench = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let listed = *self.pane.folder.state() == LoadState::Done;
        if listed && self.pane.folder.len() == 0 {
            // No rows means no viewport, so it would wait forever.
            eprintln!("scroll-bench: the folder is empty, nothing to scroll");
            self.bench = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // In the grid, also the first screen of thumbnails.
        // With --wait-sizes, also the folder sizes (bars in the Size column).
        let sized = !self.bench_waits_for_sizes || self.pane.folder.totals().is_some();
        let ready = listed
            && self.pane.folder.fully_sorted()
            && self.pane.viewport.is_some()
            && self.thumbs_settled
            && sized;
        let (rows, page) = (self.pane.folder.len(), self.pane.page_rows);
        match bench.step(
            ready,
            rows,
            page,
            previous_frame.map(|s| s * 1e3),
            self.last_app_ms,
        ) {
            BenchStep::Wait => {}
            BenchStep::ScrollTo(row) => self.pane.scroll = Scroll::Row(row),
            BenchStep::Done => {
                println!("{}", bench.report(rows, page));
                let (count, bytes) = self.thumbs.usage();
                println!(
                    "memory: thumbnails on the GPU {count}, {:.1} MB; {}",
                    bytes as f64 / (1 << 20) as f64,
                    bench.memory()
                );
                match (self.pane.folder.totals(), self.pane.sizes.took()) {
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
                    if let Some(drawn_by) = &self.drawn_by {
                        ui.label(format!("drawn by {drawn_by}"));
                    }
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

/// What draws the window, for the overlay: the graphics card, or the
/// processor where there is none to use (each frame costs far more there).
fn drawn_by(state: &eframe::egui_wgpu::RenderState) -> String {
    let info = state.adapter.get_info();
    let how = match info.device_type {
        eframe::egui_wgpu::wgpu::DeviceType::Cpu => " (on the processor)",
        _ => "",
    };
    format!("{}{how}", info.name)
}

/// Explorer's view keys, Ctrl+Shift+1/2/3/6: extra large, large and medium
/// icons, details; and 7 for the map. Matched by the key's place: with Shift held, the key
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
                    Key::Num7 => View::Map,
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

/// Lists what is on disks; on Windows the Recycle Bin as it shows it.
fn disk_lister() -> Box<dyn Lister> {
    #[cfg(windows)]
    {
        Box::new(crowbar_fs_engine::recycle_bin::WithBin(default_lister()))
    }
    #[cfg(not(windows))]
    {
        default_lister()
    }
}

/// A folder's name for display: the last component, or the whole path for a
/// drive root.
pub(crate) fn folder_name(path: &std::path::Path) -> String {
    if commands::bin_of(path) == Some(path) {
        return ui::trash::BIN.to_owned(); // its folder is called otherwise
    }
    #[cfg(windows)]
    if let Some(origin) = crowbar_fs_engine::recycle_bin::listed_origin(path) {
        let name = origin.file_name().unwrap_or(origin.as_os_str());
        return name.to_string_lossy().into_owned();
    }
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

/// Segoe UI first when available; egui's own fonts and the system fallback
/// (CJK, Arabic, ...) still cover what it lacks.
fn install_fonts(ctx: &egui::Context, loaded: crate::Fonts) {
    let mut fonts = FontDefinitions::default();
    // Last, after every text font: the menus' triangles where the system's
    // fonts may lack them (a bare Linux). Not on Windows, whose symbol font
    // has them filled, as they are meant to look.
    #[cfg(not(windows))]
    {
        fonts.font_data.insert(
            "Crowbar Icons".into(),
            Arc::new(FontData::from_static(crate::BUNDLED_ICONS)),
        );
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push("Crowbar Icons".into());
    }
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
    if let Some(bytes) = loaded.semibold {
        let name = ui::SEMIBOLD;
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_owned(bytes)));
        // Glyphs it lacks come from the regular face.
        let mut family = vec![name.to_owned()];
        family.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
        fonts.families.insert(FontFamily::Name(name.into()), family);
        ui::semibold_installed();
    }
    if let Some(bytes) = loaded.mono {
        fonts
            .font_data
            .insert("Mono".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "Mono".into());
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
            .insert(TextStyle::Small, FontId::proportional(12.0));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(12.0));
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

    #[test]
    fn a_narrow_window_keeps_room_for_the_list() {
        let (nav, preview) = (Some(240.0), Some(270.0));
        let shown = |window, nav, preview| {
            let fit = SidePanes::fit(window, nav, preview);
            (fit.nav.is_some(), fit.preview.is_some())
        };
        assert_eq!(shown(1100.0, nav, preview), (true, true));
        assert_eq!(shown(710.0, nav, preview), (true, true));
        assert_eq!(shown(700.0, nav, preview), (true, false));
        assert_eq!(shown(480.0, nav, preview), (true, false), "the smallest");
        assert_eq!(shown(480.0, None, preview), (false, true));
        assert_eq!(shown(480.0, Some(400.0), preview), (false, true));
        assert_eq!(shown(1100.0, None, None), (false, false));
        // Pulled as wide as it goes, neither pane drives the other away.
        let most = SidePanes::fit(900.0, nav, preview);
        assert_eq!(most.nav, Some(430.0));
        assert_eq!(shown(900.0, most.nav, preview), (true, true));
        assert_eq!(shown(900.0, nav, most.preview), (true, true));
    }
}
