//! The search box's drop-down: while typing, the best matches in the folder
//! shown, on all drives (from the index) and among the saved searches. A
//! click (or Up/Down then Enter) opens one; Enter alone shows every result
//! in the list.
//!
//! Search filters are offered too (`ui::filter_hints`), and one that cannot be
//! read says why. Matches pass the filters typed so far.
//!
//! A click in the box offers the filters themselves (`ui::filter_deck`), for
//! those who do not know them yet.
//!
//! The folder's names are in memory: matching them is a byte scan, about
//! 1 ms for 100,000 names, done once per keystroke. All drives is a search
//! of its own, read until it has a few results and then dropped (which
//! cancels it); it is asked only when the index answers, never by walking.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{Align2, Color32, FontId, Id, Rect, Sense, TextStyle, Ui, Vec2};

use super::filter_deck::{self, DeckAsk};
use super::filter_hints::{self, Hint};
use crate::folder::FolderModel;
use crate::saved::SavedSearch;
use crate::search::{SearchEvent, SearchRun, Searcher};

/// Matches shown per section.
const EACH: usize = 3;
/// The drop-down's width at least, in points.
const WIDTH: f32 = 400.0;
const ROW: f32 = 32.0;

/// Something the drop-down offers: the thing itself, not its place in a
/// list, which may change while the drop-down is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// An item of the folder shown, by its name there.
    Here(OsString),
    /// A file or folder elsewhere: its full path.
    Everywhere(PathBuf),
    /// A saved search.
    Saved(SavedSearch),
    /// A filter: the search text with it completed.
    Filter(String),
    /// Every result, in the list (as Enter).
    Results,
    /// The quick filter over the list instead.
    QuickFilter,
}

/// The drop-down's state: the matches for the text typed, and the one picked
/// with the keys.
#[derive(Default)]
pub struct Suggest {
    open: bool,
    /// The filters to click are shown, over any matches.
    deck: bool,
    /// The words typed, without filters: what is bold in the matches.
    words: String,
    /// Why a filter typed cannot be read.
    problem: Option<String>,
    filters: Vec<Hint>,
    /// A filter is being typed: its hints come before the matches.
    filters_first: bool,
    /// Name and display name of the folder's matches.
    here: Vec<(OsString, String)>,
    everywhere: Vec<PathBuf>,
    /// How long all drives took to answer.
    took: Option<Duration>,
    /// The all-drives search, until it has enough.
    run: Option<(SearchRun, Instant)>,
    /// Where the folder shown is, to leave its own items out of all drives.
    here_path: PathBuf,
    saved: Vec<SavedSearch>,
    pick: Option<usize>,
}

impl Suggest {
    pub fn is_open(&self) -> bool {
        self.deck || (self.open && (self.problem.is_some() || !self.items().is_empty()))
    }

    /// Whether there is anything to pick with the keys.
    pub fn has_items(&self) -> bool {
        self.open && !self.items().is_empty()
    }

    pub fn deck_open(&self) -> bool {
        self.deck
    }

    /// Shows the filters to click, or puts them away.
    pub fn set_deck(&mut self, on: bool) {
        self.deck = on;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.deck = false;
        self.run = None;
        self.pick = None;
        self.problem = None;
        self.filters.clear();
        self.here.clear();
        self.everywhere.clear();
        self.saved.clear();
    }

