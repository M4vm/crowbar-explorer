//! Tabs and split panes.
//!
//! A [`Pane`] is one folder view: its listing, history, selection, search
//! and scroll. A [`Tab`] holds one pane, or two side by side (F3). The
//! focused pane of the active tab lives in `CrowbarApp::pane`, so every
//! command acts on it as before; the others wait in their tab's slots.
//! Working on another pane (drawing the second one of a split, or each
//! pane's listing and watcher every frame) swaps it in for the time.

use super::{open_folder, start_watch, CrowbarApp, View, WatchStatus};
use crate::folder::FolderModel;
use crate::nav::History;
use crate::one_window::Ask;
use crate::refresh::RefreshTimer;
use crate::search::Scope;
use crate::selection::{Selection, TypeAhead};
use crate::session::{PaneState, Session, TabState};
use crate::sort::{Column, SortKey};
use crate::ui;
use crate::ui::address::AddressBar;
use crate::ui::rename::Rename;
use crate::ui::search_box::SearchBox;
use crate::ui::table::Scroll;
use crowbar_fs_engine::{Lister, Watcher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::commands::{CutMarks, Folders, WantSelect};

/// The most tabs open at once.
pub const MAX_TABS: usize = 30;

/// One folder view.
pub(super) struct Pane {
    /// Tells panes apart: widget ids, and the drop target's rows.
    pub(super) id: u64,
    pub(super) folder: FolderModel,
    /// A fresh listing of the same folder, swapped in once it is settled.
    pub(super) pending: Option<FolderModel>,
    pub(super) watcher: Option<Watcher>,
    pub(super) watch: WatchStatus,
    pub(super) refresh: RefreshTimer,
    /// Whether the first listing was compared with the watcher's start yet.
    pub(super) gap_checked: bool,
    pub(super) history: History,
    pub(super) address: AddressBar,
    pub(super) selection: Selection,
    pub(super) type_ahead: TypeAhead,
    /// Rows per page in the table, from the last frame (for PgUp/PgDn).
    pub(super) page_rows: usize,
    /// Where the table should scroll on the next frame.
    pub(super) scroll: Scroll,
    /// The table's viewport as last drawn.
    pub(super) viewport: Option<ui::table::Viewport>,
    pub(super) rename: Option<Rename>,
    pub(super) cut: Option<CutMarks>,
    /// Items the last operation creates, to select when they show up.
    pub(super) want: Option<WantSelect>,
    /// The focused row and the list's top-left corner as last drawn (window
    /// points), where a keyboard-opened menu appears.
    pub(super) focus_rect: Option<egui::Rect>,
    pub(super) list_origin: Option<egui::Pos2>,
    pub(super) search_box: SearchBox,
    /// The search box's drop-down of quick matches.
    pub(super) suggest: ui::suggest::Suggest,
    /// The quick filter's bar over the list.
    pub(super) filter: ui::quick_filter::QuickFilter,
    /// The search shown, or about to be: its text and scope.
    pub(super) query: Option<(String, Scope)>,
    /// The folder put aside while results are shown, and its selection.
    pub(super) saved: Option<(FolderModel, Selection)>,
    pub(super) view: View,
    /// The view to go back to from the map.
    pub(super) before_map: View,
    /// What the map shows, and how the user left it.
    pub(super) map: crate::disk_map::MapWatch,
    pub(super) map_view: ui::disk_map::MapView,
    /// Items per row as last drawn (1 in details), for the arrow keys.
    pub(super) columns: usize,
    /// Ctrl+scroll zoom gathered until it makes one step.
    pub(super) zoom: f32,
    /// The open folder's sizes, from the index.
    pub(super) sizes: crate::sizes::SizesWatch,
    /// A file to select once its folder (just opened) lists it, and when to
    /// stop waiting.
    pub(super) select_after: Option<super::commands::SelectAfter>,
    /// A selection box being drawn.
    pub(super) marquee: Option<ui::marquee::Marquee>,
}

impl Pane {
    pub(super) fn new(
        ctx: &egui::Context,
        lister: &Arc<dyn Lister>,
        path: PathBuf,
        key: SortKey,
        view: View,
    ) -> Pane {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let folder = open_folder(ctx, lister, path.clone(), key);
        let (watcher, watch) = start_watch(ctx, &path);
        Pane {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            folder,
            pending: None,
            watcher,
            watch,
            refresh: RefreshTimer::default(),
            gap_checked: false,
            history: History::new(path),
            address: AddressBar::default(),
            selection: Selection::default(),
            type_ahead: TypeAhead::default(),
            page_rows: 1,
            scroll: Scroll::Top,
            viewport: None,
            rename: None,
            cut: None,
            want: None,
            focus_rect: None,
            list_origin: None,
            search_box: SearchBox::default(),
            suggest: ui::suggest::Suggest::default(),
            filter: ui::quick_filter::QuickFilter::default(),
            query: None,
            saved: None,
            view,
            before_map: View::Details,
            map: Default::default(),
            map_view: Default::default(),
            columns: 1,
            zoom: 1.0,
            sizes: crate::sizes::SizesWatch::default(),
            select_after: None,
            marquee: None,
        }
    }

    /// Where the user is in it: the folder, and the search in it.
    pub(super) fn place(&self) -> (PathBuf, Option<(String, Scope)>) {
        (self.history.current().to_path_buf(), self.query.clone())
    }

    /// What its tab and the window title say: the folder's name, or the
    /// search shown.
    pub(super) fn title(&self) -> String {
        let place = match &self.query {
            Some((_, Scope::AllDrives)) => "all drives".to_owned(),
            _ => super::folder_name(self.history.current()),
        };
        if self.query.is_some() && self.folder.is_results() {
            format!("Search results in {place}")
        } else if self.view == View::Map {
            format!("What's eating {place}")
        } else {
            place
        }
    }

    /// Whether a change in `folders` shows here, so that it is to be read
    /// again. A search runs again in the pane that `started` the change, and
    /// on screen if it looks in such a folder.
    pub(super) fn shows_change(&self, folders: &Folders, started: bool, on_screen: bool) -> bool {
        match &self.query {
            None => folders.has(self.folder.path()),
            Some((_, scope)) => started || (on_screen && folders.any_in(scope)),
        }
    }

    /// How it shows a list: under the map, the view there was before.
    fn list_view(&self) -> View {
        match self.view {
            View::Map => self.before_map,
            view => view,
        }
    }

    /// What is kept of it for the next run: the folder (the one searched
    /// in, while results show), the view and the folder's sort.
    fn state(&self) -> PaneState {
        let sort = match &self.saved {
            Some((folder, _)) => folder.sort_key(),
            None => self.folder.sort_key(),
        };
        PaneState {
            folder: self.history.current().to_path_buf(),
            // A map is not opened again by itself: it may take a walk.
            grid: match self.list_view() {
                View::Grid(edge) => Some(edge),
                View::Details | View::Map => None,
            },
            sort,
        }
    }
}

/// A kept view as the app has it: tiles of a size it offers.
fn view_of(grid: Option<f32>) -> View {
    match grid {
        None => View::Details,
        Some(edge) => View::Grid(
            ui::grid::EDGES
                .into_iter()
                .find(|e| (e - edge).abs() < 0.5)
                .unwrap_or(ui::grid::LARGE),
        ),
    }
}

/// A kept sort a folder can use (by folder and as ranked are for results).
fn sort_of(sort: SortKey) -> SortKey {
    match sort.column {
        Column::Folder | Column::Relevance => SortKey::default(),
        _ => sort,
    }
}

/// Where tab `index` ends up when the tab at `from` moves to `to`.
pub(super) fn moved_index(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        to
    } else if from < index && index <= to {
        index - 1
    } else if to <= index && index < from {
        index + 1
    } else {
        index
    }
}

