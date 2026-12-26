//! The details table. Only the visible rows are built each frame.

use crate::folder::FolderModel;
use crate::format;
use crate::selection::{Mods, Selection};
use crate::sort::{self, SortKey};
use crate::ui::grid;
use crate::ui::long_list;
use crate::ui::rename::{Rename, RenameEnd};
use crate::ui::Art;
use crowbar_fs_engine::Entry;
use egui::scroll_area::ScrollBarVisibility;
use egui::{Align, Color32, Layout, Pos2, Rect, Sense, Stroke, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

const COLUMNS: [(sort::Column, &str); 4] = [
    (sort::Column::Name, "Name"),
    (sort::Column::Modified, "Date modified"),
    (sort::Column::Type, "Type"),
    (sort::Column::Size, "Size"),
];

/// Search results add where each item is.
const RESULT_COLUMNS: [(sort::Column, &str); 5] = [
    (sort::Column::Name, "Name"),
    (sort::Column::Folder, "Folder"),
    (sort::Column::Modified, "Date modified"),
    (sort::Column::Type, "Type"),
    (sort::Column::Size, "Size"),
];

/// Each column's width when it first shows (Name takes what is left).
fn base_width(column: sort::Column) -> f32 {
    match column {
        sort::Column::Name => 180.0,
        sort::Column::Folder => 260.0,
        sort::Column::Modified => 150.0,
        sort::Column::Type => 130.0,
        // Room for the folder-size gauge beside the figure.
        sort::Column::Size => 170.0,
        // Not a column: a sort order only.
        sort::Column::Relevance => 100.0,
    }
}

/// The narrowest a column may be dragged.
fn min_width(column: sort::Column) -> f32 {
    match column {
        sort::Column::Name => 100.0,
        sort::Column::Size => 90.0,
        _ => 60.0,
    }
}

/// Each column's first width and the widest it may be now, for columns
/// sharing `budget` points. The last column takes what is left, so the
/// others are capped to leave it its minimum, going by their widths last
/// frame (`last`); with none yet, Name starts with the room the others'
/// first widths leave.
fn column_limits(columns: &[sort::Column], budget: f32, last: Option<&[f32]>) -> Vec<(f32, f32)> {
    let Some((&tail, head)) = columns.split_last() else {
        return Vec::new();
    };
    let others_first: f32 = columns
        .iter()
        .filter(|&&c| c != sort::Column::Name)
        .map(|&c| base_width(c))
        .sum();
    head.iter()
        .enumerate()
        .map(|(i, &column)| {
            let initial = if column == sort::Column::Name {
                (budget - others_first).max(base_width(column))
            } else {
                base_width(column)
            };
            // What the other dragged columns take, at least their minimum.
            let others: f32 = head
                .iter()
                .enumerate()
                .filter(|&(j, _)| j != i)
                .map(|(j, &c)| {
                    let w = last
                        .and_then(|w| w.get(j).copied())
                        .unwrap_or(base_width(c));
                    w.max(min_width(c))
                })
                .sum();
            let max = (budget - others - min_width(tail)).max(min_width(column));
            (initial.min(max), max)
        })
        .collect()
}

/// The columns shown in a list `width` wide: a narrow list drops Type, then
/// Date modified, then Folder, so Name and Size always show.
fn visible_columns(results: bool, width: f32) -> Vec<(sort::Column, &'static str)> {
    let mut shown: Vec<_> = if results {
        RESULT_COLUMNS.to_vec()
    } else {
        COLUMNS.to_vec()
    };
    // Each column's own gap, and the scroll bar.
    let needed = |shown: &[(sort::Column, &str)]| {
        shown.iter().map(|&(c, _)| base_width(c) + 8.0).sum::<f32>() + 16.0
    };
    for drop in [
        sort::Column::Type,
        sort::Column::Modified,
        sort::Column::Folder,
    ] {
        if needed(&shown) <= width {
            break;
        }
        shown.retain(|&(c, _)| c != drop);
    }
    shown
}

/// What the user did in the table this frame.
#[derive(Default)]
pub struct TableOutput {
    /// A header was clicked.
    pub sort_clicked: Option<sort::Column>,
    /// A row was clicked: its display row and the modifiers held.
    pub clicked: Option<(usize, Mods)>,
    /// A row was double-clicked: its flat entry index.
    pub activated: Option<usize>,
    /// A row was right-clicked: its display row.
    pub menu_on: Option<usize>,
    /// A row was middle-clicked: its flat entry index (a folder opens in
    /// a new tab).
    pub middle_on: Option<usize>,
    /// A drag started on a row with the left button: its display row.
    pub drag_from: Option<usize>,
    /// The folder rows drawn this frame (flat index, window points), where
    /// a drop goes into that folder.
    pub folder_rows: Vec<(usize, Rect)>,
    /// Where the focused row was drawn (window points), for a keyboard menu.
    pub focus_rect: Option<Rect>,
    /// How many rows fit in the visible area (for PgUp/PgDn).
    pub page_rows: usize,
    /// Where the rows were drawn this frame, measured from the rows themselves.
    pub viewport: Option<Viewport>,
    /// The rename field closed.
    pub rename_end: Option<RenameEnd>,
    /// Items per row: 1 in the table, the tiles across in the grid.
    pub columns: usize,
    /// The items drawn (grid only: they get thumbnails).
    pub visible: std::ops::Range<usize>,
    /// The thumbnail size the grid asked for, in pixels.
    pub thumb_edge: u32,
    /// Where the items lie, for a selection box.
    pub space: Option<crate::ui::marquee::Space>,
    /// A left-button drag started on a row away from its name (details):
    /// a selection box, as in Explorer, not a drag of the files.
    pub box_start: bool,
}

/// Per-row state from the file commands.
#[derive(Default)]
pub struct Marks<'a> {
    /// Cut items, drawn dimmed.
    pub cut: Option<&'a Selection>,
    /// The row whose name is being edited.
    pub rename: Option<&'a mut Rename>,
    /// The folder row a drag would drop into, highlighted.
    pub drop_on: Option<usize>,
}

