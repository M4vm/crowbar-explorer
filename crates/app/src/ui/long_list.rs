//! Lists too long for one scroll area.
//!
//! egui keeps a scroll position as an `f32` of points. Past some 4 million
//! points (131,072 rows of 32) that has steps of half a point and more, so
//! slow scrolling sticks and rows are drawn next to their place. A long list
//! therefore keeps its position itself, as an `f64`, and gives egui only a
//! part of the list around it, which moves along: positions in it stay small.
//! The scroll bar of all of the list is then a second scroll area, with
//! nothing in it but the bar.

use egui::scroll_area::{DragScroll, ScrollSource};
use egui::{Id, Rect, ScrollArea, Ui, UiBuilder, Vec2};

/// The part given to egui, in points: positions in it are exact to 1/64.
const PART: f64 = 200_000.0;
/// The most points the scroll bar's own area has: more than a screen can
/// tell apart, and few enough for an `f32`.
const BAR: f64 = 1_000_000.0;

/// Where a list was left, kept between frames.
#[derive(Debug, Clone, Copy, Default)]
struct Place {
    /// Points from the top of the list to the top of the view.
    offset: f64,
    /// The first line of the part given to egui.
    base: usize,
    /// The list's lines, and the height of the view, when it was drawn.
    lines: usize,
    height: f32,
}

/// The part of a list egui draws this frame: `lines` lines from line `base`.
/// A short list is one part, scrolled by egui alone.
#[derive(Debug, Clone, Copy)]
pub struct Part {
    pub base: usize,
    pub lines: usize,
    /// Where to scroll the part to; none leaves it where egui has it.
    pub offset: Option<f32>,
    /// Only a part of the list: egui's own scroll bar would be wrong.
    pub long: bool,
    /// Another part than the last time: its first line is another one.
    pub moved: bool,
    id: Id,
    total: usize,
    stride: f64,
}

/// The part of the list `id` to draw. The list has `total` lines, `stride`
/// points apart, and goes to `jump` (points from its top) if there is one.
pub fn part(ui: &mut Ui, id: Id, total: usize, stride: f32, jump: Option<f64>) -> Part {
    let stride = f64::from(stride);
    let last = ui.data(|d| d.get_temp::<Place>(id)).unwrap_or_default();
    let end = (total as f64 * stride - f64::from(last.height)).max(0.0);
    let mut offset = jump.unwrap_or(last.offset);
    let changed = jump.is_some() || last.lines != total;
    if changed {
        offset = offset.clamp(0.0, end);
        // Goes by the last frame's end, and would pull the view back to it.
        ui.spacing_mut().scroll.kinetic.rubber_band = false;
    }
    let most = ((PART / stride) as usize).max(4);
    let long = total > most;
    let mut base = 0;
    if long {
        let line = (offset / stride) as usize;
        base = last.base.min(total - most);
        let early = base > 0 && line < base + most / 4;
        let late = base + most < total && line > base + most / 4 * 3;
        if early || late {
            base = line.saturating_sub(most / 2).min(total - most);
        }
    }
    Part {
        base,
        lines: total.min(most),
        // Left alone, egui has the same offset in a short list.
        offset: (long || changed).then_some((offset - base as f64 * stride) as f32),
        long,
        moved: base != last.base,
        id,
        total,
        stride,
    }
}

impl Part {
    /// Notes where egui left the part: scrolled by `offset`, its view at
    /// `view`. Draws the scroll bar of a long list. Returns how far the
    /// view is from the top of the list.
    pub fn scrolled(&self, ui: &mut Ui, offset: f32, view: Rect) -> f64 {
        let shown = self.base as f64 * self.stride + f64::from(offset);
        let mut offset = shown;
        if self.long {
            if let Some(dragged) = self.bar(ui, shown, view) {
                offset = dragged;
                ui.ctx().request_repaint();
            }
        }
        let place = Place {
            offset,
            base: self.base,
            lines: self.total,
            height: view.height(),
        };
        ui.data_mut(|d| d.insert_temp(self.id, place));
        shown
    }

