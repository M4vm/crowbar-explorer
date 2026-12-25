//! The thumbnail grid. Only the visible rows of tiles are built each frame;
//! it answers with the same [`TableOutput`] as the details table, so every
//! file command works the same in both.

use crate::folder::FolderModel;
use crate::icons;
use crate::selection::Selection;
use crate::thumbs::Shown;
use crate::ui::long_list;
use crate::ui::table::{click_mods, paint_icon, Marks, Scroll, TableOutput, Viewport};
use crate::ui::Art;
use crowbar_fs_engine::Entry;
use crowbar_thumbs::Request;
use egui::scroll_area::ScrollBarVisibility;
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{Align, Color32, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2};

/// Tile sizes (the picture's square, in points) that Ctrl+scroll steps through.
pub const EDGES: [f32; 8] = [48.0, 64.0, 80.0, 96.0, 128.0, 160.0, 192.0, 256.0];
/// Explorer's "Large icons".
pub const LARGE: f32 = 96.0;
pub const EXTRA_LARGE: f32 = 256.0;
pub const MEDIUM: f32 = 48.0;

/// Space around the picture inside a tile, and between tiles.
const PAD: f32 = 6.0;
const GAP: f32 = 4.0;

/// Where tiles go for one width and tile size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub edge: f32,
    pub tile: Vec2,
    pub columns: usize,
    /// Text lines under the picture.
    pub lines: usize,
}

impl Layout {
    pub fn new(width: f32, edge: f32, line_height: f32) -> Self {
        let lines = 2;
        let tile = Vec2::new(
            (edge + 2.0 * PAD).max(84.0),
            edge + 3.0 * PAD + lines as f32 * line_height,
        );
        let columns = (((width + GAP) / (tile.x + GAP)).floor() as usize).max(1);
        Self {
            edge,
            tile,
            columns,
            lines,
        }
    }

    /// Distance between the tops of two rows.
    pub fn stride(&self) -> f32 {
        self.tile.y + GAP
    }

    pub fn rows(&self, items: usize) -> usize {
        items.div_ceil(self.columns)
    }

    /// Tile `item`'s rectangle, from the content's top-left corner.
    pub fn rect(&self, origin: Pos2, item: usize) -> Rect {
        let (row, col) = (item / self.columns, item % self.columns);
        let min = origin + Vec2::new(col as f32 * (self.tile.x + GAP), row as f32 * self.stride());
        Rect::from_min_size(min, self.tile)
    }

    /// Items in rows overlapping `top..bottom` (content coordinates).
    pub fn items_between(&self, top: f32, bottom: f32, items: usize) -> std::ops::Range<usize> {
        let first = ((top.max(0.0) / self.stride()).floor() as usize) * self.columns;
        let last = ((bottom.max(0.0) / self.stride()).ceil() as usize) * self.columns;
        first.min(items)..last.min(items)
    }
}

/// The cache size to ask for, for tiles of `edge_px` physical pixels: the
/// smallest that is not scaled up, else the largest.
pub fn thumb_edge(edge_px: f32) -> u32 {
    let sizes = crowbar_thumbs::cache::SIZES;
    sizes
        .iter()
        .copied()
        .find(|&s| s as f32 >= edge_px)
        .unwrap_or(sizes[sizes.len() - 1])
}

/// The request for `entry`'s thumbnail, or `None` for folders, and for search
/// results whose size and date are still to come: with those the request is
/// another one, and the picture would be made twice.
pub fn request(folder: &FolderModel, entry: &Entry, edge: u32) -> Option<Request> {
    (!entry.is_dir && !folder.awaits_details(entry))
        .then(|| Request::new(folder.path(), entry, edge))
}