/// The body's scroll position, as drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// Scroll offset of the body, in points. Exact in the longest lists: an
    /// `f32` is not (see [`crate::ui::long_list`]).
    pub offset: f64,
    /// Visible height of the body, in points.
    pub height: f32,
    /// Distance between the tops of two rows, in points.
    pub stride: f32,
    /// Items per row (1 in the table).
    pub columns: usize,
    /// Which table was drawn: of search results or not, and how many columns
    /// it showed. `None` in the grid.
    pub table: Option<(bool, usize)>,
}

impl Viewport {
    /// The offset that shows `row` while scrolling as little as possible, or
    /// `None` if it is already fully visible.
    pub fn offset_to_show(&self, row: usize) -> Option<f64> {
        let (stride, height) = (f64::from(self.stride), f64::from(self.height));
        let top = (row / self.columns.max(1)) as f64 * stride;
        let bottom = top + stride;
        if top < self.offset {
            Some(top)
        } else if bottom > self.offset + height {
            Some(bottom - height)
        } else {
            None
        }
    }
}

/// Where the table should scroll this frame.
#[derive(Clone, Copy, PartialEq)]
pub enum Scroll {
    Keep,
    /// A new folder was opened.
    Top,
    /// This exact offset, in points (a refresh keeps the same rows in view).
    Offset(f64),
    /// Just enough to show this display row (the keyboard moved the focus).
    Row(usize),
    /// This display row at the top (the view changed: keep the same items).
    Anchor(usize),
}

impl Scroll {
    /// What to ask for in the next frame too, after one that started with
    /// the list at `last` and left it at `now`. A list never drawn before has
    /// no height yet, so egui scrolls to the row over some frames; if the
    /// columns change meanwhile (the preview pane shows what was selected),
    /// that is another table to egui, and the row is never reached.
    pub fn again(self, last: Option<Viewport>, now: Option<Viewport>) -> Scroll {
        match self {
            Scroll::Row(_) if last.is_none() && now.is_some() => self,
            _ => Scroll::Keep,
        }
    }

    /// This, but with display row `row` in view too.
    pub fn with_row(self, row: usize, last: Option<Viewport>) -> Scroll {
        match (self, last) {
            (Scroll::Offset(offset), Some(v)) => {
                let v = Viewport { offset, ..v };
                Scroll::Offset(v.offset_to_show(row).unwrap_or(offset))
            }
            _ => Scroll::Row(row),
        }
    }
}