    /// The bar of the whole list, over the right edge of `view`. Where it
    /// was dragged to, if it was.
    fn bar(&self, ui: &mut Ui, offset: f64, view: Rect) -> Option<f64> {
        let height = f64::from(view.height());
        let list = self.total as f64 * self.stride;
        let area = list.min(BAR);
        let (end, area_end) = (list - height, area - height);
        if end <= 0.0 || area_end <= 0.0 {
            return None;
        }
        let at = (offset / end * area_end).clamp(0.0, area_end) as f32;
        let place = UiBuilder::new()
            .scope_id(self.id.with("bar"))
            .max_rect(view);
        let mut ui = ui.new_child(place);
        // The list has its own.
        ui.spacing_mut().scroll.fade.strength = 0.0;
        let bar = ScrollArea::vertical()
            .auto_shrink(false)
            .min_scrolled_height(0.0)
            .content_margin(0.0)
            .scroll_source(ScrollSource {
                scroll_bar: true,
                drag: DragScroll::Never,
                mouse_wheel: false,
            })
            .vertical_scroll_offset(at)
            .show(&mut ui, |ui| {
                ui.set_min_size(Vec2::new(ui.available_width(), area as f32));
            });
        let now = bar.state.clamped_offset().y;
        // Not what rounding makes of it: a pixel of the bar is far more.
        ((now - at).abs() > 0.5).then(|| f64::from(now) / area_end * end)
    }
}

#[cfg(test)]
mod tests {
    use crate::folder::FolderModel;
    use crate::selection::Selection;
    use crate::ui::table::{self, Marks, Scroll, TableOutput, Viewport};
    use crate::ui::{grid, Art};
    use crowbar_fs_engine::Entry;
    use egui::{Event, Pos2, Vec2};

    const SCREEN: Vec2 = Vec2::new(800.0, 600.0);

    fn folder(rows: usize) -> FolderModel {
        let entry = Entry {
            name: Default::default(),
            is_dir: true,
            size: 0,
            modified: None,
            hidden: false,
            link: false,
            cloud: false,
            shown: None,
        };
        FolderModel::for_test("x".as_ref(), vec![entry; rows])
    }