/// A tab: one pane, or two side by side. The active tab's focused slot is
/// empty: that pane is `CrowbarApp::pane`.
pub(super) struct Tab {
    pub(super) panes: Vec<Option<Pane>>,
    pub(super) focus: usize,
}

impl Tab {
    pub(super) fn split(&self) -> bool {
        self.panes.len() > 1
    }
}

impl CrowbarApp {
    /// Makes the pane in `slot` of tab `tab` the one commands act on.
    pub(super) fn focus_on(&mut self, tab: usize, slot: usize) {
        let Some(target) = self
            .tabs
            .get_mut(tab)
            .and_then(|t| t.panes.get_mut(slot))
            .and_then(Option::take)
        else {
            return; // already the focused one, or no such pane
        };
        let old = std::mem::replace(&mut self.pane, target);
        if let Some(t) = self.tabs.get_mut(self.active) {
            if let Some(place) = t.panes.get_mut(t.focus) {
                *place = Some(old);
            }
        }
        self.active = tab;
        if let Some(t) = self.tabs.get_mut(tab) {
            t.focus = slot;
        }
    }

    /// Every pane, in no order.
    pub(super) fn panes_mut(&mut self) -> impl Iterator<Item = &mut Pane> {
        let others = self.tabs.iter_mut().flat_map(|t| t.panes.iter_mut());
        others.flatten().chain([&mut self.pane])
    }