/// Draws the table for `folder` with `selection` highlighted. `last` is the
/// viewport the previous frame measured, used to scroll to a row.
pub fn show(
    ui: &mut Ui,
    folder: &FolderModel,
    selection: &Selection,
    scroll: Scroll,
    last: Option<Viewport>,
    mut marks: Marks<'_>,
    art: Art<'_>,
) -> TableOutput {
    // Rows on the 4 grid: 32, the default for a list read all day.
    let row_height = 32.0;
    let icon_pt = ui.text_style_height(&egui::TextStyle::Body);
    let icon_px = icon_pt * ui.ctx().pixels_per_point();
    let thumb_size = grid::thumb_edge(icon_px);
    // Folder sizes from the index: totals and bars instead of nothing.
    let totals = folder.totals();
    let icon_size = crate::icons::Size::for_px(icon_px);
    let visuals = ui.visuals().clone();
    let mut first_drawn = usize::MAX;
    let mut last_drawn = 0;
    let mut field_drawn = false;
    let key = folder.sort_key();
    let results = folder.is_results();
    let columns = visible_columns(results, ui.available_width());
    let showing = |column: sort::Column| columns.iter().any(|&(c, _)| c == column);
    let (show_folder, show_date, show_type) = (
        showing(sort::Column::Folder),
        showing(sort::Column::Modified),
        showing(sort::Column::Type),
    );
    let drop_on = marks.drop_on;
    let mut out = TableOutput {
        columns: 1,
        thumb_edge: thumb_size,
        ..TableOutput::default()
    };
    let mods = click_mods(ui);
    let focus = selection.focus();
    let focus_stroke = Stroke::new(1.0, crate::theme::muted(ui.visuals()));
    out.page_rows = match last {
        Some(v) => (v.height / v.stride) as usize,
        // Not drawn yet: estimate, leaving out the header row.
        None => ((ui.available_height() / row_height) as usize).saturating_sub(2),
    }
    .max(1);
    // Selectable labels would swallow clicks meant for rows and headers.
    ui.style_mut().interaction.selectable_labels = false;
    // A thin line under each row (painted here, so a row's stride stays its
    // height), as in the reference look; no stripes.
    ui.visuals_mut().table.row_stroke = Stroke::NONE;
    // Column edges show only under the pointer, where they can be dragged.
    ui.visuals_mut().widgets.noninteractive.bg_stroke.color = Color32::TRANSPARENT;
    let style = &ui.visuals().table;
    let margin = style.cell_margin;
    let stride = row_height + margin.sum().y + style.row_stroke.width;
    let lines = ui.painter().clone();
    let accent = crate::theme::accent(&visuals);
    let muted = crate::theme::muted(&visuals);
    let figures = egui::FontId::monospace(12.0);
    let row_line = Stroke::new(1.0, crate::theme::row_line(&visuals));
    let header_line = Stroke::new(1.0, crate::theme::control_line(&visuals));
    let half_gap = ui.spacing().item_spacing.x / 2.0;
    // Results and folders remember their column widths apart, and apart
    // for each set of columns a width shows.
    let salt = format!(
        "{} {}",
        if results { "results" } else { "details" },
        columns.len()
    );
    let width_id = ui.scope_id().with(("crowbar column widths", &salt));
    let last_widths: Option<Vec<f32>> = ui
        .data(|d| d.get_temp::<Vec<f32>>(width_id))
        .filter(|w| w.len() == columns.len());
    let kinds: Vec<sort::Column> = columns.iter().map(|&(c, _)| c).collect();
    let budget = ui.available_width() - ui.spacing().item_spacing.x * columns.len() as f32 - 8.0;
    let limits = column_limits(&kinds, budget, last_widths.as_deref());
    let ctx = ui.ctx().clone();
    // Each set of columns is a table of its own to egui, with its own scroll
    // position. When the width changes the set (the preview pane narrows when
    // something is selected), the new one goes on where the old one was.
    let shown = (results, columns.len());
    let mut jump = last
        .filter(|v| v.table.is_some_and(|t| t.0 == results && t != shown))
        .map(|v| v.offset);
    let mut to_row = None;
    match scroll {
        Scroll::Keep => {}
        Scroll::Top => jump = Some(0.0),
        Scroll::Offset(offset) => jump = Some(offset),
        Scroll::Anchor(row) => to_row = Some((row, Some(Align::TOP))),
        // Set the offset directly. egui's animated scroll_to_row overshoots
        // when asked again before its animation ends (key repeat, typing).
        Scroll::Row(row) => match last.filter(|v| v.columns == 1) {
            Some(v) => jump = v.offset_to_show(row).or(jump),
            None => to_row = Some((row, None)),
        },
    }
    let list_id = width_id.with("list");
    let mut part = long_list::part(ui, list_id, folder.len(), stride, jump);
    if let Some((row, _)) = to_row.filter(|_| part.long) {
        // egui finds only the rows of the part it is given.
        let top = row as f64 * f64::from(stride);
        part = long_list::part(ui, list_id, folder.len(), stride, Some(top));
    }
    let mut table = TableBuilder::new(ui);
    if let Some((row, align)) = to_row.filter(|_| !part.long) {
        table = table.scroll_to_row(row, align);
    }
    if let Some(offset) = part.offset {
        table = table.vertical_scroll_offset(offset);
    }
    if part.long {
        table = table.scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden);
    }
    table = table
        .id_salt(salt)
        .striped(false)
        .resizable(true)
        // Clicks only, not FOCUSABLE (which Sense::click() adds): egui keeps
        // every focusable widget's Id in a cache that only arrow-key focus
        // moves prune, so focusable cells grew it by 4 entries per row ever
        // drawn (memory, and a multi-ms frame at each rehash). Keyboard
        // selection is ours (`selection_keys`), not egui focus. Drags start
        // a drag and drop of the selection.
        .sense(Sense::CLICK | Sense::DRAG)
        .cell_layout(Layout::left_to_right(Align::Center));
    // Every column but the last is dragged by its right edge, which then
    // follows the pointer; the last one (Size) takes the room left. Each is
    // capped every frame by the widths the others had last frame, so Size
    // stays in view however wide a column is dragged or however narrow the
    // window gets. (Name used to take the room left instead: dragging
    // another column's edge then shrank Name by as much, the edge stayed
    // put, and the column grew every frame while the button was held.)
    // `limits` has one entry per dragged column: all but the last.
    for (i, &(column, _)) in columns.iter().enumerate() {
        table = table.column(match limits.get(i) {
            Some(&(initial, max)) => Column::initial(initial)
                .range(min_width(column)..=max)
                .clip(true)
                .resizable(true),
            None => Column::remainder().at_least(min_width(column)).clip(true),
        });
    }
    let body = table
        .header(row_height, |mut header| {
            for &(column, title) in &columns {
                let (_, response) = header.col(|ui| {
                    let cell = ui.max_rect().expand2(Vec2::new(half_gap, 0.0));
                    lines.hline(cell.x_range(), cell.bottom() + 2.0, header_line);
                    header_cell(ui, column, title, key);
                });
                if response.clicked() {
                    out.sort_clicked = Some(column);
                }
            }
        })
        .body(|mut body| {
            // The rows' visible part. Not a cell's clip: each is its own.
            let body_clip = body.ui_mut().clip_rect();
            let widths = body.widths().to_vec();
            ctx.data_mut(|d| d.insert_temp(width_id, widths));
            body.rows(row_height, part.lines, |mut row| {
                let index = part.base + row.index();
                let Some((flat, entry)) = folder.row(index) else {
                    return;
                };
                first_drawn = first_drawn.min(index);
                last_drawn = last_drawn.max(index + 1);
                let selected = selection.contains(flat) || drop_on == Some(flat);
                row.set_selected(selected);
                // The icon and name: a drag from there moves the files.
                let mut name_rect = Rect::NOTHING;
                let mut renaming = marks.rename.as_deref_mut().filter(|r| r.flat == flat);
                let dimmed = entry.hidden || marks.cut.is_some_and(|cut| cut.contains(flat));
                // The focus ring only where the fill does not already show it.
                let ringed = focus == Some(flat) && !selection.contains(flat);
                // Where the row is now: its response has the last frame's
                // place, and none for a row that was not drawn then.
                let place = std::cell::Cell::new(Rect::NOTHING);
                let edges = |ui: &Ui, first: bool, last: bool| {
                    place.set(place.get().union(ui.max_rect() + margin));
                    if ringed {
                        paint_focus_edges(ui, focus_stroke, first, last);
                    }
                };
                row.col(|ui| {
                    edges(ui, true, false);
                    let (square, _) = ui.allocate_exact_size(Vec2::splat(icon_pt), Sense::hover());
                    let thumb =
                        grid::request(folder, entry, thumb_size).and_then(|r| art.thumbs.get(&r));
                    let icon = match thumb {
                        Some(_) => None,
                        None => art.icons.get(folder, entry, icon_size),
                    };
                    let look = grid::Look {
                        thumb,
                        icon,
                        is_dir: entry.is_dir,
                        asked: thumb_size,
                        dimmed,
                    };
                    grid::paint_picture(ui, square, look, &visuals, false);
                    match renaming.as_deref_mut() {
                        Some(rename) => {
                            field_drawn = true;
                            if let Some(end) = rename.show(ui, index) {
                                out.rename_end = Some(end);
                            }
                        }
                        None => name_rect = square.union(name_label(ui, entry, dimmed)),
                    }
                });
                if show_folder {
                    row.col(|ui| {
                        edges(ui, false, false);
                        // Display only, like the name.
                        let folder = crate::search::parent(&entry.name).to_string_lossy();
                        ui.add(
                            egui::Label::new(egui::RichText::new(folder).color(muted)).truncate(),
                        );
                    });
                }
                if show_date {
                    row.col(|ui| {
                        edges(ui, false, false);
                        let date = egui::RichText::new(format::modified(entry))
                            .font(figures.clone())
                            .color(visuals.weak_text_color());
                        ui.label(date);
                    });
                }
                if show_type {
                    row.col(|ui| {
                        edges(ui, false, false);
                        let kind = egui::RichText::new(format::type_name(entry))
                            .color(visuals.weak_text_color());
                        ui.add(egui::Label::new(kind).truncate());
                    });
                }
                row.col(|ui| {
                    edges(ui, false, true);
                    let figure = |text: String| {
                        egui::RichText::new(text)
                            .font(figures.clone())
                            .color(visuals.weak_text_color())
                    };
                    match totals.filter(|_| entry.is_dir && folder.size_known(entry)) {
                        Some(t) => {
                            let surface = if selected {
                                visuals.selection.bg_fill
                            } else {
                                crate::theme::content_fill(&visuals)
                            };
                            size_gauge(ui, entry.size, t.largest, surface);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(figure(format::total(entry.size)));
                            });
                        }
                        None if entry.is_dir || !folder.size_known(entry) => {}
                        None => {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(figure(format::total(entry.size)));
                            });
                        }
                    }
                });
                let response = row.response();
                // The first row actually laid out tells where the body is.
                let rect = place.get();
                let body = lines.with_clip_rect(body_clip);
                body.hline(rect.x_range(), rect.bottom() - 0.5, row_line);
                if selected {
                    // The selection's mark: the one accent in the list.
                    let mark = Rect::from_min_size(
                        Pos2::new(rect.left(), rect.center().y - 8.0),
                        Vec2::new(3.0, 16.0),
                    );
                    body.rect_filled(mark, 1.5, accent);
                }
                if out.space.is_none() && rect.is_finite() {
                    out.space = Some(crate::ui::marquee::Space {
                        origin: rect.left_top(),
                        above: index as f64 * f64::from(stride),
                        clip: body_clip,
                        kind: crate::ui::marquee::Kind::Rows { stride },
                        items: folder.len(),
                    });
                }
                if out.viewport.is_none() && rect.is_finite() {
                    let clip = body_clip;
                    out.viewport = Some(Viewport {
                        offset: index as f64 * f64::from(stride)
                            + f64::from(clip.top() - rect.top()),
                        height: clip.height(),
                        stride,
                        columns: 1,
                        table: Some(shown),
                    });
                }
                if entry.is_dir && rect.is_finite() {
                    out.folder_rows.push((flat, rect));
                }
                if focus == Some(flat) && rect.is_finite() {
                    out.focus_rect = Some(rect);
                }
                // egui knows a row by its place in the part: what it says of
                // it now was another row's.
                if part.moved {
                    return;
                }
                // The rename field takes its own clicks.
                if response.clicked() && renaming.is_none() {
                    out.clicked = Some((index, mods));
                }
                if response.double_clicked() && renaming.is_none() {
                    out.activated = Some(flat);
                }
                if response.secondary_clicked() && renaming.is_none() {
                    out.menu_on = Some(index);
                }
                if response.middle_clicked() && renaming.is_none() {
                    out.middle_on = Some(flat);
                }
                if response.drag_started_by(egui::PointerButton::Primary) && renaming.is_none() {
                    let pressed = ui_press_origin(&response);
                    if pressed.is_some_and(|p| name_rect.contains(p)) {
                        out.drag_from = Some(index);
                    } else {
                        out.box_start = true;
                    }
                }
            });
        });
    part.scrolled(ui, body.state.unclamped_offset().y, body.inner_rect);
    if first_drawn < last_drawn {
        out.visible = first_drawn..last_drawn;
    }
    if !field_drawn {
        out.rename_end = marks.rename.and_then(|r| r.undrawn());
    }
    out
}