    /// The list drawn frame by frame, in details or as tiles.
    struct Shown<'a> {
        ctx: egui::Context,
        icons: crate::icons::Icons,
        thumbs: crate::thumbs::Thumbs,
        folder: &'a FolderModel,
        tiles: Option<f32>,
        width: f32,
        time: f64,
        out: TableOutput,
    }

    impl<'a> Shown<'a> {
        fn new(folder: &'a FolderModel, tiles: Option<f32>) -> Self {
            let ctx = egui::Context::default();
            Self {
                icons: crate::icons::Icons::new(&ctx),
                thumbs: crate::thumbs::Thumbs::off(),
                ctx,
                folder,
                tiles,
                width: SCREEN.x,
                time: 0.0,
                out: TableOutput::default(),
            }
        }

        fn frame(&mut self, scroll: Scroll, events: Vec<Event>) {
            self.time += 0.016;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(self.width, SCREEN.y),
                )),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let last = self.out.viewport;
            let (folder, tiles) = (self.folder, self.tiles);
            let (thumbs, icons) = (&mut self.thumbs, &mut self.icons);
            let mut seen = TableOutput::default();
            let mut out = self.ctx.run_ui(input, |ui| {
                let art = Art {
                    thumbs: &mut *thumbs,
                    icons: &mut *icons,
                };
                let (none, marks) = (Selection::default(), Marks::default());
                seen = match tiles {
                    None => table::show(ui, folder, &none, scroll, last, marks, art),
                    Some(edge) => grid::show(ui, folder, &none, scroll, last, marks, art, edge),
                };
            });
            out.textures_delta.clear(); // no GPU here
            self.out = seen;
        }

        fn view(&self) -> Viewport {
            self.out.viewport.expect("rows were drawn")
        }

        /// One more frame, with `event` if there is one.
        fn then(&mut self, event: Option<Event>) {
            self.frame(Scroll::Keep, event.into_iter().collect());
        }

        /// Shows `row`, with the pointer over the list.
        fn at(&mut self, row: usize) {
            let over = Event::PointerMoved(Pos2::new(300.0, 300.0));
            self.frame(Scroll::Top, vec![over]);
            self.then(None);
            self.frame(Scroll::Row(row), vec![]);
            self.then(None);
        }

        /// Whether `row` is drawn, all of it in view.
        fn in_view(&self, row: usize) -> bool {
            let clip = self.out.space.expect("rows were drawn").clip;
            let drawn = self.out.folder_rows.iter().find(|(r, _)| *r == row);
            drawn.is_some_and(|(_, r)| {
                r.top() > clip.top() - 0.6 && r.bottom() < clip.bottom() + 0.6
            })
        }

        /// The rows drawn are next to each other, a row apart.
        fn check_rows(&self) {
            let (rows, view) = (&self.out.folder_rows, self.view());
            assert!(rows.len() > 5);
            for pair in rows.windows(view.columns + 1) {
                let ((above, a), (below, b)) = (pair[0], pair[view.columns]);
                assert_eq!(below, above + view.columns);
                let apart = b.top() - a.top();
                assert!((apart - view.stride).abs() < 0.6, "{apart} apart");
            }
        }
    }

    const VIEWS: [Option<f32>; 2] = [None, Some(96.0)];

    fn wheel(points: f32) -> Event {
        Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, points),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// A window opened to show a file: the preview pane comes with it, and
    /// takes room and columns from the list in the next frame.
    #[test]
    fn a_row_asked_for_in_the_first_frame_is_reached() {
        let folder = folder(61);
        for tiles in VIEWS {
            let mut list = Shown::new(&folder, tiles);
            let scroll = Scroll::Row(60);
            list.frame(scroll, vec![]);
            let again = scroll.again(None, list.out.viewport);
            let before = list.view().table;
            list.width = 420.0;
            list.frame(again, vec![]);
            assert!(tiles.is_some() || list.view().table != before);
            for _ in 0..5 {
                list.then(None);
            }
            assert!(list.in_view(60), "{tiles:?}");
        }
        let there = Shown::new(&folder, None).out.viewport;
        assert!(Scroll::Top.again(there, there) == Scroll::Keep);
    }

    #[test]
    fn small_steps_scroll_near_the_end_of_a_long_list() {
        for rows in [500_000, 2_000_000] {
            let folder = folder(rows);
            for tiles in VIEWS {
                let mut list = Shown::new(&folder, tiles);
                list.at(rows - 100);
                let before = list.view().offset;
                for _ in 0..80 {
                    list.then(Some(wheel(0.5)));
                }
                list.then(None);
                let moved = before - list.view().offset;
                assert!((moved - 40.0).abs() < 1.1, "{rows}, {tiles:?}: {moved}");
                list.check_rows();
            }
        }
    }

    /// The part given to egui moves along: nothing jumps when it does.
    #[test]
    fn scrolling_on_past_a_part_is_smooth() {
        let folder = folder(500_000);
        for tiles in VIEWS {
            let mut list = Shown::new(&folder, tiles);
            list.at(5_000);
            let start = list.view().offset;
            // egui spreads a turn of the wheel over the next frames.
            let turns = std::iter::repeat_n(Some(wheel(-2_000.0)), 200);
            let mut last = start;
            for turn in turns.chain(std::iter::repeat_n(None, 100)) {
                list.then(turn);
                list.check_rows();
                let step = list.view().offset - last;
                assert!((-1.1..4_000.0).contains(&step), "{tiles:?}: {step}");
                last += step;
            }
            let moved = last - start;
            assert!((moved - 400_000.0).abs() < 2.0, "{tiles:?}: {moved}");
        }
    }

    #[test]
    fn the_keyboard_walks_a_long_list() {
        let rows = 2_000_000;
        let folder = folder(rows);
        for tiles in VIEWS {
            let mut list = Shown::new(&folder, tiles);
            list.at(rows - 1);
            assert!(list.in_view(rows - 1), "{tiles:?}");
            // Up, one at a time; then Page Up, Home and End.
            let page = list.out.page_rows;
            let singles = (1..60).map(|n| rows - 1 - n);
            for row in singles.chain([rows - 60 - page, 0, rows - 1, 1_000_000]) {
                list.frame(Scroll::Row(row), vec![]);
                assert!(list.in_view(row), "{tiles:?}: {row}");
                list.check_rows();
            }
        }
    }

    #[test]
    fn the_bar_goes_from_end_to_end_of_a_long_list() {
        let rows = 2_000_000;
        let folder = folder(rows);
        for tiles in VIEWS {
            let mut list = Shown::new(&folder, tiles);
            list.at(0);
            let clip = list.out.space.unwrap().clip;
            let on_bar = |y: f32| Pos2::new(SCREEN.x - 4.0, y);
            let press = |pressed, y| Event::PointerButton {
                pos: on_bar(y),
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let middle = clip.center().y;
            list.then(Some(Event::PointerMoved(on_bar(middle))));
            list.then(None);
            list.then(Some(press(true, middle)));
            list.then(None);
            list.then(None);
            let lines = (rows / list.view().columns) as f64;
            let share = |list: &Shown| list.view().offset / f64::from(list.view().stride) / lines;
            assert!((share(&list) - 0.5).abs() < 0.01, "{}", share(&list));
            // Held still, the list stays.
            let held = list.view().offset;
            list.then(None);
            assert_eq!(list.view().offset, held);
            for y in [clip.bottom() - 60.0, clip.bottom() + 30.0] {
                list.then(Some(Event::PointerMoved(on_bar(y))));
            }
            list.then(None);
            assert!(list.in_view(rows - 1), "{tiles:?}");
            list.then(Some(press(false, clip.bottom() + 30.0)));
            list.then(Some(Event::PointerMoved(Pos2::new(300.0, 300.0))));
            // From there the wheel goes on.
            let end = list.view().offset;
            list.then(Some(wheel(3.0)));
            list.then(None);
            assert!((end - list.view().offset - 3.0).abs() < 1.1, "{tiles:?}");
        }
    }

    #[test]
    fn a_frame_draws_as_few_rows_however_long_the_list() {
        for tiles in VIEWS {
            let drawn = [1_000, 500_000].map(|rows| {
                let folder = folder(rows);
                let mut list = Shown::new(&folder, tiles);
                list.at(rows / 2);
                list.out.folder_rows.len()
            });
            assert!(drawn[0].abs_diff(drawn[1]) <= 10, "{tiles:?}: {drawn:?}");
        }
    }

    /// A refresh or the quick filter leaves fewer rows, then all again.
    #[test]
    fn a_list_that_gets_short_shows_its_end() {
        let (long, short) = (folder(500_000), folder(3_000));
        for tiles in VIEWS {
            let mut list = Shown::new(&long, tiles);
            list.at(400_000);
            list.folder = &short;
            list.then(None);
            list.then(None);
            assert!(list.in_view(2_999), "{tiles:?}");
            let at = list.view().offset;
            list.folder = &long;
            list.then(None);
            assert!((list.view().offset - at).abs() < 1.1, "{tiles:?}");
            // Long again and somewhere else in it, in the same frame.
            for (list_of, row) in [(&short, 10), (&long, 300_000), (&short, 2_000)] {
                list.folder = list_of;
                list.frame(Scroll::Row(row), vec![]);
                assert!(list.in_view(row), "{tiles:?}: {row}");
                list.then(None);
                assert!(list.in_view(row), "{tiles:?}: {row} and then");
            }
        }
    }
}