    /// The text changed: match it again. `folder` is the listing to look in
    /// (none while it is not a folder).
    pub fn update(
        &mut self,
        text: &str,
        folder: Option<&FolderModel>,
        saved: &[SavedSearch],
        searcher: &Searcher,
        notify: impl Fn() + Send + Sync + 'static,
    ) {
        self.filters = filter_hints::hints(text);
        self.filters_first = filter_hints::in_filter(text);
        let text = text.trim();
        let parsed = crate::search::parse(text);
        self.words = if parsed.words.split(' ').eq(text.split_whitespace()) {
            text.to_owned() // no filters: spaces as typed
        } else {
            parsed.words.clone()
        };
        self.problem = parsed
            .problems
            .first()
            .map(|p| format!("{}: {}", p.word, p.message));
        let words = self.words.as_str();
        // Nothing to look for yet, or nothing that would be right.
        let idle = parsed.is_blank() || self.problem.is_some();
        self.pick = None;
        self.run = None;
        self.everywhere.clear();
        self.took = None;
        if text.is_empty() {
            self.close();
            return;
        }
        self.open = true;
        self.here = match folder {
            Some(f) if !idle => {
                self.here_path = f.path().to_path_buf();
                let names = f
                    .every()
                    .filter(|(_, e)| {
                        parsed.filter.matches(
                            e.name.as_encoded_bytes(),
                            e.is_dir,
                            (!e.is_dir).then_some(e.size),
                            e.modified.map(crate::search::seconds),
                        )
                    })
                    .map(|(flat, e)| {
                        let name: &OsStr = &e.name;
                        (flat, name)
                    });
                let best: Vec<(usize, String)> = if words.is_empty() {
                    // Display only.
                    let shown = |(flat, n): (usize, &OsStr)| (flat, n.to_string_lossy().into());
                    names.take(EACH).map(shown).collect()
                } else {
                    best_names(names, words, EACH)
                };
                best.into_iter()
                    .filter_map(|(flat, shown)| Some((f.get(flat)?.name.clone(), shown)))
                    .collect()
            }
            _ => Vec::new(),
        };
        let needle = text.to_lowercase();
        self.saved = saved
            .iter()
            .filter(|s| s.text.to_lowercase().contains(&needle))
            .take(EACH)
            .cloned()
            .collect();
        // One letter matches millions of names on every drive: the folder's
        // own matches are enough until the second.
        let enough = words.chars().count() >= 2 || !parsed.filter.is_empty();
        if enough && !idle && searcher.is_instant() {
            let run = searcher.suggest(text, notify);
            self.run = Some((run, Instant::now()));
        }
    }

    /// Takes what the all-drives search has found; never blocks.
    pub fn poll(&mut self) {
        let Some((run, started)) = &self.run else {
            return;
        };
        let picked = self.picked();
        let mut done = false;
        for event in run.events().try_iter() {
            match event {
                SearchEvent::Batch { entries, .. } => {
                    for entry in entries {
                        let path = PathBuf::from(&entry.name);
                        if path.parent() != Some(self.here_path.as_path())
                            && self.everywhere.len() < EACH
                        {
                            self.everywhere.push(path);
                        }
                    }
                }
                SearchEvent::Filled { .. } => {}
                SearchEvent::Done(_) => done = true,
            }
        }
        if self.took.is_none() && (done || !self.everywhere.is_empty()) {
            self.took = Some(started.elapsed());
        }
        if done || self.everywhere.len() >= EACH {
            self.run = None;
        }
        // What was found went in above some of the items.
        if let Some(picked) = picked {
            self.pick = self.items().iter().position(|item| *item == picked);
        }
    }

    /// Everything offered, in the order shown.
    pub fn items(&self) -> Vec<Item> {
        let filters = |shown: bool| {
            let list = if shown { self.filters.as_slice() } else { &[] };
            list.iter().map(|h| Item::Filter(h.text.clone()))
        };
        filters(self.filters_first)
            .chain(self.here.iter().map(|(name, _)| Item::Here(name.clone())))
            .chain(self.everywhere.iter().cloned().map(Item::Everywhere))
            .chain(self.saved.iter().cloned().map(Item::Saved))
            .chain(filters(!self.filters_first))
            .collect()
    }

    /// The item picked with the keys.
    pub fn picked(&self) -> Option<Item> {
        self.items().get(self.pick?).cloned()
    }

    /// Moves the pick `by` items (Down 1, Up -1); off the top, none is
    /// picked. The item now picked.
    pub fn step(&mut self, by: isize) -> Option<Item> {
        let count = self.items().len() as isize;
        if count == 0 {
            return None;
        }
        let at = self.pick.map_or(-1, |p| p as isize) + by;
        self.pick = (at >= 0).then(|| at.min(count - 1) as usize);
        self.picked()
    }
}

