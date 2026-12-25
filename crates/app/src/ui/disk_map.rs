//! "What's eating my disk?": a folder as a map. Every file is a tile as large
//! as its share, coloured by what it is, inside the frames of its folders;
//! the worst offenders are numbered, on the map and in the list beside it.
//!
//! The layout, its colours and labels are worked out once per map and size
//! and kept as one mesh, so moving the pointer over 6,000 tiles costs little.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::text::{LayoutJob, TextWrapping};
use egui::{
    Align2, Color32, FontId, Galley, Mesh, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Ui, Vec2,
};

use crate::disk_map::{Group, MapWatch, SizeMap};
use crate::format;
use crate::places::Drive;
use crate::theme;

const HEADER: f32 = 60.0;
const FOOTER: f32 = 44.0;
const SIDE: f32 = 272.0;
/// Narrower than this, the list beside the map gives way.
const SIDE_FROM: f32 = 760.0;
/// The line over what is in a folder, with its name.
const FOLDER_LINE: f32 = 18.0;
/// The files that get a number, and those listed.
const NUMBERED: usize = 5;
const LISTED: usize = 40;
const ZOOM_SECONDS: f64 = 0.2;

/// What the user asks of the map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapAsk {
    /// The map of a folder below.
    Zoom(PathBuf),
    /// The map of the folder above.
    Out,
    /// The item in its folder's list.
    Show(PathBuf),
    CopyPath(PathBuf),
    Delete(PathBuf),
    /// Back to the list.
    Close,
}

/// A pane's map as the user left it.
#[derive(Default)]
pub struct MapView {
    /// The item picked, by its path: it stays through a new answer.
    pub pick: Option<PathBuf>,
    /// Where the map was opened: scrolling out stops there.
    pub top: PathBuf,
    /// Only this group in colour.
    only: Option<Group>,
    laid: Option<Laid>,
    zoom: Option<Zoom>,
    /// Scrolling gathered until it makes one step, and when the last was.
    scrolled: f32,
    stepped: f64,
}

/// The map growing out of a tile, or shrinking into one.
struct Zoom {
    from: Rect,
    since: f64,
}

/// One tile. A folder's frame comes before what is in it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Tile {
    /// Which item; for the smaller files of a folder, that folder.
    at: usize,
    kind: Kind,
    rect: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    /// A folder with what is in it drawn inside.
    Frame,
    /// A folder too small for that.
    Folder,
    /// The files too small to be listed.
    Rest,
}

struct Label {
    at: Pos2,
    text: Arc<Galley>,
    color: Color32,
}

/// A map laid out.
struct Laid {
    map: Arc<SizeMap>,
    area: Rect,
    dark: bool,
    lit: Option<Group>,
    pixels: f32,
    tiles: Vec<Tile>,
    mesh: Arc<Mesh>,
    labels: Vec<Label>,
    /// The largest files, largest first.
    worst: Vec<usize>,
    /// Bytes of the files on the map by group, largest first.
    groups: Vec<(Group, u64)>,
}

impl MapView {
    pub fn opened(top: PathBuf) -> MapView {
        MapView {
            top,
            ..MapView::default()
        }
    }

    /// Picks the next (or previous) of the largest files.
    pub fn step(&mut self, down: bool) {
        let Some(laid) = &self.laid else { return };
        let last = laid.worst.len().checked_sub(1);
        let now = self
            .pick
            .as_deref()
            .and_then(|p| laid.map.find(p))
            .and_then(|at| laid.worst.iter().position(|&w| w == at));
        let next = match (now, down) {
            (None, _) => 0,
            (Some(i), true) => i + 1,
            (Some(i), false) => i.saturating_sub(1),
        };
        if let Some(last) = last {
            self.pick = Some(laid.map.path(laid.worst[next.min(last)]));
        }
    }

    /// The item picked, and whether it is a folder, while it is on the map.
    pub fn picked(&self, map: &SizeMap) -> Option<(PathBuf, bool)> {
        let pick = self.pick.as_ref()?;
        let at = map.find(pick).filter(|&at| at != 0)?;
        Some((pick.clone(), map.nodes[at].is_dir))
    }
}

/// The largest first into `area`, each as large as its share, as near square
/// as it gets (Bruls, Huizing and van Wijk's squarified treemap).
fn squarify(sizes: &[u64], area: Rect) -> Vec<Rect> {
    let total: f64 = sizes.iter().map(|&s| s as f64).sum();
    let (mut left, mut top) = (f64::from(area.left()), f64::from(area.top()));
    let (mut width, mut height) = (f64::from(area.width()), f64::from(area.height()));
    let mut out = Vec::with_capacity(sizes.len());
    if total <= 0.0 || width <= 0.0 || height <= 0.0 {
        out.resize(sizes.len(), Rect::from_min_size(area.min, Vec2::ZERO));
        return out;
    }
    let scale = width * height / total;
    let mut from = 0;
    while from < sizes.len() {
        let side = width.min(height).max(1e-6);
        // How far from square the worst tile of a row is, by its sum and
        // its largest and smallest.
        let worst = |sum: f64, most: f64, least: f64| {
            let s2 = sum * sum;
            (side * side * most / s2).max(s2 / (side * side * least.max(1e-9)))
        };
        let most = sizes[from] as f64 * scale;
        let (mut sum, mut to) = (most, from + 1);
        while to < sizes.len() {
            let next = sizes[to] as f64 * scale;
            let last = sizes[to - 1] as f64 * scale;
            if worst(sum + next, most, next) > worst(sum, most, last) {
                break;
            }
            sum += next;
            to += 1;
        }
        let across = width >= height;
        let thick = sum / side;
        let mut along = if across { top } else { left };
        for &size in &sizes[from..to] {
            let long = if sum > 0.0 {
                size as f64 * scale / sum * side
            } else {
                0.0
            };
            let (x, y, w, h) = if across {
                (left, along, thick, long)
            } else {
                (along, top, long, thick)
            };
            out.push(Rect::from_min_size(
                Pos2::new(x as f32, y as f32),
                Vec2::new(w as f32, h as f32),
            ));
            along += long;
        }
        if across {
            left += thick;
            width = (width - thick).max(0.0);
        } else {
            top += thick;
            height = (height - thick).max(0.0);
        }
        from = to;
    }
    out
}

