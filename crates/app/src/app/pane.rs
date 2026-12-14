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
use crate::refresh::RefreshTimer;
use crate::search::Scope;
use crate::selection::{Selection, TypeAhead};
use crate::sort::SortKey;
use crate::ui;
use crate::ui::address::AddressBar;
use crate::ui::rename::Rename;
use crate::ui::search_box::SearchBox;
use crate::ui::table::Scroll;
use crowbar_fs_engine::{Lister, Watcher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use super::commands::{CutMarks, WantSelect};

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
    /// The search shown, or about to be: its text and scope.
    pub(super) query: Option<(String, Scope)>,
    /// The folder put aside while results are shown, and its selection.
    pub(super) saved: Option<(FolderModel, Selection)>,
    pub(super) view: View,
    /// Items per row as last drawn (1 in details), for the arrow keys.
    pub(super) columns: usize,
    /// Ctrl+scroll zoom gathered until it makes one step.
    pub(super) zoom: f32,
    /// The open folder's sizes, from the index.
    pub(super) sizes: crate::sizes::SizesWatch,
    /// A file to select once its folder (just opened) lists it, and when to
    /// stop waiting.
    pub(super) select_after: Option<(PathBuf, Vec<std::ffi::OsString>, Instant)>,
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
            query: None,
            saved: None,
            view,
            columns: 1,
            zoom: 1.0,
            sizes: crate::sizes::SizesWatch::default(),
            select_after: None,
        }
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
        } else {
            place
        }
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

    /// Runs `f` with each pane in turn swapped in, then puts the focused
    /// one back.
    pub(super) fn each_pane(&mut self, mut f: impl FnMut(&mut CrowbarApp)) {
        let (active, focus) = (self.active, self.tab().focus);
        for t in 0..self.tabs.len() {
            for s in 0..self.tabs[t].panes.len() {
                self.focus_on(t, s);
                f(self);
            }
        }
        self.focus_on(active, focus);
    }

    pub(super) fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    /// Opens a tab on `path`, after the active one, and shows it.
    pub(super) fn new_tab(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.tabs.len() >= MAX_TABS {
            self.message = Some(format!("{MAX_TABS} tabs are open: close one first"));
            return;
        }
        let pane = Pane::new(
            ctx,
            &self.lister,
            path,
            self.pane.folder.sort_key(),
            self.pane.view,
        );
        let at = self.active + 1;
        self.tabs.insert(
            at,
            Tab {
                panes: vec![Some(pane)],
                focus: 0,
            },
        );
        self.focus_on(at, 0);
        self.message = None;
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
        let in_archive = crowbar_fs_engine::archive::is_inside(self.pane.folder.path());
        self.pane
            .selection
            .flats()
            .filter_map(|flat| self.pane.folder.get(flat))
            .filter(|e| {
                e.is_dir || (!in_archive && crowbar_fs_engine::archive::kind_of(&e.name).is_some())
            })
            .take(limit)
            .map(|e| self.pane.folder.path().join(&e.name))
            .collect()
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
        self.menu = None;
        self.drag = None;
    }

    /// Carries out a tab or pane key, or a click on the tabs.
    pub(super) fn tab_command(&mut self, ctx: &egui::Context, key: TabKey) {
        // Whatever moves the keys to another pane leaves this one first.
        let moves =
            !matches!(key, TabKey::Split) && !matches!(key, TabKey::CloseAt(i) if i != self.active);
        if moves {
            self.leave_pane();
        }
        match key {
            TabKey::New => {
                let here = self.pane.history.current().to_path_buf();
                self.new_tab(ctx, here);
            }
            TabKey::Close => self.close_tab(ctx, self.active),
            TabKey::CloseAt(i) => self.close_tab(ctx, i),
            TabKey::Next => self.cycle_tab(false),
            TabKey::Previous => self.cycle_tab(true),
            TabKey::Show(i) => self.show_tab(i),
            TabKey::Last => self.show_tab(self.tabs.len().saturating_sub(1)),
            TabKey::Split => self.toggle_split(ctx),
            TabKey::OtherPane => self.switch_pane(),
        }
    }

    /// Sets the window title to the focused pane's, when it changed.
    pub(super) fn update_title(&mut self, ctx: &egui::Context) {
        let title = format!("{} - Crowbar Explorer", self.pane.title());
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }
}

/// Keys for tabs and panes, from anywhere but a text field: Ctrl+T, Ctrl+W
/// (or Ctrl+F4), Ctrl+Tab, Ctrl+Shift+Tab, Ctrl+1..8 and Ctrl+9 (the last),
/// F3 and F6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TabKey {
    New,
    Close,
    Next,
    Previous,
    Show(usize),
    Last,
    Split,
    OtherPane,
    /// A tab's x, or a middle click on it.
    CloseAt(usize),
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
    // Ctrl+Shift+digits pick the view; consume_key would take those too.
    if ui.input(|i| i.modifiers.shift) {
        return None;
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