/// Draws the grid for `folder`, tiles `edge` points square.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    folder: &FolderModel,
    selection: &Selection,
    scroll: Scroll,
    last: Option<Viewport>,
    mut marks: Marks<'_>,
    art: Art<'_>,
    edge: f32,
) -> TableOutput {
    let line_height = ui.text_style_height(&egui::TextStyle::Body);
    let width =
        ui.available_width() - ui.spacing().scroll.bar_width - ui.spacing().scroll.bar_inner_margin;
    let layout = Layout::new(width, edge, line_height);
    let px = edge * ui.ctx().pixels_per_point();
    let size = thumb_edge(px);
    let icon_size = icons::Size::for_px(px);
    let items = folder.len();
    let stride = layout.stride();
    let mut out = TableOutput {
        columns: layout.columns,
        ..TableOutput::default()
    };
    let mods = click_mods(ui);
    let height_now = last.map_or(ui.available_height(), |v| v.height);
    out.page_rows = (((height_now / stride) as usize).max(1)) * layout.columns;
    let mut area = egui::ScrollArea::vertical()
        .id_salt(if folder.is_results() {
            "grid-results"
        } else {
            "grid"
        })
        .auto_shrink(false);
    let row_top = |item: usize| (item / layout.columns) as f64 * f64::from(stride);
    let jump = match scroll {
        Scroll::Keep => None,
        Scroll::Top => Some(0.0),
        Scroll::Offset(offset) => Some(offset),
        Scroll::Anchor(item) => Some(row_top(item)),
        Scroll::Row(item) => match last {
            Some(v) => {
                let v = Viewport {
                    stride,
                    columns: layout.columns,
                    ..v
                };
                v.offset_to_show(item)
            }
            None => Some(row_top(item)),
        },
    };
    let list_id = ui.scope_id().with(("grid list", folder.is_results()));
    let part = long_list::part(ui, list_id, layout.rows(items), stride, jump);
    // The part's first item, and how many are in it.
    let first = part.base * layout.columns;
    let within = (part.lines * layout.columns).min(items - first);
    if let Some(offset) = part.offset {
        area = area.vertical_scroll_offset(offset);
    }
    if part.long {
        area = area.scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden);
    }
    let visuals = ui.visuals().clone();
    let focus = selection.focus();
    let drop_on = marks.drop_on;
    let mut origin_seen = None;
    let mut field_drawn = false;
    let shown = area.show_viewport(ui, |ui, viewport| {
        ui.style_mut().interaction.selectable_labels = false;
        let total = Vec2::new(ui.available_width(), part.lines as f32 * stride);
        ui.set_min_size(total);
        let origin = ui.max_rect().min;
        origin_seen = Some(origin);
        let range = layout.items_between(viewport.min.y, viewport.max.y, within);
        let range = first + range.start..first + range.end;
        for item in range.clone() {
            let Some((flat, entry)) = folder.row(item) else {
                continue;
            };
            let rect = layout.rect(origin, item - first);
            let response = ui.interact(
                rect,
                ui.scope_id().with(("tile", flat)),
                Sense::CLICK | Sense::DRAG,
            );
            let selected = selection.contains(flat) || drop_on == Some(flat);
            let fill = if selected {
                visuals.selection.bg_fill
            } else if response.hovered() {
                visuals.widgets.hovered.weak_bg_fill
            } else {
                Color32::TRANSPARENT
            };
            let p = ui.painter();
            p.rect_filled(rect, 8.0, fill);
            if selected {
                p.rect_stroke(
                    rect,
                    8.0,
                    Stroke::new(1.0, crate::theme::accent(&visuals)),
                    StrokeKind::Inside,
                );
            } else if focus == Some(flat) {
                p.rect_stroke(
                    rect,
                    8.0,
                    Stroke::new(1.0, crate::theme::muted(&visuals)),
                    StrokeKind::Inside,
                );
            }
            let picture = Rect::from_min_size(
                Pos2::new(rect.center().x - edge / 2.0, rect.top() + PAD),
                Vec2::splat(edge),
            );
            let thumb = request(folder, entry, size).and_then(|r| art.thumbs.get(&r));
            let icon = match thumb {
                Some(_) => None,
                None => art.icons.get(folder, entry, icon_size),
            };
            let dimmed = entry.hidden || marks.cut.is_some_and(|cut| cut.contains(flat));
            let look = Look {
                thumb,
                icon,
                is_dir: entry.is_dir,
                asked: size,
                dimmed,
            };
            paint_picture(ui, picture, look, &visuals, true);
            let label = Rect::from_min_max(
                Pos2::new(rect.left() + 2.0, picture.bottom() + PAD),
                Pos2::new(rect.right() - 2.0, rect.bottom()),
            );
            let mut renaming = marks.rename.as_deref_mut().filter(|r| r.flat == flat);
            match renaming.as_deref_mut() {
                Some(rename) => {
                    field_drawn = true;
                    let field =
                        Rect::from_min_size(label.min, Vec2::new(label.width(), line_height + 6.0));
                    let mut child = ui.new_child(UiBuilder::new().max_rect(field));
                    if let Some(end) = rename.show(&mut child, item) {
                        out.rename_end = Some(end);
                    }
                }
                None => paint_name(ui, label, entry, dimmed, layout.lines, &visuals),
            }
            let editing = renaming.is_some();
            if response.clicked() && !editing {
                out.clicked = Some((item, mods));
            }
            if response.double_clicked() && !editing {
                out.activated = Some(flat);
            }
            if response.secondary_clicked() && !editing {
                out.menu_on = Some(item);
            }
            if response.middle_clicked() && !editing {
                out.middle_on = Some(flat);
            }
            if response.drag_started_by(egui::PointerButton::Primary) && !editing {
                out.drag_from = Some(item);
            }
            if entry.is_dir {
                out.folder_rows.push((flat, rect));
            }
            if focus == Some(flat) {
                out.focus_rect = Some(rect);
            }
        }
        range
    });
    let offset = part.scrolled(ui, shown.state.unclamped_offset().y, shown.inner_rect);
    out.viewport = Some(Viewport {
        offset: offset.max(0.0),
        height: shown.inner_rect.height(),
        stride,
        columns: layout.columns,
        table: None,
    });
    if !field_drawn {
        out.rename_end = marks.rename.and_then(|r| r.undrawn());
    }
    out.visible = shown.inner;
    out.thumb_edge = size;
    out.space = origin_seen.map(|origin| crate::ui::marquee::Space {
        origin,
        above: row_top(first),
        clip: shown.inner_rect,
        kind: crate::ui::marquee::Kind::Tiles(layout),
        items,
    });
    out
}