/// Lays out what is in folder `at` into `area`, and what is in that.
fn fill(map: &SizeMap, at: usize, area: Rect, tiles: &mut Vec<Tile>) {
    let inside = &map.inside[at];
    let known: u64 = inside.iter().map(|&i| map.nodes[i as usize].size).sum();
    let rest = map.nodes[at].size.saturating_sub(known);
    let mut items: Vec<(u64, Option<usize>)> = inside
        .iter()
        .map(|&i| (map.nodes[i as usize].size, Some(i as usize)))
        .filter(|(size, _)| *size > 0)
        .collect();
    if rest > 0 {
        items.push((rest, None));
    }
    items.sort_by_key(|&(size, _)| std::cmp::Reverse(size));
    let sizes: Vec<u64> = items.iter().map(|i| i.0).collect();
    for (rect, (_, item)) in squarify(&sizes, area).into_iter().zip(items) {
        // The surface shows between tiles, as a line.
        let rect = Rect::from_min_max(rect.min, rect.max - Vec2::splat(1.0));
        if rect.width() < 1.0 || rect.height() < 1.0 {
            continue;
        }
        let Some(item) = item else {
            tiles.push(Tile {
                at,
                kind: Kind::Rest,
                rect,
            });
            continue;
        };
        let node = &map.nodes[item];
        let mut kind = if node.is_dir {
            Kind::Folder
        } else {
            Kind::File
        };
        let mut room = rect.shrink(3.0);
        if rect.width() >= 56.0 && rect.height() >= 44.0 {
            room.min.y = rect.top() + FOLDER_LINE;
        }
        let nested = node.is_dir && !map.inside[item].is_empty();
        if nested && room.width() >= 16.0 && room.height() >= 16.0 {
            kind = Kind::Frame;
        }
        tiles.push(Tile {
            at: item,
            kind,
            rect,
        });
        if kind == Kind::Frame {
            fill(map, item, room, tiles);
        }
    }
}

/// The groups' colours. Any two can be told apart next to each other, also
/// by the colour-blind, on this theme's surface (checked pair by pair); the
/// accent is left to what is picked.
fn color_of(group: Group, dark: bool) -> Color32 {
    let (light, night) = match group {
        Group::Media => ([0x5D, 0x2F, 0xB8], [0x6D, 0x3E, 0xBB]),
        Group::Programs => ([0x44, 0x8D, 0xDA], [0x33, 0xA0, 0xFC]),
        Group::Archives => ([0xE4, 0xA3, 0x05], [0xB9, 0x98, 0x00]),
        Group::Pictures => ([0xBF, 0x4F, 0x79], [0xE3, 0x5D, 0x9E]),
        Group::Documents => ([0x01, 0xCF, 0xA2], [0x00, 0x74, 0x37]),
        Group::Other => ([0x9A, 0x9A, 0xA2], [0x5E, 0x5E, 0x66]),
    };
    let [r, g, b] = if dark { night } else { light };
    Color32::from_rgb(r, g, b)
}

fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let mix = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// Dark or light text, whichever stands out more on `fill`.
fn ink_on(fill: Color32) -> Color32 {
    let light = |c: Color32| {
        let l = |v: u8| (f32::from(v) / 255.0).powf(2.2);
        0.2126 * l(c.r()) + 0.7152 * l(c.g()) + 0.0722 * l(c.b())
    };
    let l = light(fill);
    if 1.05 / (l + 0.05) >= (l + 0.05) / 0.055 {
        Color32::WHITE
    } else {
        Color32::from_rgb(0x12, 0x12, 0x14)
    }
}

/// Which group most of what is known of each folder is.
fn tints(map: &SizeMap) -> Vec<Group> {
    let mut sums = vec![[0u64; Group::ALL.len()]; map.nodes.len()];
    for at in (0..map.nodes.len()).rev() {
        let node = &map.nodes[at];
        if !node.is_dir {
            sums[at][node.group as usize] = node.size;
        }
        let own = sums[at];
        if at != 0 {
            for (above, own) in sums[node.parent as usize].iter_mut().zip(own) {
                *above += own;
            }
        }
    }
    sums.iter()
        .map(|s| {
            let most = (0..s.len()).max_by_key(|&i| s[i]).unwrap_or(0);
            if s[most] == 0 {
                Group::Other
            } else {
                Group::ALL[most]
            }
        })
        .collect()
}

/// One line of text, cut to `width`.
fn line(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping::truncate_at_width(width.max(1.0));
    ui.painter().layout_job(job)
}

fn small() -> FontId {
    FontId::proportional(11.5)
}

fn figures() -> FontId {
    FontId::monospace(10.5)
}

/// A quad lit from its top left corner, like a pressed steel plate: tiles of
/// one colour stay apart without lines between them.
fn plate(mesh: &mut Mesh, rect: Rect, color: Color32) {
    let first = mesh.vertices.len() as u32;
    let (lit, shade) = (
        blend(color, Color32::WHITE, 0.10),
        blend(color, Color32::BLACK, 0.22),
    );
    mesh.colored_vertex(rect.left_top(), lit);
    mesh.colored_vertex(rect.right_top(), color);
    mesh.colored_vertex(rect.right_bottom(), shade);
    mesh.colored_vertex(rect.left_bottom(), color);
    mesh.add_triangle(first, first + 1, first + 2);
    mesh.add_triangle(first, first + 2, first + 3);
}

