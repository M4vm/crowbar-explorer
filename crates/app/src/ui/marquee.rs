//! The selection box: a press on empty space (or, in details, on a row
//! away from its name) and a drag draws a box; what it touches is selected.
//!
//! The list says where its items lie this frame ([`Space`]); the box is kept
//! in content coordinates, so it stays anchored while the list scrolls under
//! it (the list scrolls when the pointer goes past its top or bottom).

use crate::ui::grid;
use egui::{Pos2, Rect, Vec2};

/// A place in the content: points from its top-left corner. The height is
/// exact in the longest lists, where an `f32` is not.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    pub x: f32,
    pub y: f64,
}

/// Where the list's items lie this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Space {
    /// The screen position of the left end of a line of the list (scrolled).
    pub origin: Pos2,
    /// The points of the list above that line.
    pub above: f64,
    /// The part of the list on screen.
    pub clip: Rect,
    pub kind: Kind,
    /// Items listed.
    pub items: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// Details: full-width rows this far apart.
    Rows { stride: f32 },
    /// Tiles, as the grid lays them out.
    Tiles(grid::Layout),
}

impl Space {
    pub fn to_content(self, screen: Pos2) -> Spot {
        Spot {
            x: screen.x - self.origin.x,
            y: f64::from(screen.y - self.origin.y) + self.above,
        }
    }

    pub fn to_screen(self, content: Spot) -> Pos2 {
        self.origin + Vec2::new(content.x, (content.y - self.above) as f32)
    }

    /// The display rows (items) that the box from `a` to `b` touches, in
    /// display order.
    pub fn items_in(&self, a: Spot, b: Spot) -> Vec<usize> {
        let (top, bottom) = (a.y.min(b.y), a.y.max(b.y));
        if self.items == 0 || bottom < 0.0 {
            return Vec::new();
        }
        let stride = f64::from(match self.kind {
            Kind::Rows { stride } => stride,
            Kind::Tiles(layout) => layout.stride(),
        });
        if stride <= 0.0 {
            return Vec::new();
        }
        let first_row = (top.max(0.0) / stride).floor() as usize;
        let last_row = (bottom / stride).floor() as usize;
        match self.kind {
            Kind::Rows { .. } => {
                let last = last_row.min(self.items - 1);
                (first_row..=last).collect()
            }
            Kind::Tiles(layout) => {
                let mut out = Vec::new();
                let rows = layout.rows(self.items);
                for row in first_row..=last_row.min(rows.saturating_sub(1)) {
                    // The box from this row's top.
                    let from = |y: f64| (y - row as f64 * stride) as f32;
                    let area =
                        Rect::from_two_pos(Pos2::new(a.x, from(a.y)), Pos2::new(b.x, from(b.y)));
                    for col in 0..layout.columns {
                        let item = row * layout.columns + col;
                        if item >= self.items {
                            break;
                        }
                        if layout.rect(Pos2::ZERO, col).intersects(area) {
                            out.push(item);
                        }
                    }
                }
                out
            }
        }
    }

    /// How far to scroll this frame with the pointer at `y`: up past the
    /// top, down past the bottom, faster the further out; 0 inside.
    pub fn edge_scroll(&self, y: f32) -> f32 {
        const MAX: f32 = 40.0;
        if y < self.clip.top() {
            -(self.clip.top() - y).min(MAX)
        } else if y > self.clip.bottom() {
            (y - self.clip.bottom()).min(MAX)
        } else {
            0.0
        }
    }
}