    /// The tab and slot of pane `id`, wherever its tab was moved; none once
    /// it is closed.
    fn place_of(&self, id: u64) -> Option<(usize, usize)> {
        if self.pane.id == id {
            return Some((self.active, self.tab().focus));
        }
        self.tabs.iter().enumerate().find_map(|(t, tab)| {
            let is_it = |p: &Option<Pane>| p.as_ref().is_some_and(|p| p.id == id);
            Some((t, tab.panes.iter().position(is_it)?))
        })
    }

    pub(super) fn is_open(&self, id: u64) -> bool {
        self.place_of(id).is_some()
    }

    /// Runs `f` with pane `id` swapped in, then puts the focused one back:
    /// the keys stay where they are. None if that pane is closed. (`f` must
    /// not open, close or show tabs.)
    pub(super) fn on_pane<R>(
        &mut self,
        id: u64,
        f: impl FnOnce(&mut CrowbarApp) -> R,
    ) -> Option<R> {
        let (tab, slot) = self.place_of(id)?;
        let (active, focus) = (self.active, self.tab().focus);
        if (tab, slot) == (active, focus) {
            return Some(f(self));
        }
        let kept = self.tabs[tab].focus;
        // About to open in the pane with the keys: `f` may drop its own only.
        let (menu, drag) = (self.menu.take(), self.drag.take());
        self.focus_on(tab, slot);
        let done = f(self);
        (self.menu, self.drag) = (menu, drag);
        self.focus_on(active, focus);
        self.tabs[tab].focus = kept;
        Some(done)
    }

    /// Runs `f` with each pane in turn swapped in, then puts the focused
    /// one back.
    pub(super) fn each_pane(&mut self, mut f: impl FnMut(&mut CrowbarApp)) {
        // Swapping a pane in marks it focused in its tab: each tab's own
        // focus is put back after.
        let focus: Vec<usize> = self.tabs.iter().map(|t| t.focus).collect();
        let active = self.active;
        for t in 0..self.tabs.len() {
            for s in 0..self.tabs[t].panes.len() {
                self.focus_on(t, s);
                f(self);
            }
        }
        self.focus_on(active, focus[active]);
        for (tab, focus) in self.tabs.iter_mut().zip(focus) {
            tab.focus = focus;
        }
    }

    pub(super) fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    /// Opens a tab on `path`, after the active one, and shows it.
    pub(super) fn new_tab(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.insert_tab(ctx, path) {
            self.focus_on(self.active + 1, 0);
        }
    }

    /// A middle click on a folder: a tab on it after the active one, not
    /// shown (as a browser does).
    pub(super) fn open_behind(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.insert_tab(ctx, path);
    }

    /// A tab on `path` right after the active one. False (and a message)
    /// if there are too many.
    pub(super) fn insert_tab(&mut self, ctx: &egui::Context, path: PathBuf) -> bool {
        if self.tabs.len() >= MAX_TABS {
            self.message = Some(format!("{MAX_TABS} tabs are open: close one first"));
            return false;
        }
        let pane = Pane::new(
            ctx,
            &self.lister,
            path,
            self.pane.folder.sort_key(),
            self.pane.list_view(),
        );
        let at = self.active + 1;
        self.tabs.insert(
            at,
            Tab {
                panes: vec![Some(pane)],
                focus: 0,
            },
        );
        self.message = None;
        true
    }

    /// A tab dragged from `from` to `to`; the shown tab stays shown.
    pub(super) fn move_tab(&mut self, from: usize, to: usize) {
        let n = self.tabs.len();
        if from >= n || to >= n || from == to {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = moved_index(self.active, from, to);
    }

    /// The tabs as they are, to open again next time.
    pub(super) fn session_state(&self) -> Session {
        let tabs = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| TabState {
                panes: tab
                    .panes
                    .iter()
                    .enumerate()
                    .filter_map(|(s, p)| match p {
                        None if i == self.active && s == tab.focus => Some(&self.pane),
                        p => p.as_ref(),
                    })
                    .map(Pane::state)
                    .collect(),
                focus: tab.focus,
            })
            .collect();
        Session {
            tabs,
            active: self.active,
        }
    }