impl Laid {
    fn new(ui: &Ui, map: Arc<SizeMap>, area: Rect, lit: Option<Group>) -> Laid {
        let visuals = ui.visuals();
        let dark = visuals.dark_mode;
        let mut tiles = Vec::new();
        if !map.nodes.is_empty() {
            fill(&map, 0, area, &mut tiles);
        }
        let tints = tints(&map);
        let mut worst: Vec<usize> = (1..map.nodes.len())
            .filter(|&i| !map.nodes[i].is_dir)
            .collect();
        worst.sort_by_key(|&i| std::cmp::Reverse(map.nodes[i].size));
        worst.truncate(LISTED);
        let mut sums = [0u64; Group::ALL.len()];
        for node in map.nodes.iter().filter(|n| !n.is_dir) {
            sums[node.group as usize] += node.size;
        }
        let mut groups: Vec<(Group, u64)> = Group::ALL
            .into_iter()
            .zip(sums)
            .filter(|(_, size)| *size > 0)
            .collect();
        groups.sort_by_key(|&(_, size)| std::cmp::Reverse(size));

        let surface = theme::content_fill(visuals);
        let quiet = blend(surface, visuals.text_color(), 0.06);
        let frame = blend(surface, visuals.text_color(), 0.11);
        let frame_ink = visuals.text_color();
        let mut mesh = Mesh::default();
        let mut labels = Vec::new();
        for tile in &tiles {
            let node = &map.nodes[tile.at];
            let group = tints[tile.at];
            let faded = lit.is_some_and(|only| only != group);
            let mut color = match tile.kind {
                Kind::Frame => frame,
                Kind::Rest => quiet,
                Kind::File | Kind::Folder => color_of(group, dark),
            };
            if faded && matches!(tile.kind, Kind::File | Kind::Folder) {
                color = blend(surface, color, 0.16);
            }
            match tile.kind {
                Kind::Frame | Kind::Rest => mesh.add_colored_rect(tile.rect, color),
                Kind::File | Kind::Folder => plate(&mut mesh, tile.rect, color),
            }
            let (w, h) = (tile.rect.width(), tile.rect.height());
            let ink = match tile.kind {
                Kind::Frame => frame_ink,
                Kind::Rest => theme::muted(visuals),
                _ if faded => theme::muted(visuals),
                _ => ink_on(color),
            };
            // Display only.
            let name = node.name.to_string_lossy();
            let start = tile.rect.min + Vec2::new(6.0, 3.0);
            match tile.kind {
                Kind::Frame if w >= 56.0 && h >= 44.0 => {
                    let size = line(ui, &format::total(node.size), figures(), ink, w);
                    let room = w - 12.0 - size.size().x - 8.0;
                    let named = room >= 24.0;
                    let width = if named { room } else { w - 12.0 };
                    labels.push(Label {
                        at: start - Vec2::new(0.0, 1.0),
                        text: line(ui, &name, crate::ui::semibold(11.5), ink, width),
                        color: ink,
                    });
                    if named {
                        let x = tile.rect.right() - 6.0 - size.size().x;
                        labels.push(Label {
                            at: Pos2::new(x, start.y),
                            text: size,
                            color: ink,
                        });
                    }
                }
                Kind::Frame => {}
                _ if w >= 44.0 && h >= 20.0 => {
                    let text = match tile.kind {
                        Kind::Rest => "smaller files".into(),
                        _ => name,
                    };
                    labels.push(Label {
                        at: start,
                        text: line(ui, &text, small(), ink, w - 12.0),
                        color: ink,
                    });
                    if h >= 38.0 && w >= 60.0 && tile.kind != Kind::Rest {
                        labels.push(Label {
                            at: start + Vec2::new(0.0, 15.0),
                            text: line(ui, &format::total(node.size), figures(), ink, w - 12.0),
                            color: ink,
                        });
                    }
                }
                _ => {}
            }
        }
        Laid {
            map,
            area,
            dark,
            lit,
            pixels: ui.ctx().pixels_per_point(),
            tiles,
            mesh: Arc::new(mesh),
            labels,
            worst,
            groups,
        }
    }

    /// The tile under `at`: the innermost.
    fn tile_at(&self, at: Pos2) -> Option<Tile> {
        self.tiles
            .iter()
            .rev()
            .find(|t| t.rect.contains(at))
            .copied()
    }

    fn tile_of(&self, item: usize) -> Option<Rect> {
        self.tiles
            .iter()
            .find(|t| t.at == item && t.kind != Kind::Rest)
            .map(|t| t.rect)
    }

    /// The folder directly in the one shown that `item` is in (or is).
    fn next_folder(&self, item: usize) -> Option<usize> {
        let mut at = item;
        while at != 0 {
            let above = self.map.nodes.get(at)?.parent as usize;
            if above == 0 {
                return self.map.nodes[at].is_dir.then_some(at);
            }
            at = above;
        }
        None
    }
}

/// Where a point of `full` is while `full` is drawn as `now`.
fn moved(p: Pos2, full: Rect, now: Rect) -> Pos2 {
    now.min + (p - full.min) / full.size() * now.size()
}

/// The rectangle `full` starts as so that `tile`, in it, covers `full`: how
/// zooming out begins.
fn spread(full: Rect, tile: Rect) -> Rect {
    let least = full.size() / 6.0;
    let tile = Rect::from_center_size(tile.center(), tile.size().max(least));
    let size = full.size() * full.size() / tile.size();
    let min = full.min - (tile.min - full.min) / full.size() * size;
    Rect::from_min_size(min, size)
}