/// The best `limit` names containing `text` (case ignored), in the order
/// given: those starting with it first, then those with a word starting
/// with it, then the rest.
pub fn best_names<'a>(
    names: impl Iterator<Item = (usize, &'a OsStr)>,
    text: &str,
    limit: usize,
) -> Vec<(usize, String)> {
    let mut found: [Vec<(usize, String)>; 3] = Default::default();
    let ascii = text.is_ascii();
    let lower = text.to_lowercase();
    for (flat, name) in names {
        let rank = if ascii && name.as_encoded_bytes().is_ascii() {
            rank_ascii(name.as_encoded_bytes(), text.as_bytes())
        } else {
            // Display only: matched on the name as shown.
            rank_text(&name.to_string_lossy().to_lowercase(), &lower)
        };
        if let Some(rank) = rank {
            if found[rank].len() < limit {
                found[rank].push((flat, name.to_string_lossy().into_owned()));
            }
            if found[0].len() >= limit {
                break;
            }
        }
    }
    found.into_iter().flatten().take(limit).collect()
}

/// 0: starts with `text`; 1: a word in it does; 2: it is inside. ASCII,
/// case ignored.
fn rank_ascii(name: &[u8], text: &[u8]) -> Option<usize> {
    if text.is_empty() || name.len() < text.len() {
        return None;
    }
    let mut best = None;
    for at in 0..=name.len() - text.len() {
        if name[at..at + text.len()].eq_ignore_ascii_case(text) {
            let rank = match at {
                0 => 0,
                _ if !name[at - 1].is_ascii_alphanumeric() => 1,
                _ => 2,
            };
            best = Some(best.map_or(rank, |b: usize| b.min(rank)));
            if rank < 2 {
                break;
            }
        }
    }
    best
}

fn rank_text(name: &str, text: &str) -> Option<usize> {
    let mut best = None;
    for (at, _) in name.match_indices(text) {
        let rank = match name[..at].chars().next_back() {
            None => 0,
            Some(c) if !c.is_alphanumeric() => 1,
            Some(_) => 2,
        };
        best = Some(best.map_or(rank, |b: usize| b.min(rank)));
    }
    best
}

/// Where `text` is in `name`, case ignored, as a byte range of `name`.
pub fn found_at(name: &str, text: &str) -> Option<std::ops::Range<usize>> {
    if text.is_empty() {
        return None;
    }
    let lower = name.to_lowercase();
    // Lowering can change byte lengths outside ASCII: then no highlight.
    if lower.len() != name.len() {
        return None;
    }
    let at = lower.find(&text.to_lowercase())?;
    (name.is_char_boundary(at) && name.is_char_boundary(at + text.len()))
        .then(|| at..at + text.len())
}