    /// From now on the tabs are kept for the next run. Only a window
    /// started without a folder keeps them: one opened on a folder (from
    /// another program, say) leaves the user's tabs as they were.
    pub fn keep_tabs(&mut self) {
        self.session = crate::session::SessionSaver::start(crate::session::default_file());
    }

    /// The tabs kept from the last run. The app started on the folder of
    /// the pane that had the keys, so that pane is kept and only given its
    /// view and sort; the others open now.
    pub fn restore_tabs(&mut self, ctx: &egui::Context, session: Session) {
        let count = session.tabs.len().min(MAX_TABS);
        if count == 0 {
            return;
        }
        let active = session.active.min(count - 1);
        let mut focused = None;
        let mut tabs = Vec::with_capacity(count);
        for (t, kept) in session.tabs.into_iter().take(count).enumerate() {
            let focus = kept.focus.min(kept.panes.len().saturating_sub(1));
            let mut panes = Vec::with_capacity(kept.panes.len());
            for (s, p) in kept.panes.into_iter().enumerate() {
                let (sort, view) = (sort_of(p.sort), view_of(p.grid));
                if t == active && s == focus {
                    focused = Some((p.folder, sort, view));
                    panes.push(None);
                } else {
                    panes.push(Some(Pane::new(ctx, &self.lister, p.folder, sort, view)));
                }
            }
            tabs.push(Tab { panes, focus });
        }
        let Some((folder, sort, view)) = focused else {
            return; // a tab with no pane: parse never gives one
        };
        if !crate::shell::dragdrop::same_path(self.pane.history.current(), &folder) {
            self.pane = Pane::new(ctx, &self.lister, folder, sort, view);
        } else {
            self.pane.folder.set_sort_key(sort);
            self.set_view(view);
        }
        self.tabs = tabs;
        self.active = active;
    }

    /// Takes folders from Crowbars started later. Coming to the front is
    /// asked for from the listener's thread: a hidden window draws nothing.
    pub fn listen(&mut self, ctx: &egui::Context, listener: crate::one_window::Listener) {
        let ctx = ctx.clone();
        #[cfg(target_os = "linux")]
        let raise = self.desktop.raiser();
        #[cfg(windows)]
        let raise = {
            let hwnd = self.hwnd;
            move |_: Option<&std::ffi::OsStr>| crate::one_window::to_front(hwnd)
        };
        #[cfg(not(any(windows, target_os = "linux")))]
        let raise = |_: Option<&std::ffi::OsStr>| {};
        listener.attach(Box::new(move |token| {
            raise(token);
            ctx.request_repaint();
        }));
        self.listener = Some(listener);
    }

    /// The desktop's leave this window was started with.
    #[cfg(target_os = "linux")]
    pub fn started_with(&mut self, leave: Option<std::ffi::OsString>) {
        self.leave = leave;
    }

    /// Opens what other Crowbars were started on, each in a tab.
    pub(super) fn open_handed(&mut self, ctx: &egui::Context) {
        while let Some(ask) = self.listener.as_ref().and_then(|l| l.next()) {
            let before = self.active;
            self.leave_pane();
            match ask {
                Ask::Open(folder, names) => {
                    match self.tab_on(&folder) {
                        Some(tab) => self.show_tab(tab),
                        None => self.new_tab(ctx, folder.clone()),
                    }
                    // With too many tabs open it is another folder's pane.
                    let there =
                        crate::shell::dragdrop::same_path(self.pane.history.current(), &folder);
                    if there && !names.is_empty() {
                        self.select_here(names);
                    }
                }
                // The window that has the user's tabs only comes to the front;
                // so does this one when they could not be read.
                Ask::Tabs(Some(kept)) if !self.session.is_on() => {
                    self.add_tabs(ctx, kept);
                    self.keep_tabs();
                }
                Ask::Tabs(_) => {}
            }
            if self.active != before {
                self.catch_up(ctx);
            }
        }
    }

    /// Selects `names` in the folder shown, once it lists them.
    pub fn select_here(&mut self, names: Vec<std::ffi::OsString>) {
        let folder = self.pane.history.current().to_path_buf();
        self.pane.select_after = Some(super::commands::SelectAfter::shown(folder, names));
    }