/// Draws the map of `watch` into `ui`; what the user asks for.
pub fn show(
    ui: &mut Ui,
    view: &mut MapView,
    watch: &MapWatch,
    folder: &Path,
    drive: Option<&Drive>,
) -> Option<MapAsk> {
    let area = ui.max_rect();
    ui.advance_cursor_after_rect(area);
    let mut ask = None;
    let header = Rect::from_min_size(area.min, Vec2::new(area.width(), HEADER));
    let footer = Rect::from_min_max(Pos2::new(area.left(), area.bottom() - FOOTER), area.max);
    let mut middle = Rect::from_min_max(
        Pos2::new(area.left() + 12.0, header.bottom()),
        Pos2::new(area.right() - 12.0, footer.top()),
    );
    let map = watch.map().filter(|m| m.folder == folder);
    if let Some(a) = header_row(ui, header, map.map(|m| m.total()), view, folder, drive) {
        ask = Some(a);
    }
    let Some(map) = map else {
        waiting(ui, middle, watch);
        return ask;
    };
    if map.total() == 0 {
        let text = "Nothing here takes any room.";
        let color = theme::muted(ui.visuals());
        let font = FontId::proportional(14.0);
        ui.painter()
            .text(middle.center(), Align2::CENTER_CENTER, text, font, color);
        return ask;
    }
    let side = (middle.width() >= SIDE_FROM).then(|| {
        let side = Rect::from_min_max(Pos2::new(middle.right() - SIDE, middle.top()), middle.max);
        middle.max.x = side.left() - 16.0;
        side
    });
    if middle.width() < 40.0 || middle.height() < 40.0 {
        return ask;
    }

    // The list first: the row under the pointer lights its tile.
    let mut row = SideOut::default();
    if let (Some(side), Some(laid)) = (side, &view.laid) {
        if Arc::ptr_eq(&laid.map, map) {
            row = side_list(ui, side, laid, view.pick.as_deref(), view.only);
        }
    }
    if let Some(group) = row.only {
        view.only = (view.only != Some(group)).then_some(group);
    }
    let lit = row.lit.or(view.only);
    let time = ui.input(|i| i.time);
    let fits = |l: &Laid| {
        l.area == middle
            && l.dark == ui.visuals().dark_mode
            && l.lit == lit
            && l.pixels == ui.ctx().pixels_per_point()
            && Arc::ptr_eq(&l.map, map)
    };
    if !view.laid.as_ref().is_some_and(fits) {
        let new = Laid::new(ui, Arc::clone(map), middle, lit);
        if let Some(old) = view.laid.as_ref().filter(|o| o.map.folder != map.folder) {
            let from = if let Some(at) = old.map.find(&map.folder) {
                old.tile_of(at)
            } else {
                new.map
                    .find(&old.map.folder)
                    .and_then(|at| new.tile_of(at))
                    .map(|tile| spread(middle, tile))
            };
            view.zoom = from.map(|from| Zoom { from, since: time });
        }
        // The list needs it as well.
        ui.ctx().request_repaint();
        view.laid = Some(new);
    }
    let Some(laid) = &view.laid else { return ask };

    let response = ui.interact(middle, ui.scope_id().with("disk map"), Sense::click());
    let painter = ui
        .painter()
        .with_clip_rect(middle.intersect(ui.clip_rect()));
    let progress = match &view.zoom {
        Some(zoom) if ui.style().animation_time > 0.0 => (time - zoom.since) / ZOOM_SECONDS,
        _ => 1.0,
    };
    if let (true, Some(zoom)) = (progress < 1.0, &view.zoom) {
        // Fast, then settling.
        let t = 1.0 - (1.0 - progress.clamp(0.0, 1.0) as f32).powi(3);
        let now = Rect::from_min_max(
            zoom.from.min.lerp(middle.min, t),
            zoom.from.max.lerp(middle.max, t),
        );
        let mut mesh = (*laid.mesh).clone();
        for v in &mut mesh.vertices {
            v.pos = moved(v.pos, middle, now);
        }
        painter.add(Shape::mesh(mesh));
        ui.ctx().request_repaint();
        return ask;
    }
    view.zoom = None;
    painter.add(Shape::Mesh(Arc::clone(&laid.mesh)));
    for label in &laid.labels {
        painter.galley(label.at, Arc::clone(&label.text), label.color);
    }

    let accent = theme::accent(ui.visuals());
    let strong = ui.visuals().strong_text_color();
    let outline = |rect: Rect, width: f32, color: Color32| {
        painter.rect_stroke(rect, 0.0, Stroke::new(width, color), StrokeKind::Inside);
    };
    for (n, &at) in laid.worst.iter().take(NUMBERED).enumerate() {
        if let Some(rect) = laid.tile_of(at) {
            // Beside or under the name, not on it.
            let beside = rect.width() >= 90.0 && rect.height() >= 24.0;
            if beside || (rect.width() >= 30.0 && rect.height() >= 40.0) {
                let center = rect.right_bottom() - Vec2::splat(13.0);
                painter.circle_filled(center, 9.0, theme::chrome_fill(ui.visuals()));
                painter.text(
                    center,
                    Align2::CENTER_CENTER,
                    (n + 1).to_string(),
                    FontId::monospace(11.0),
                    ui.visuals().text_color(),
                );
            }
        }
    }
    let hover = response.hover_pos().and_then(|p| laid.tile_at(p));
    if let Some(tile) = hover {
        // The folders it is in, then the tile.
        let mut at = laid.map.nodes[tile.at].parent as usize;
        while at != 0 {
            if let Some(rect) = laid.tile_of(at) {
                outline(rect, 1.0, strong.gamma_multiply(0.55));
            }
            at = laid.map.nodes[at].parent as usize;
        }
        outline(tile.rect, 2.0, strong);
    }
    if let Some(rect) = row.hover.and_then(|at| laid.tile_of(at)) {
        outline(rect.expand(1.0), 2.0, strong);
    }
    let picked = view.pick.as_deref().and_then(|p| laid.map.find(p));
    if let Some(rect) = picked.and_then(|at| laid.tile_of(at)) {
        // The accent stands out on every tile's colour behind a dark line.
        outline(rect.expand(1.0), 4.0, theme::chrome_fill(ui.visuals()));
        outline(rect.expand(1.0), 2.5, accent);
    }

    // What the pointer asks for.
    let mut pick = row.pick;
    if response.clicked() || response.secondary_clicked() {
        match hover {
            Some(t) if t.kind != Kind::Rest => pick = Some(t.at),
            _ => view.pick = None,
        }
    }
    if response.double_clicked() {
        if let Some(tile) = hover {
            let node = &laid.map.nodes[tile.at];
            // A file: the folder it is in, or the list when that is shown.
            let folder = if node.is_dir {
                tile.at
            } else {
                node.parent as usize
            };
            ask = Some(if folder != 0 {
                MapAsk::Zoom(laid.map.path(folder))
            } else if tile.kind == Kind::Rest {
                MapAsk::Close
            } else {
                MapAsk::Show(laid.map.path(tile.at))
            });
        }
    }
    if let Some(at) = row.show {
        ask = Some(MapAsk::Show(laid.map.path(at)));
    }
    if response.hovered() {
        let (delta, command) = ui.input(|i| (i.smooth_scroll_delta().y, i.modifiers.command));
        if !command && delta != 0.0 {
            if delta.signum() != view.scrolled.signum() {
                view.scrolled = 0.0;
            }
            view.scrolled += delta;
        }
        // One folder per turn of the wheel, however far it glides.
        if view.scrolled.abs() >= 30.0 {
            let step_in = view.scrolled > 0.0;
            view.scrolled = 0.0;
            if time - view.stepped > 0.45 {
                view.stepped = time;
                if !step_in {
                    ask = (folder != view.top).then_some(MapAsk::Out).or(ask);
                } else if let Some(at) = hover.and_then(|t| laid.next_folder(t.at)) {
                    ask = Some(MapAsk::Zoom(laid.map.path(at)));
                }
            }
        }
    }
    if let Some(at) = pick {
        view.pick = Some(laid.map.path(at));
    }
    let picked = view
        .pick
        .as_deref()
        .and_then(|p| laid.map.find(p))
        .filter(|&at| at != 0);
    if let Some(at) = picked {
        let (path, is_dir) = (laid.map.path(at), laid.map.nodes[at].is_dir);
        response.context_menu(|ui| {
            if let Some(a) = item_menu(ui, &path, is_dir) {
                ask = Some(a);
            }
        });
    }
    if let Some(tile) = hover {
        response.on_hover_ui_at_pointer(|ui| tip(ui, &laid.map, tile));
    }
    if let Some(a) = footer_row(ui, footer, laid, picked, side.is_some()) {
        ask = Some(a);
    }
    ask
}