/// A box being drawn.
#[derive(Debug, Clone)]
pub struct Marquee {
    /// Where the press was, in content coordinates.
    pub start: Spot,
    /// The selection when it started (Ctrl toggles from it, Shift adds to it).
    pub base: crate::selection::Selection,
    pub mods: crate::selection::Mods,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(items: usize) -> Space {
        Space {
            origin: Pos2::new(100.0, 50.0),
            above: 0.0,
            clip: Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(500.0, 200.0)),
            kind: Kind::Rows { stride: 20.0 },
            items,
        }
    }

    fn items_in(s: &Space, area: Rect) -> Vec<usize> {
        let spot = |p: Pos2| Spot {
            x: p.x,
            y: p.y.into(),
        };
        s.items_in(spot(area.min), spot(area.max))
    }

    #[test]
    fn a_box_over_rows_takes_every_row_it_touches() {
        let s = rows(10);
        let area = |y0: f32, y1: f32| Rect::from_min_max(Pos2::new(5.0, y0), Pos2::new(50.0, y1));
        assert_eq!(items_in(&s, area(25.0, 65.0)), vec![1, 2, 3]);
        assert_eq!(
            items_in(&s, area(-30.0, 5.0)),
            vec![0],
            "above the top: from row 0"
        );
        assert_eq!(
            items_in(&s, area(150.0, 900.0)),
            vec![7, 8, 9],
            "past the end"
        );
        assert!(items_in(&s, area(-30.0, -5.0)).is_empty());
        assert!(items_in(&rows(0), area(0.0, 100.0)).is_empty());
    }

    #[test]
    fn a_box_over_tiles_takes_the_tiles_it_touches() {
        let layout = grid::Layout::new(400.0, 64.0, 16.0);
        assert!(layout.columns >= 3, "{layout:?}");
        let s = Space {
            origin: Pos2::ZERO,
            above: 0.0,
            clip: Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0)),
            kind: Kind::Tiles(layout),
            items: 7,
        };
        let one = layout.rect(Pos2::ZERO, 1);
        // Inside tile 1 only.
        assert_eq!(items_in(&s, one.shrink(5.0)), vec![1]);
        // From inside tile 0 to inside the tile below tile 1.
        let below = layout.rect(Pos2::ZERO, 1 + layout.columns);
        let area = Rect::from_two_pos(layout.rect(Pos2::ZERO, 0).center(), below.center());
        assert_eq!(
            items_in(&s, area),
            vec![0, 1, layout.columns, layout.columns + 1]
        );
        // Past the last item: nothing more.
        let all = Rect::from_min_size(Pos2::ZERO, Vec2::splat(5000.0));
        assert_eq!(items_in(&s, all), (0..7).collect::<Vec<_>>());
    }

    #[test]
    fn content_and_screen_points_round_trip() {
        let s = rows(10);
        let p = Pos2::new(130.0, 80.0);
        assert_eq!(s.to_screen(s.to_content(p)), p);
        assert_eq!(s.to_content(p), Spot { x: 30.0, y: 30.0 });
    }

    /// Two million rows down, a box still starts at the pixel pressed.
    #[test]
    fn a_box_far_down_a_long_list_is_exact() {
        let mut s = rows(3_000_000);
        s.above = 2_000_000.0 * 20.0;
        let (a, b) = (Pos2::new(130.0, 71.0), Pos2::new(150.0, 109.0));
        let (from, to) = (s.to_content(a), s.to_content(b));
        assert_eq!(s.to_screen(from), a);
        assert_eq!(s.items_in(from, to), vec![2_000_001, 2_000_002]);
        // Scrolled on by a row and a pixel, it is that much higher.
        s.above += 21.0;
        assert_eq!(s.to_screen(from), a - Vec2::new(0.0, 21.0));
        let layout = grid::Layout::new(400.0, 64.0, 16.0);
        s.kind = Kind::Tiles(layout);
        s.above = 300_000.0 * f64::from(layout.stride());
        let at = |item| s.to_content(layout.rect(s.origin, item).center());
        let first = 300_000 * layout.columns;
        assert_eq!(s.items_in(at(0), at(1)), vec![first, first + 1]);
    }

    #[test]
    fn the_list_scrolls_only_past_its_edges() {
        let s = rows(10);
        assert_eq!(s.edge_scroll(100.0), 0.0);
        assert_eq!(s.edge_scroll(40.0), -10.0);
        assert_eq!(s.edge_scroll(260.0), 10.0);
        assert_eq!(s.edge_scroll(1000.0), 40.0, "capped");
    }
}