    /// A tab whose pane with the keys lists `folder`: the shown one, else
    /// the first.
    fn tab_on(&self, folder: &std::path::Path) -> Option<usize> {
        let shows = |pane: &Pane| {
            pane.query.is_none()
                && pane.view != View::Map
                && crate::shell::dragdrop::same_path(pane.history.current(), folder)
        };
        if shows(&self.pane) {
            return Some(self.active);
        }
        self.tabs.iter().position(|tab| {
            let pane = tab.panes.get(tab.focus).and_then(Option::as_ref);
            pane.is_some_and(shows)
        })
    }

    /// The tabs kept from the last run, after the ones open here.
    fn add_tabs(&mut self, ctx: &egui::Context, session: Session) {
        let first = self.tabs.len();
        let room = MAX_TABS.saturating_sub(first);
        for kept in session.tabs.into_iter().take(room) {
            let focus = kept.focus.min(kept.panes.len().saturating_sub(1));
            let panes = kept
                .panes
                .into_iter()
                .map(|p| {
                    let (sort, view) = (sort_of(p.sort), view_of(p.grid));
                    Some(Pane::new(ctx, &self.lister, p.folder, sort, view))
                })
                .collect();
            self.tabs.push(Tab { panes, focus });
        }
        if self.tabs.len() > first {
            self.show_tab((first + session.active).min(self.tabs.len() - 1));
        }
    }

    /// A second window, on the folder shown here.
    pub(super) fn new_window(&mut self, ctx: &egui::Context) {
        if crowbar_fs_engine::is_root() {
            self.message = Some("A root window starts no programs".into());
            return;
        }
        self.message = None;
        let folder = self.pane.history.current().to_path_buf();
        let (trouble, notify) = (self.window_trouble.0.clone(), ctx.clone());
        let spawned = std::thread::Builder::new()
            .name("crowbar-new-window".into())
            .spawn(move || {
                let child = crate::shell::program::path().and_then(|exe| {
                    std::process::Command::new(exe)
                        .arg("--new-window")
                        .arg(folder)
                        // Ours, and used up.
                        .env_remove("XDG_ACTIVATION_TOKEN")
                        .stdin(std::process::Stdio::null())
                        .spawn()
                });
                // Waited for, so that none is left behind as a zombie.
                match child {
                    Ok(mut child) => drop(child.wait()),
                    Err(e) => {
                        let _ = trouble.send(format!("Cannot open a window: {e}"));
                        notify.request_repaint();
                    }
                }
            });
        if let Err(e) = spawned {
            self.message = Some(format!("Cannot open a window: {e}"));
        }
    }