/// Draws the drop-down under `under` (the search box); the item clicked,
/// and where the drop-down is (to tell a click outside it). `typed`: the
/// box's text.
pub fn show(
    ui: &Ui,
    under: Rect,
    suggest: &mut Suggest,
    typed: &str,
) -> (Option<Item>, Option<Rect>) {
    if !suggest.is_open() {
        return (None, None);
    }
    let ctx = ui.ctx().clone();
    let width = under
        .width()
        .max(if suggest.deck {
            filter_deck::WIDTH
        } else {
            WIDTH
        })
        .min(ctx.content_rect().width() - 16.0);
    let at = egui::pos2(under.right() - width, under.bottom() + 6.0);
    let mut clicked = None;
    let picked = suggest.pick;
    let area = egui::Area::new(Id::unique("search suggest"))
        .order(egui::Order::Foreground)
        .fixed_pos(at)
        .show(&ctx, |ui| {
            let visuals = ui.visuals().clone();
            crate::ui::dialog_frame(ui.style())
                .corner_radius(10)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    ui.set_width(width - 14.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if suggest.deck {
                        match filter_deck::show(ui, typed) {
                            Some(DeckAsk::Text(text)) => clicked = Some(Item::Filter(text)),
                            Some(DeckAsk::Results) => clicked = Some(Item::Results),
                            Some(DeckAsk::QuickFilter) => clicked = Some(Item::QuickFilter),
                            None => {}
                        }
                    }
                    let mut index = 0;
                    let mut row = |ui: &mut Ui, item: Item, job: LayoutJob| {
                        if item_row(ui, job, picked == Some(index)) {
                            clicked = Some(item);
                        }
                        index += 1;
                    };
                    let text = suggest.words.clone();
                    if let Some(problem) = &suggest.problem {
                        let warn = visuals.warn_fg_color;
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            ui.add(
                                egui::Label::new(egui::RichText::new(problem).color(warn)).wrap(),
                            );
                        });
                        ui.add_space(6.0);
                    }
                    let filters = |ui: &mut Ui, row: &mut dyn FnMut(&mut Ui, Item, LayoutJob)| {
                        if !suggest.filters.is_empty() {
                            heading(ui, "Filters".into(), None);
                        }
                        for hint in &suggest.filters {
                            let job = matched(ui, &hint.filter, "", Some(hint.about));
                            row(ui, Item::Filter(hint.text.clone()), job);
                        }
                    };
                    if suggest.filters_first {
                        filters(ui, &mut row);
                    }
                    if !suggest.here.is_empty() {
                        heading(ui, "This folder".into(), None);
                        for (name, shown) in &suggest.here {
                            let job = matched(ui, shown, &text, None);
                            row(ui, Item::Here(name.clone()), job);
                        }
                    }
                    if !suggest.everywhere.is_empty() || suggest.run.is_some() {
                        let took = suggest.took.map(|t| format!("{} ms", t.as_millis().max(1)));
                        heading(ui, "Everywhere".into(), took);
                        if suggest.everywhere.is_empty() {
                            let (r, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), ROW),
                                Sense::hover(),
                            );
                            ui.painter().text(
                                egui::pos2(r.left() + 12.0, r.center().y),
                                Align2::LEFT_CENTER,
                                "Searching\u{2026}",
                                TextStyle::Body.resolve(ui.style()),
                                visuals.weak_text_color(),
                            );
                        }
                        for path in &suggest.everywhere {
                            let name = path.file_name().unwrap_or(path.as_os_str());
                            // Display only.
                            let shown = name.to_string_lossy();
                            let folder = path.parent().map(|p| p.display().to_string());
                            let job = matched(ui, &shown, &text, folder.as_deref());
                            row(ui, Item::Everywhere(path.clone()), job);
                        }
                    }
                    if !suggest.saved.is_empty() {
                        heading(ui, "Saved searches".into(), None);
                        for search in &suggest.saved {
                            let mut job = LayoutJob::default();
                            let font = TextStyle::Body.resolve(ui.style());
                            if crate::ui::command_bar::have_icons() {
                                job.append(
                                    &crate::ui::command_bar::glyph::SEARCH.to_string(),
                                    0.0,
                                    TextFormat {
                                        font_id: FontId::new(
                                            font.size - 1.0,
                                            egui::FontFamily::Name(
                                                crate::ui::command_bar::ICON_FAMILY.into(),
                                            ),
                                        ),
                                        color: visuals.weak_text_color(),
                                        valign: egui::Align::Center,
                                        ..Default::default()
                                    },
                                );
                            }
                            job.append(
                                &search.text,
                                8.0,
                                TextFormat {
                                    font_id: font,
                                    color: visuals.text_color(),
                                    valign: egui::Align::Center,
                                    ..Default::default()
                                },
                            );
                            row(ui, Item::Saved(search.clone()), job);
                        }
                    }
                    if !suggest.filters_first {
                        filters(ui, &mut row);
                    }
                });
        });
    (clicked, Some(area.response.rect))
}