/// "Delete" as this system calls it.
const DELETE: &str = if cfg!(windows) {
    "Delete (to the Recycle Bin)"
} else {
    "Delete (to the Trash)"
};

fn item_menu(ui: &mut Ui, path: &Path, is_dir: bool) -> Option<MapAsk> {
    let mut ask = None;
    ui.set_min_width(200.0);
    let mut item = |ui: &mut Ui, name: &str, a: MapAsk| {
        if ui.button(name).clicked() {
            ask = Some(a);
            ui.close();
        }
    };
    let path = path.to_path_buf();
    if is_dir {
        item(ui, "Zoom in", MapAsk::Zoom(path.clone()));
    }
    item(ui, "Show in the list", MapAsk::Show(path.clone()));
    item(ui, "Copy path", MapAsk::CopyPath(path.clone()));
    ui.separator();
    item(ui, DELETE, MapAsk::Delete(path));
    ask
}

/// "12.3%", or "under 0.1%".
fn share(part: u64, whole: u64) -> String {
    let percent = part as f64 * 100.0 / whole.max(1) as f64;
    if percent < 0.1 {
        "under 0.1%".to_owned()
    } else {
        format!("{percent:.1}%")
    }
}

fn tip(ui: &mut Ui, map: &SizeMap, tile: Tile) {
    let node = &map.nodes[tile.at];
    ui.set_max_width(420.0);
    let muted = theme::muted(ui.visuals());
    if tile.kind == Kind::Rest {
        let known: u64 = map.inside[tile.at]
            .iter()
            .map(|&i| map.nodes[i as usize].size)
            .sum();
        let size = node.size.saturating_sub(known);
        ui.label(crate::ui::strong(ui, format::total(size)));
        let what = "Files too small to draw one by one. Zoom in to see more of them.";
        ui.label(egui::RichText::new(what).color(muted));
        return;
    }
    // Display only.
    ui.label(crate::ui::strong(ui, node.name.to_string_lossy()));
    let kind = if node.is_dir {
        "Folder"
    } else {
        node.group.name()
    };
    ui.label(format!(
        "{}  \u{B7}  {} of what is shown",
        format::total(node.size),
        share(node.size, map.total())
    ));
    // From the folder shown: the address bar has the rest.
    let above = map.path(node.parent as usize);
    let text = match above.strip_prefix(&map.folder) {
        Ok(below) if !below.as_os_str().is_empty() => format!("{kind} in {}", below.display()),
        _ => kind.to_owned(),
    };
    ui.label(egui::RichText::new(text).small().color(muted));
}