    /// Closes tab `index`; the last one closes the window, as in Explorer.
    pub(super) fn close_tab(&mut self, ctx: &egui::Context, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if index == self.active {
            // Show the next tab (the previous one for the last).
            let next = if index + 1 < self.tabs.len() {
                index + 1
            } else {
                index - 1
            };
            let focus = self.tabs[next].focus;
            self.focus_on(next, focus);
        }
        self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        }
    }

    /// Shows tab `index`.
    pub(super) fn show_tab(&mut self, index: usize) {
        if let Some(focus) = self.tabs.get(index).map(|t| t.focus) {
            self.focus_on(index, focus);
        }
    }

    /// The next tab (or the previous, `back`), round.
    pub(super) fn cycle_tab(&mut self, back: bool) {
        let n = self.tabs.len();
        let next = if back {
            (self.active + n - 1) % n
        } else {
            (self.active + 1) % n
        };
        self.show_tab(next);
    }

    /// F3: a second pane beside the focused one, on the same folder; again,
    /// the other pane closes.
    pub(super) fn toggle_split(&mut self, ctx: &egui::Context) {
        let active = self.active;
        if self.tabs[active].split() {
            let focus = self.tabs[active].focus;
            let other = 1 - focus.min(1);
            self.tabs[active].panes.remove(other);
            self.tabs[active].focus = 0;
            return;
        }
        let pane = Pane::new(
            ctx,
            &self.lister,
            self.pane.history.current().to_path_buf(),
            self.pane.folder.sort_key(),
            self.pane.view,
        );
        self.tabs[active].panes.push(Some(pane));
    }

    /// `--split`: two panes from the start.
    pub fn start_split(&mut self, ctx: &egui::Context) {
        if !self.tab().split() {
            self.toggle_split(ctx);
        }
    }

    /// F6 (or a click): the other pane of a split takes the keys.
    pub(super) fn switch_pane(&mut self) {
        let tab = self.tab();
        if tab.split() {
            let other = 1 - tab.focus.min(1);
            self.focus_on(self.active, other);
        }
    }

    /// The tabs as the title row shows them: a split tab by both panes.
    pub(super) fn tab_labels(&self) -> Vec<ui::title_bar::TabLabel> {
        self.tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let panes: Vec<&Pane> = tab
                    .panes
                    .iter()
                    .enumerate()
                    .filter_map(|(s, p)| match p {
                        None if i == self.active && s == tab.focus => Some(&self.pane),
                        p => p.as_ref(),
                    })
                    .collect();
                let titles: Vec<String> = panes.iter().map(|p| p.title()).collect();
                let tips: Vec<String> = panes
                    .iter()
                    .map(|p| p.history.current().display().to_string())
                    .collect();
                ui::title_bar::TabLabel {
                    title: titles.join("  |  "),
                    tip: tips.join("\n"),
                }
            })
            .collect()
    }

    /// The selected folders (and archives, outside one), at most `limit`.
    pub(super) fn selected_folders(&self, limit: usize) -> Vec<PathBuf> {
        self.pane
            .selection
            .flats()
            .filter_map(|flat| self.pane.folder.get(flat))
            .filter(|e| self.opens_as_folder(e))
            .take(limit)
            .map(|e| self.pane.folder.path().join(&e.name))
            .collect()
    }

    /// A middle click on row `flat`: a folder (or an archive, outside one)
    /// opens in a new tab behind this one.
    pub(super) fn open_flat_behind(&mut self, ctx: &egui::Context, flat: usize) {
        let Some(entry) = self.pane.folder.get(flat) else {
            return;
        };
        if self.opens_as_folder(entry) {
            let path = self.pane.folder.path().join(&entry.name);
            self.open_behind(ctx, path);
        }
    }

    /// A folder, or an archive (which lists as one) when not inside one.
    fn opens_as_folder(&self, entry: &crowbar_fs_engine::Entry) -> bool {
        entry.is_dir
            || (!crowbar_fs_engine::archive::is_inside(self.pane.folder.path())
                && crowbar_fs_engine::archive::kind_of(&entry.name).is_some())
    }

    /// Ctrl+Enter: each selected folder in a new tab, the last one shown.
    pub(super) fn open_in_new_tabs(&mut self, ctx: &egui::Context) {
        let folders = self.selected_folders(MAX_TABS);
        if folders.is_empty() {
            self.message = Some("Select a folder to open it in a new tab".to_owned());
            return;
        }
        self.leave_pane();
        for folder in folders {
            self.new_tab(ctx, folder);
        }
    }

    /// The user moves to another pane: what was under way in the one left
    /// (a rename, a menu or drag about to open) is dropped.
    pub(super) fn leave_pane(&mut self) {
        self.pane.rename = None;
        self.pane.marquee = None;
        // A new folder is selected there, but its name would take the keys.
        if let Some(want) = &mut self.pane.want {
            want.rename = false;
        }
        self.menu = None;
        self.drag = None;
    }

    /// Carries out a tab or pane key, or a click on the tabs.
    pub(super) fn tab_command(&mut self, ctx: &egui::Context, key: TabKey) {
        // Whatever moves the keys to another pane leaves this one first.
        let moves = match key {
            TabKey::NewWindow | TabKey::Split | TabKey::Move(..) | TabKey::ToOtherPane { .. } => {
                false
            }
            TabKey::CloseAt(i) => i == self.active,
            _ => true,
        };
        if moves {
            self.leave_pane();
        }
        match key {
            TabKey::New => {
                let here = self.pane.history.current().to_path_buf();
                self.new_tab(ctx, here);
            }
            TabKey::NewWindow => self.new_window(ctx),
            TabKey::Close => self.close_tab(ctx, self.active),
            TabKey::CloseAt(i) => self.close_tab(ctx, i),
            TabKey::Next => self.cycle_tab(false),
            TabKey::Previous => self.cycle_tab(true),
            TabKey::Show(i) => self.show_tab(i),
            TabKey::Last => self.show_tab(self.tabs.len().saturating_sub(1)),
            TabKey::Split => self.toggle_split(ctx),
            TabKey::OtherPane => self.switch_pane(),
            TabKey::Move(from, to) => self.move_tab(from, to),
            TabKey::ToOtherPane { moving } => self.send_to_other_pane(moving),
        }
        if moves {
            self.catch_up(ctx);
        }
    }

    /// Sets the window title to the focused pane's, when it changed.
    pub(super) fn update_title(&mut self, ctx: &egui::Context) {
        let root = if crowbar_fs_engine::is_root() {
            " (root)"
        } else {
            ""
        };
        let title = format!("{} - Crowbar Explorer{root}", self.pane.title());
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }
}