/// What to draw for one item.
pub struct Look {
    pub thumb: Option<Shown>,
    pub icon: Option<egui::TextureId>,
    pub is_dir: bool,
    /// The thumbnail size asked for: a smaller picture is its real size.
    pub asked: u32,
    /// Hidden or cut: drawn faded.
    pub dimmed: bool,
}

/// The thumbnail fitted in `square`, else the type's icon, else an outline
/// while the icon is being made. `bottom`: pictures sit on the square's
/// bottom edge (tiles), else they are centred (rows).
pub fn paint_picture(ui: &Ui, square: Rect, look: Look, visuals: &egui::Visuals, bottom: bool) {
    let tint = if look.dimmed {
        Color32::from_white_alpha(128)
    } else {
        Color32::WHITE
    };
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    let Some(thumb) = look.thumb else {
        if let Some(icon) = look.icon {
            ui.painter().image(icon, square, uv, tint);
            return;
        }
        let color = visuals.widgets.inactive.fg_stroke.color;
        return paint_icon(ui, square, look.is_dir, color);
    };
    let asked = look.asked;
    let ppp = ui.ctx().pixels_per_point();
    let (w, h) = (thumb.size.x, thumb.size.y);
    // A picture smaller than asked for is its real size: shown at that size,
    // never blown up. Larger ones fill the square.
    let natural = w.max(h) < asked as f32;
    let fit = (square.width() / w).min(square.height() / h);
    let scale = if natural { fit.min(1.0 / ppp) } else { fit };
    let size = Vec2::new(w * scale, h * scale);
    // Bottom-aligned like Explorer, so names line up under pictures.
    let top = if bottom {
        square.bottom() - size.y
    } else {
        square.center().y - size.y / 2.0
    };
    let rect = Rect::from_min_size(Pos2::new(square.center().x - size.x / 2.0, top), size);
    ui.painter().image(thumb.id, rect, thumb.uv, tint);
}

/// The name, centred, wrapped over `lines` lines and cut with "…".
fn paint_name(
    ui: &Ui,
    rect: Rect,
    entry: &Entry,
    dimmed: bool,
    lines: usize,
    visuals: &egui::Visuals,
) {
    // Display only: the OsString in `entry` is what navigation uses.
    let name = crate::search::leaf(&entry.name).to_string_lossy();
    let color = if dimmed {
        visuals.weak_text_color()
    } else {
        visuals.text_color()
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let mut job = LayoutJob::single_section(name.into_owned(), TextFormat::simple(font, color));
    job.wrap = TextWrapping {
        max_width: rect.width(),
        max_rows: lines,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    job.halign = Align::Center;
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter()
        .galley(Pos2::new(rect.center().x, rect.top()), galley, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_fill_the_width() {
        let l = Layout::new(1000.0, 96.0, 17.0);
        // Tiles 108 wide plus 4 between: 8 fit in 1000.
        assert_eq!(l.tile.x, 108.0);
        assert_eq!(l.columns, 8);
        assert_eq!(l.rows(17), 3);
        assert_eq!(l.rows(16), 2);
        // Never fewer than one column.
        assert_eq!(Layout::new(10.0, 256.0, 17.0).columns, 1);
        // Small tiles keep room for names.
        assert_eq!(Layout::new(1000.0, 48.0, 17.0).tile.x, 84.0);
    }

    #[test]
    fn tiles_and_visible_items() {
        let l = Layout::new(1000.0, 96.0, 17.0);
        let origin = Pos2::new(10.0, 20.0);
        let r = l.rect(origin, 9);
        assert_eq!(r.min, Pos2::new(10.0 + 112.0, 20.0 + l.stride()));
        // A view from the middle of row 1 to the middle of row 3.
        let s = l.stride();
        assert_eq!(l.items_between(s * 1.5, s * 3.5, 100), 8..32);
        assert_eq!(l.items_between(0.0, s * 0.1, 5), 0..5);
        assert_eq!(l.items_between(s * 50.0, s * 51.0, 20), 20..20);
    }

    #[test]
    fn thumbnails_are_never_scaled_up_when_a_size_fits() {
        assert_eq!(thumb_edge(20.0), 32);
        assert_eq!(thumb_edge(32.0), 32);
        assert_eq!(thumb_edge(48.0), 96);
        assert_eq!(thumb_edge(96.0), 96);
        assert_eq!(thumb_edge(97.0), 256);
        assert_eq!(thumb_edge(384.0), 256);
    }
}