/// The modifiers held at the last click itself, not at the end of the
/// frame: a quick Shift-click can press and release Shift within one frame.
pub(crate) fn click_mods(ui: &Ui) -> Mods {
    let modifiers = ui.input(|i| {
        i.events
            .iter()
            .rev()
            .find_map(|e| match e {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                    ..
                } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or(i.modifiers)
    });
    Mods {
        ctrl: modifiers.command,
        shift: modifiers.shift,
    }
}

/// The focused row's outline, drawn one cell at a time so each piece is
/// clipped like its cell: top and bottom everywhere, left and right at the ends.
/// The folder's gauge, left of its size: as full as `size` is against the
/// `largest` folder here, so the folders' sizes read at a glance.
fn size_gauge(ui: &Ui, size: u64, largest: u64, surface: Color32) {
    if largest == 0 {
        return;
    }
    let cell = ui.max_rect();
    let share = (size as f64 / largest as f64).clamp(0.0, 1.0) as f32;
    // Room on the right for the size itself ("999 MB").
    let width = (cell.width() - 76.0).min(96.0);
    if width < 24.0 {
        return;
    }
    let bar = Rect::from_min_size(
        Pos2::new(cell.left(), cell.center().y - 2.0),
        Vec2::new(width, 4.0),
    );
    let visuals = ui.visuals();
    let track = crate::theme::control_line(visuals).gamma_multiply(0.5);
    crate::ui::gauge(
        ui.painter(),
        bar,
        share,
        crate::theme::bar_fill(visuals),
        track,
        surface,
    );
}

fn paint_focus_edges(ui: &Ui, stroke: Stroke, first: bool, last: bool) {
    let rect = ui
        .max_rect()
        .expand2(Vec2::new(ui.spacing().item_spacing.x / 2.0, 0.0));
    let r = rect.shrink(0.5);
    let p = ui.painter();
    p.hline(rect.x_range(), r.top(), stroke);
    p.hline(rect.x_range(), r.bottom(), stroke);
    if first {
        p.vline(r.left(), rect.y_range(), stroke);
    }
    if last {
        p.vline(r.right(), rect.y_range(), stroke);
    }
}

/// Header title, right-aligned for Size, with an arrow on the sorted column.
fn header_cell(ui: &mut Ui, column: sort::Column, title: &str, key: SortKey) {
    let layout = if column == sort::Column::Size {
        Layout::right_to_left(Align::Center)
    } else {
        Layout::left_to_right(Align::Center)
    };
    ui.with_layout(layout, |ui| {
        let muted = crate::theme::muted(ui.visuals());
        ui.label(
            egui::RichText::new(title)
                .text_style(egui::TextStyle::Small)
                .color(muted),
        );
        if key.column == column {
            let size = Vec2::new(10.0, ui.text_style_height(&egui::TextStyle::Body));
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            paint_arrow(ui, rect, key.ascending);
        }
    });
}

/// A small filled triangle: up for ascending, down for descending.
fn paint_arrow(ui: &Ui, rect: Rect, ascending: bool) {
    let c = rect.center();
    let (w, h) = (4.0, 3.0);
    let points = if ascending {
        vec![
            Pos2::new(c.x - w, c.y + h),
            Pos2::new(c.x + w, c.y + h),
            Pos2::new(c.x, c.y - h),
        ]
    } else {
        vec![
            Pos2::new(c.x - w, c.y - h),
            Pos2::new(c.x + w, c.y - h),
            Pos2::new(c.x, c.y + h),
        ]
    };
    let color = crate::theme::muted(ui.visuals());
    ui.painter()
        .add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
}

/// The name, dimmed for hidden and cut items.
/// Draws the name; where it went.
fn name_label(ui: &mut Ui, entry: &Entry, dimmed: bool) -> Rect {
    // Display only: the OsString in `entry` is what navigation uses.
    let name = crate::search::leaf(&entry.name);
    let label = egui::Label::new(name.to_string_lossy()).truncate();
    if dimmed {
        ui.add_enabled(false, label).rect
    } else {
        ui.add(label).rect
    }
}

/// Where the button went down for the drag `response` started.
fn ui_press_origin(response: &egui::Response) -> Option<Pos2> {
    response.ctx.input(|i| i.pointer.press_origin())
}

/// An outline folder or page filling `rect` as an icon would, while the
/// shell's icon is being made (and on systems without one).
pub(crate) fn paint_icon(ui: &Ui, rect: Rect, is_dir: bool, color: Color32) {
    let side = rect.width();
    let stroke = Stroke::new((side * 0.03).max(1.2), color);
    let at = |x: f32, y: f32| rect.min + Vec2::new(x, y) * side;
    let closed = |points: Vec<Pos2>| {
        ui.painter().add(egui::Shape::closed_line(points, stroke));
    };
    if is_dir {
        // The tab, then the body.
        closed(vec![
            at(0.08, 0.17),
            at(0.38, 0.17),
            at(0.48, 0.29),
            at(0.92, 0.29),
            at(0.92, 0.83),
            at(0.08, 0.83),
        ]);
    } else {
        // A page, its top right corner folded.
        closed(vec![
            at(0.18, 0.08),
            at(0.58, 0.08),
            at(0.82, 0.32),
            at(0.82, 0.92),
            at(0.18, 0.92),
        ]);
        let fold = vec![at(0.58, 0.08), at(0.58, 0.32), at(0.82, 0.32)];
        ui.painter().add(egui::Shape::line(fold, stroke));
    }
}

#[cfg(test)]
mod column_tests {
    use super::*;

    #[test]
    fn dragged_columns_always_leave_size_in_view() {
        use sort::Column::{Modified, Name, Size, Type};
        let cols = [Name, Modified, Type, Size];
        // First show, 800 points: Name gets what the others leave.
        let first = column_limits(&cols, 800.0, None);
        assert_eq!(first[0].0, 800.0 - (150.0 + 130.0 + 170.0));
        assert_eq!(first.len(), 3);
        // Name dragged wide: capped so Size keeps its 90 points.
        let limits = column_limits(&cols, 800.0, Some(&[600.0, 150.0, 130.0, 90.0]));
        assert_eq!(limits[0].1, 800.0 - 150.0 - 130.0 - 90.0);
        // The window narrowed below what the columns had: each cap stays at
        // least the column's minimum.
        let narrow = column_limits(&cols, 300.0, Some(&[400.0, 150.0, 130.0, 90.0]));
        assert!(narrow.iter().zip(&cols).all(|(l, &c)| l.1 >= min_width(c)));
    }

    fn names(results: bool, width: f32) -> Vec<&'static str> {
        visible_columns(results, width)
            .into_iter()
            .map(|(_, n)| n)
            .collect()
    }

    #[test]
    fn wide_lists_show_every_column() {
        assert_eq!(names(false, 1000.0).len(), 4);
        assert_eq!(names(true, 1200.0).len(), 5);
    }

    #[test]
    fn narrow_lists_drop_type_then_date() {
        assert_eq!(names(false, 600.0), ["Name", "Date modified", "Size"]);
        assert_eq!(names(false, 400.0), ["Name", "Size"]);
        // Never fewer than Name and Size.
        assert_eq!(names(false, 100.0), ["Name", "Size"]);
    }

    #[test]
    fn narrow_results_keep_the_folder_longest() {
        assert_eq!(
            names(true, 850.0),
            ["Name", "Folder", "Date modified", "Size"]
        );
        assert_eq!(names(true, 650.0), ["Name", "Folder", "Size"]);
        assert_eq!(names(true, 300.0), ["Name", "Size"]);
    }
}