/// Keys for tabs and panes, from anywhere but a text field: Ctrl+T, Ctrl+N, Ctrl+W
/// (or Ctrl+F4), Ctrl+Tab, Ctrl+Shift+Tab, Ctrl+1..8 and Ctrl+9 (the last),
/// F3, F6, and Shift+F5 / Shift+F6 to copy / move to the other pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TabKey {
    New,
    /// A second window (Ctrl+N).
    NewWindow,
    Close,
    Next,
    Previous,
    Show(usize),
    Last,
    Split,
    OtherPane,
    /// A tab's x, or a middle click on it.
    CloseAt(usize),
    /// A tab dragged from one place to another.
    Move(usize, usize),
    /// The selection copied (or moved) into the other pane's folder.
    ToOtherPane {
        moving: bool,
    },
}

pub(super) fn tab_key(ui: &mut egui::Ui) -> Option<TabKey> {
    use egui::{Key, Modifiers};
    let pressed = |mods: Modifiers, key: Key| ui.input_mut(|i| i.consume_key(mods, key));
    if pressed(Modifiers::COMMAND, Key::T) {
        return Some(TabKey::New);
    }
    if pressed(Modifiers::COMMAND, Key::W) || pressed(Modifiers::COMMAND, Key::F4) {
        return Some(TabKey::Close);
    }
    if pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::Tab) {
        return Some(TabKey::Previous);
    }
    if pressed(Modifiers::COMMAND, Key::Tab) {
        return Some(TabKey::Next);
    }
    // Before F6: a pattern without Shift matches Shift+F6 too.
    if pressed(Modifiers::SHIFT, Key::F5) {
        return Some(TabKey::ToOtherPane { moving: false });
    }
    if pressed(Modifiers::SHIFT, Key::F6) {
        return Some(TabKey::ToOtherPane { moving: true });
    }
    if pressed(Modifiers::NONE, Key::F3) {
        return Some(TabKey::Split);
    }
    if pressed(Modifiers::NONE, Key::F6) {
        return Some(TabKey::OtherPane);
    }
    let digits = [
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
        Key::Num8,
    ];
    // Ctrl+Shift+digits pick the view and Ctrl+Shift+N makes a folder;
    // consume_key would take those too.
    if ui.input(|i| i.modifiers.shift) {
        return None;
    }
    if pressed(Modifiers::COMMAND, Key::N) {
        return Some(TabKey::NewWindow);
    }
    for (i, key) in digits.into_iter().enumerate() {
        if pressed(Modifiers::COMMAND, key) {
            return Some(TabKey::Show(i));
        }
    }
    if pressed(Modifiers::COMMAND, Key::Num9) {
        return Some(TabKey::Last);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_tab_takes_the_others_along() {
        // Tabs 0..5; tab 1 dragged to 3: [0, 2, 3, 1, 4].
        let order: Vec<usize> = (0..5).map(|i| moved_index(i, 1, 3)).collect();
        assert_eq!(order, vec![0, 3, 1, 2, 4]);
        // Tab 3 dragged to the front: [3, 0, 1, 2, 4].
        let order: Vec<usize> = (0..5).map(|i| moved_index(i, 3, 0)).collect();
        assert_eq!(order, vec![1, 2, 3, 0, 4]);
        assert_eq!(moved_index(2, 2, 2), 2);
    }

    #[test]
    fn kept_views_and_sorts_are_ones_a_folder_can_use() {
        assert_eq!(view_of(None), View::Details);
        assert_eq!(view_of(Some(256.0)), View::Grid(256.0));
        assert_eq!(view_of(Some(77.0)), View::Grid(ui::grid::LARGE));
        let by = |column| SortKey {
            column,
            ascending: false,
        };
        assert_eq!(sort_of(by(Column::Size)), by(Column::Size));
        assert_eq!(sort_of(by(Column::Relevance)), SortKey::default());
        assert_eq!(sort_of(by(Column::Folder)), SortKey::default());
    }
}