/// A group's name, small and muted; `side` (how long it took) in mono on
/// the right.
fn heading(ui: &mut Ui, text: String, side: Option<String>) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::hover());
    let muted = crate::theme::muted(ui.visuals());
    let y = r.center().y + 3.0;
    ui.painter().text(
        egui::pos2(r.left() + 12.0, y),
        Align2::LEFT_CENTER,
        text,
        TextStyle::Small.resolve(ui.style()),
        muted,
    );
    if let Some(side) = side {
        ui.painter().text(
            egui::pos2(r.right() - 12.0, y),
            Align2::RIGHT_CENTER,
            side,
            FontId::monospace(11.0),
            muted,
        );
    }
}

/// `name` with the part matching `text` in semibold, then `folder` weak.
fn matched(ui: &Ui, name: &str, text: &str, folder: Option<&str>) -> LayoutJob {
    let visuals = ui.visuals();
    let body = TextStyle::Body.resolve(ui.style());
    let plain = TextFormat {
        font_id: body.clone(),
        color: visuals.text_color(),
        valign: egui::Align::Center,
        ..Default::default()
    };
    let strong = TextFormat {
        font_id: crate::ui::semibold(body.size),
        color: visuals.strong_text_color(),
        ..plain.clone()
    };
    let mut job = LayoutJob::default();
    match found_at(name, text) {
        Some(r) => {
            job.append(&name[..r.start], 0.0, plain.clone());
            job.append(&name[r.clone()], 0.0, strong);
            job.append(&name[r.end..], 0.0, plain);
        }
        None => job.append(name, 0.0, plain),
    }
    if let Some(folder) = folder {
        job.append(
            folder,
            10.0,
            TextFormat {
                font_id: TextStyle::Small.resolve(ui.style()),
                color: crate::theme::muted(visuals),
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
    }
    job
}

/// One row; true when clicked.
fn item_row(ui: &mut Ui, mut job: LayoutJob, picked: bool) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW), Sense::click());
    let visuals = ui.visuals();
    let fill = if picked {
        crate::theme::pick_fill(visuals)
    } else if response.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 6.0, fill);
    if picked {
        crate::ui::row_mark(ui.painter(), rect, visuals);
    }
    job.wrap = TextWrapping::truncate_at_width(rect.width() - 24.0);
    let galley = ui.painter().layout_job(job);
    let pos = egui::pos2(rect.left() + 12.0, rect.center().y - galley.size().y / 2.0);
    ui.painter().galley(pos, galley, visuals.text_color());
    response.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn names(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn names_starting_with_the_text_come_first() {
        let list = names(&[
            "domain.rs",
            "Cargo.toml",
            "my-main.txt",
            "main.rs",
            "maintenance.xlsx",
            "remain",
        ]);
        let found = best_names(
            list.iter().enumerate().map(|(i, n)| (i, n.as_os_str())),
            "MAIN",
            3,
        );
        let got: Vec<&str> = found.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(got, ["main.rs", "maintenance.xlsx", "my-main.txt"]);
        assert_eq!(found[0].0, 3, "the flat index comes along");
    }

    #[test]
    fn names_outside_ascii_match_too() {
        let list = names(&["Über.txt", "Brücke.md", "plain"]);
        let found = best_names(
            list.iter().enumerate().map(|(i, n)| (i, n.as_os_str())),
            "ü",
            5,
        );
        let got: Vec<&str> = found.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(got, ["Über.txt", "Brücke.md"]);
    }

    #[test]
    fn the_match_is_found_for_bold() {
        assert_eq!(found_at("src-Main.rs", "main"), Some(4..8));
        assert_eq!(found_at("main.rs", ""), None);
        assert_eq!(found_at("notes", "main"), None);
    }

    fn saved_search(text: &str) -> SavedSearch {
        SavedSearch {
            text: text.into(),
            scope: crate::search::Scope::AllDrives,
        }
    }

    #[test]
    fn up_and_down_walk_the_items() {
        let saved = saved_search("c");
        let mut s = Suggest {
            open: true,
            here: vec![("a".into(), "a".into()), ("b".into(), "b".into())],
            saved: vec![saved.clone()],
            ..Suggest::default()
        };
        assert_eq!(s.picked(), None);
        assert_eq!(s.step(1), Some(Item::Here("a".into())));
        assert_eq!(s.step(1), Some(Item::Here("b".into())));
        assert_eq!(s.step(1), Some(Item::Saved(saved.clone())));
        assert_eq!(s.step(1), Some(Item::Saved(saved)), "stays on the last");
        assert_eq!(s.step(-5), None, "off the top: none picked");
        s.close();
        assert!(!s.is_open());
    }

    /// What all drives find goes in above the saved searches: the one picked
    /// stays picked.
    #[test]
    fn a_picked_item_stays_picked_as_others_come_in() {
        let (send, events) = crossbeam_channel::unbounded();
        let saved = saved_search("c");
        let mut s = Suggest {
            open: true,
            here: vec![("a".into(), "a".into())],
            saved: vec![saved.clone()],
            run: Some((SearchRun::for_test(events), Instant::now())),
            ..Suggest::default()
        };
        s.step(1);
        assert_eq!(s.step(1), Some(Item::Saved(saved.clone())));
        let found = crowbar_fs_engine::Entry {
            name: "/elsewhere/c".into(),
            is_dir: false,
            size: 0,
            modified: None,
            hidden: false,
            link: false,
            cloud: false,
            shown: None,
        };
        let batch = SearchEvent::Batch {
            entries: vec![found],
            total: 1,
        };
        send.send(batch).unwrap();
        s.poll();
        assert_eq!(s.items().len(), 3);
        assert_eq!(s.picked(), Some(Item::Saved(saved)));
    }

    /// Types into the drop-down over a folder that is walked, and draws it.
    #[test]
    fn typing_filters_updates_and_draws() {
        use crowbar_fs_engine::Lister;
        let dir = std::env::temp_dir().join(format!("crowbar-suggest-{}", std::process::id()));
        let lister: std::sync::Arc<dyn Lister> =
            std::sync::Arc::from(crowbar_fs_engine::default_lister());
        let searcher = Searcher::start(false, lister, || {});
        let folder = FolderModel::for_test(
            &dir,
            [("a.txt", 10), ("big.txt", 5_000), ("big.png", 9_000)]
                .map(|(name, size)| crowbar_fs_engine::Entry {
                    name: name.into(),
                    is_dir: false,
                    size,
                    modified: None,
                    hidden: false,
                    link: false,
                    cloud: false,
                    shown: None,
                })
                .into(),
        );
        let mut s = Suggest::default();
        let mut type_in = |text: &str| {
            s.update(text, Some(&folder), &[], &searcher, || {});
            // All drives: not this test's.
            s.run = None;
            let here: Vec<String> = s.here.iter().map(|(_, n)| n.clone()).collect();
            let mut drawn = None;
            let ctx = egui::Context::default();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let under = Rect::from_min_size(egui::pos2(300.0, 10.0), Vec2::new(300.0, 32.0));
                drawn = show(ui, under, &mut s, text).1;
            });
            out.textures_delta.clear();
            (here, s.filters.len(), s.problem.is_some(), drawn.is_some())
        };
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(type_in("size:"), (vec![], 4, false, true));
        let (here, _, _, drawn) = type_in("size:>4kb");
        assert_eq!((here.len(), drawn), (2, true));
        assert_eq!(type_in("big ext:png").0, names(&["big.png"]));
        assert_eq!(type_in("size:abc"), (vec![], 0, true, true));
        assert_eq!(type_in("big").0.len(), 2);
    }

    #[test]
    fn filters_come_first_only_while_one_is_typed() {
        let mut s = Suggest {
            open: true,
            here: vec![("size.txt".into(), "size.txt".into())],
            filters: filter_hints::hints("si"),
            ..Suggest::default()
        };
        let filter = Item::Filter("size:".into());
        let here = Item::Here("size.txt".into());
        assert_eq!(s.items(), [here.clone(), filter.clone()]);
        s.filters_first = true;
        assert_eq!(s.items(), [filter, here]);
        // A filter that cannot be read is shown without any match.
        let s = Suggest {
            open: true,
            problem: Some("size:abc: no".into()),
            ..Suggest::default()
        };
        assert!(s.is_open() && s.items().is_empty());
    }
}