/// The headline: how much, of what, and how full the drive is.
fn header_row(
    ui: &mut Ui,
    rect: Rect,
    total: Option<u64>,
    view: &MapView,
    folder: &Path,
    drive: Option<&Drive>,
) -> Option<MapAsk> {
    let mut ask = None;
    let text = ui.visuals().text_color();
    let muted = theme::muted(ui.visuals());
    let buttons = Rect::from_min_max(
        Pos2::new(rect.right() - 230.0_f32.min(rect.width() * 0.5), rect.top()),
        Pos2::new(rect.right() - 12.0, rect.bottom()),
    );
    let builder = egui::UiBuilder::new()
        .max_rect(buttons)
        .layout(egui::Layout::right_to_left(egui::Align::Center));
    let mut left = buttons.right();
    ui.scope_builder(builder, |ui| {
        let edge = Stroke::new(1.0, theme::control_line(ui.visuals()));
        ui.spacing_mut().button_padding = Vec2::new(12.0, 7.0);
        let close = ui.add(egui::Button::new("Back to the list").stroke(edge));
        if close.on_hover_text("Esc").clicked() {
            ask = Some(MapAsk::Close);
        }
        if folder != view.top && folder.starts_with(&view.top) {
            let out = ui.add(egui::Button::new("Zoom out").stroke(edge));
            if out.on_hover_text("Alt+Up, or scroll down").clicked() {
                ask = Some(MapAsk::Out);
            }
        }
        left = ui.min_rect().left();
    });
    let x = rect.left() + 16.0;
    let figure = total.map_or("\u{2026}".to_owned(), format::total);
    let figure = line(ui, &figure, crate::ui::semibold(26.0), text, 220.0);
    let mid = rect.center().y;
    let after = x + figure.size().x + 14.0;
    let height = figure.size().y;
    ui.painter()
        .galley(Pos2::new(x, mid - height / 2.0), figure, text);
    let room = left - 16.0 - after;
    if room < 40.0 {
        return ask;
    }
    let root = drive.filter(|d| d.root == folder);
    let place = match root {
        Some(drive) => drive.title(),
        None => crate::app::folder_name(folder),
    };
    let title = format!("eating {place}");
    let title = line(ui, &title, crate::ui::semibold(15.0), text, room);
    ui.painter()
        .galley(Pos2::new(after, mid - 21.0), title, text);
    let Some((drive, space)) = drive.and_then(|d| Some((d, d.space?))) else {
        return ask;
    };
    let said = match (root, total) {
        (None, Some(total)) => format!("{} of {}", share(total, space.total), drive.title()),
        _ => format!(
            "{} free of {}",
            format::total(space.free),
            format::total(space.total)
        ),
    };
    let part = match (root, total) {
        (None, Some(total)) => total as f32 / space.total.max(1) as f32,
        _ => space.used(),
    };
    let gauge = Rect::from_min_size(
        Pos2::new(after, mid + 9.0),
        Vec2::new((room * 0.4).min(160.0), 5.0),
    );
    crate::ui::gauge(
        ui.painter(),
        gauge,
        part,
        theme::bar_fill(ui.visuals()),
        theme::hairline(ui.visuals()),
        theme::content_fill(ui.visuals()),
    );
    let said = line(
        ui,
        &said,
        FontId::proportional(12.0),
        muted,
        room - gauge.width() - 10.0,
    );
    let at = Pos2::new(gauge.right() + 10.0, gauge.center().y - said.size().y / 2.0);
    ui.painter().galley(at, said, muted);
    ask
}

/// No map yet: a walk's count, or why there is none.
fn waiting(ui: &mut Ui, rect: Rect, watch: &MapWatch) {
    let now = std::time::Instant::now();
    let (text, note) = if let Some(error) = watch.error() {
        let note = if watch.tries_again() {
            "Trying again in a few seconds"
        } else {
            "Press F5 to try again"
        };
        (error.to_owned(), note.to_owned())
    } else {
        // An answer from the index is there before this would be read.
        let Some((waited, seen)) = watch.waiting(now) else {
            return;
        };
        if waited.as_millis() < 150 {
            return;
        }
        let note = "There is no index of this drive, so every folder is read once";
        (
            format!("Weighing {} files and folders", format::thousands(seen)),
            if seen > 0 { note.into() } else { String::new() },
        )
    };
    let center = rect.center();
    if watch.error().is_none() {
        let spinner = Rect::from_center_size(center - Vec2::new(0.0, 34.0), Vec2::splat(22.0));
        egui::Spinner::new().paint_at(ui, spinner);
    }
    let (ink, muted) = (ui.visuals().text_color(), theme::muted(ui.visuals()));
    let text = line(ui, &text, crate::ui::semibold(15.0), ink, rect.width());
    let at = center - Vec2::new(text.size().x / 2.0, 10.0);
    ui.painter().galley(at, text, ink);
    let note = line(ui, &note, FontId::proportional(12.0), muted, rect.width());
    let at = center - Vec2::new(note.size().x / 2.0, -14.0);
    ui.painter().galley(at, note, muted);
}

/// What the list beside the map said.
#[derive(Default)]
struct SideOut {
    /// The file under the pointer.
    hover: Option<usize>,
    pick: Option<usize>,
    show: Option<usize>,
    /// The group under the pointer: the others fade.
    lit: Option<Group>,
    /// The group clicked.
    only: Option<Group>,
}

fn side_list(
    ui: &mut Ui,
    rect: Rect,
    laid: &Laid,
    pick: Option<&Path>,
    only: Option<Group>,
) -> SideOut {
    let mut out = SideOut::default();
    let picked = pick.and_then(|p| laid.map.find(p));
    let total = laid.map.total();
    let builder = egui::UiBuilder::new()
        .max_rect(rect)
        .id_salt("disk map list")
        .layout(egui::Layout::top_down(egui::Align::Min));
    ui.scope_builder(builder, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        heading(ui, "What it is");
        for &(group, size) in &laid.groups {
            let (row, response) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), Sense::click());
            if response.hovered() {
                out.lit = Some(group);
            }
            if response.clicked() {
                out.only = Some(group);
            }
            let on = only == Some(group);
            back(ui, row, on, response.hovered());
            let swatch = Rect::from_center_size(
                Pos2::new(row.left() + 14.0, row.center().y),
                Vec2::splat(11.0),
            );
            let color = color_of(group, laid.dark);
            ui.painter().rect_filled(swatch, 2.0, color);
            let part = share(size, total);
            values(ui, row, 28.0, group.name(), &part, on);
            response.on_hover_text(format!(
                "{} in the files on the map. Click to show only these in colour",
                format::total(size)
            ));
        }
        heading(ui, "Worst offenders");
        egui::ScrollArea::vertical()
            .id_salt("worst")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (n, &at) in laid.worst.iter().enumerate() {
                    let node = &laid.map.nodes[at];
                    let (row, response) = ui
                        .allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::click());
                    if !ui.is_rect_visible(row) {
                        continue;
                    }
                    let on = picked == Some(at);
                    back(ui, row, on, response.hovered());
                    if on {
                        crate::ui::row_mark(ui.painter(), row, ui.visuals());
                    }
                    let muted = theme::muted(ui.visuals());
                    let number = Pos2::new(row.left() + 24.0, row.center().y);
                    let ink = if n < NUMBERED {
                        ui.visuals().text_color()
                    } else {
                        muted
                    };
                    let font = FontId::monospace(11.0);
                    ui.painter()
                        .text(number, Align2::RIGHT_CENTER, n + 1, font, ink);
                    // Display only.
                    let name = node.name.to_string_lossy();
                    values(ui, row, 32.0, &name, &format::total(node.size), on);
                    if response.hovered() {
                        out.hover = Some(at);
                    }
                    if response.double_clicked() {
                        out.show = Some(at);
                    } else if response.clicked() {
                        out.pick = Some(at);
                    }
                    response.on_hover_text(format!(
                        "{}\nDouble-click to show it in the list",
                        laid.map.path(at).display()
                    ));
                }
            });
    });
    out
}

fn heading(ui: &mut Ui, text: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::hover());
    let font = egui::TextStyle::Small.resolve(ui.style());
    let at = Pos2::new(rect.left() + 8.0, rect.bottom() - 14.0);
    let color = theme::muted(ui.visuals());
    ui.painter()
        .text(at, Align2::LEFT_CENTER, text, font, color);
}

fn back(ui: &Ui, row: Rect, on: bool, hovered: bool) {
    let fill = if on {
        theme::pick_fill(ui.visuals())
    } else if hovered {
        theme::raised(ui.visuals())
    } else {
        return;
    };
    ui.painter().rect_filled(row, 4.0, fill);
}

/// A row's name, cut short of the figure at its right end.
fn values(ui: &Ui, row: Rect, indent: f32, name: &str, value: &str, on: bool) {
    let (ink, weak) = (ui.visuals().text_color(), theme::muted(ui.visuals()));
    let weak = if on { ink } else { weak };
    let value = line(ui, value, FontId::monospace(11.0), weak, 90.0);
    let right = row.right() - 10.0 - value.size().x;
    let at = Pos2::new(right, row.center().y - value.size().y / 2.0);
    ui.painter().galley(at, value, weak);
    let room = right - 8.0 - row.left() - indent;
    let name = line(ui, name, FontId::proportional(13.0), ink, room);
    let at = Pos2::new(row.left() + indent, row.center().y - name.size().y / 2.0);
    ui.painter().galley(at, name, ink);
}

/// The colours in one line, where there is no room for the list; the largest
/// groups first, as many as fit.
fn legend_row(ui: &Ui, rect: Rect, laid: &Laid) {
    let ink = theme::muted(ui.visuals());
    let mut x = rect.left() + 16.0;
    for &(group, _) in &laid.groups {
        let name = line(ui, group.name(), FontId::proportional(12.0), ink, 200.0);
        let width = 16.0 + name.size().x;
        if x + width > rect.right() - 12.0 {
            break;
        }
        let center = Pos2::new(x + 5.0, rect.center().y);
        let swatch = Rect::from_center_size(center, Vec2::splat(10.0));
        let color = color_of(group, laid.dark);
        ui.painter().rect_filled(swatch, 2.0, color);
        let at = Pos2::new(x + 16.0, center.y - name.size().y / 2.0);
        ui.painter().galley(at, name, ink);
        x += width + 14.0;
    }
}

/// What is picked and what can be done with it, or how the map works.
fn footer_row(
    ui: &mut Ui,
    rect: Rect,
    laid: &Laid,
    picked: Option<usize>,
    listed: bool,
) -> Option<MapAsk> {
    let muted = theme::muted(ui.visuals());
    let mid = rect.center().y;
    let x = rect.left() + 16.0;
    let Some(at) = picked else {
        if !listed {
            legend_row(ui, rect, laid);
            return None;
        }
        let mut text = "Click to pick  \u{B7}  Double-click or scroll to go into a folder  \
             \u{B7}  Arrow keys go through the largest"
            .to_owned();
        if laid.map.unread > 0 {
            let n = format::thousands(laid.map.unread);
            text = format!("{n} folders could not be read and are left out  \u{B7}  {text}");
        }
        let text = line(
            ui,
            &text,
            FontId::proportional(12.0),
            muted,
            rect.width() - 32.0,
        );
        let at = Pos2::new(x, mid - text.size().y / 2.0);
        ui.painter().galley(at, text, muted);
        return None;
    };
    let node = &laid.map.nodes[at];
    let path = laid.map.path(at);
    let mut ask = None;
    let builder = egui::UiBuilder::new()
        .max_rect(rect.shrink2(Vec2::new(12.0, 0.0)))
        .id_salt("disk map picked")
        .layout(egui::Layout::right_to_left(egui::Align::Center));
    let mut left = rect.right();
    ui.scope_builder(builder, |ui| {
        let edge = Stroke::new(1.0, theme::control_line(ui.visuals()));
        ui.spacing_mut().button_padding = Vec2::new(12.0, 5.0);
        let button = |name: &str| egui::Button::new(name.to_owned()).stroke(edge);
        if ui
            .add(button("Delete"))
            .on_hover_text(format!("{DELETE}: Del"))
            .clicked()
        {
            ask = Some(MapAsk::Delete(path.clone()));
        }
        if ui
            .add(button("Show in the list"))
            .on_hover_text("Opens its folder with it selected")
            .clicked()
        {
            ask = Some(MapAsk::Show(path.clone()));
        }
        if node.is_dir && ui.add(button("Zoom in")).on_hover_text("Enter").clicked() {
            ask = Some(MapAsk::Zoom(path.clone()));
        }
        left = ui.min_rect().left();
    });
    let ink = ui.visuals().text_color();
    let size = line(
        ui,
        &format::total(node.size),
        FontId::monospace(13.0),
        ink,
        120.0,
    );
    let after = x + size.size().x + 12.0;
    let y = mid - size.size().y / 2.0;
    ui.painter().galley(Pos2::new(x, y), size, ink);
    let text = path.display().to_string();
    let text = line(
        ui,
        &text,
        FontId::proportional(13.0),
        ink,
        left - 16.0 - after,
    );
    let y = mid - text.size().y / 2.0;
    ui.painter().galley(Pos2::new(after, y), text, ink);
    ask
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_map::Node;

    fn area() -> Rect {
        Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(600.0, 400.0))
    }

    #[test]
    fn tiles_fill_the_area_by_their_share_without_overlap() {
        let sizes = [600, 600, 400, 300, 200, 200, 100];
        let tiles = squarify(&sizes, area());
        let all: f32 = tiles.iter().map(|r| r.area()).sum();
        assert!((all - area().area()).abs() < 1.0);
        for (i, (tile, size)) in tiles.iter().zip(sizes).enumerate() {
            let want = area().area() * size as f32 / 2_400.0;
            assert!((tile.area() - want).abs() < 1.0, "{tile:?}");
            assert!(area().expand(0.01).contains_rect(*tile));
            let ratio = tile.width() / tile.height();
            assert!((0.25..4.0).contains(&ratio), "{ratio}");
            for other in &tiles[i + 1..] {
                let both = tile.intersect(*other);
                assert!(both.width() < 0.01 || both.height() < 0.01);
            }
        }
    }

    #[test]
    fn odd_sizes_lay_out_too() {
        assert!(squarify(&[], area()).is_empty());
        assert_eq!(squarify(&[0, 0], area()).len(), 2);
        let huge = squarify(&[u64::MAX, 1, 0], area());
        assert!(huge.iter().all(|r| r.is_finite()));
        let flat = Rect::from_min_size(Pos2::ZERO, Vec2::new(0.0, 5.0));
        assert_eq!(squarify(&[3], flat).len(), 1);
    }

    fn node(parent: u32, is_dir: bool, size: u64, name: &str) -> Node {
        Node {
            parent,
            is_dir,
            size,
            name: name.into(),
            group: Group::of(std::ffi::OsStr::new(name)),
        }
    }

    #[test]
    fn a_folder_holds_its_files_and_says_what_is_left_out() {
        let nodes = vec![
            node(0, true, 100, ""),
            node(0, true, 70, "a"),
            node(1, false, 50, "film.mkv"),
            node(0, false, 20, "b.zip"),
        ];
        let map = SizeMap::new("/d".into(), nodes, 0);
        let mut tiles = Vec::new();
        fill(&map, 0, area(), &mut tiles);
        let kinds: Vec<_> = tiles.iter().map(|t| (t.at, t.kind)).collect();
        assert_eq!(
            kinds,
            [
                (1, Kind::Frame),
                (2, Kind::File),
                (1, Kind::Rest),
                (3, Kind::File),
                (0, Kind::Rest),
            ]
        );
        assert!(tiles[0].rect.contains_rect(tiles[1].rect));
        assert_eq!(tints(&map)[..3], [Group::Media, Group::Media, Group::Media]);
    }

    #[test]
    fn zooming_starts_at_the_tile_and_ends_full() {
        let full = area();
        let tile = Rect::from_min_size(Pos2::new(110.0, 120.0), Vec2::new(300.0, 200.0));
        let from = spread(full, tile);
        // Drawn as `from`, the tile covers the whole.
        assert!((moved(tile.min, full, from) - full.min).length() < 0.1);
        assert!((moved(tile.max, full, from) - full.max).length() < 0.1);
        assert_eq!(moved(tile.min, full, full), tile.min);
    }

    #[test]
    fn labels_read_on_every_colour() {
        for dark in [true, false] {
            for group in Group::ALL {
                let fill = color_of(group, dark);
                let l = |c: Color32| {
                    let l = |v: u8| (f32::from(v) / 255.0).powf(2.2);
                    0.2126 * l(c.r()) + 0.7152 * l(c.g()) + 0.0722 * l(c.b())
                };
                let (a, b) = (l(fill), l(ink_on(fill)));
                let contrast = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(contrast >= 4.5, "{group:?} {dark}: {contrast}");
            }
        }
    }

    #[test]
    fn shares_read_as_percent() {
        assert_eq!(share(1, 8), "12.5%");
        assert_eq!(share(1, 1_000_000), "under 0.1%");
        assert_eq!(share(0, 0), "under 0.1%");
    }
}
