//! The selection box: a press on empty space (or, in details, on a row
//! away from its name) and a drag draws a box; what it touches is selected.
//!
//! The list says where its items lie this frame ([`Space`]); the box is kept
//! in content coordinates, so it stays anchored while the list scrolls under
//! it (the list scrolls when the pointer goes past its top or bottom).

use crate::ui::grid;
use egui::{Pos2, Rect};

/// Where the list's items lie this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Space {
    /// The screen position of the content's top-left corner (scrolled).
    pub origin: Pos2,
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
    pub fn to_content(self, screen: Pos2) -> Pos2 {
        (screen - self.origin).to_pos2()
    }

    pub fn to_screen(self, content: Pos2) -> Pos2 {
        self.origin + content.to_vec2()
    }

    /// The display rows (items) that `area` (content coordinates) touches,
    /// in display order.
    pub fn items_in(&self, area: Rect) -> Vec<usize> {
        if self.items == 0 || area.max.y < 0.0 {
            return Vec::new();
        }
        let stride = match self.kind {
            Kind::Rows { stride } => stride,
            Kind::Tiles(layout) => layout.stride(),
        };
        if stride <= 0.0 {
            return Vec::new();
        }
        let first_row = (area.min.y.max(0.0) / stride).floor() as usize;
        let last_row = (area.max.y / stride).floor() as usize;
        match self.kind {
            Kind::Rows { .. } => {
                let last = last_row.min(self.items - 1);
                (first_row..=last).collect()
            }
            Kind::Tiles(layout) => {
                let mut out = Vec::new();
                let rows = layout.rows(self.items);
                for row in first_row..=last_row.min(rows.saturating_sub(1)) {
                    for col in 0..layout.columns {
                        let item = row * layout.columns + col;
                        if item >= self.items {
                            break;
                        }
                        if layout.rect(Pos2::ZERO, item).intersects(area) {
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
    pub start: Pos2,
    /// The selection when it started (Ctrl toggles from it, Shift adds to it).
    pub base: crate::selection::Selection,
    pub mods: crate::selection::Mods,
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Vec2;

    fn rows(items: usize) -> Space {
        Space {
            origin: Pos2::new(100.0, 50.0),
            clip: Rect::from_min_size(Pos2::new(100.0, 50.0), Vec2::new(500.0, 200.0)),
            kind: Kind::Rows { stride: 20.0 },
            items,
        }
    }

    #[test]
    fn a_box_over_rows_takes_every_row_it_touches() {
        let s = rows(10);
        let area = |y0: f32, y1: f32| Rect::from_min_max(Pos2::new(5.0, y0), Pos2::new(50.0, y1));
        assert_eq!(s.items_in(area(25.0, 65.0)), vec![1, 2, 3]);
        assert_eq!(
            s.items_in(area(-30.0, 5.0)),
            vec![0],
            "above the top: from row 0"
        );
        assert_eq!(
            s.items_in(area(150.0, 900.0)),
            vec![7, 8, 9],
            "past the end"
        );
        assert!(s.items_in(area(-30.0, -5.0)).is_empty());
        assert!(rows(0).items_in(area(0.0, 100.0)).is_empty());
    }

    #[test]
    fn a_box_over_tiles_takes_the_tiles_it_touches() {
        let layout = grid::Layout::new(400.0, 64.0, 16.0);
        assert!(layout.columns >= 3, "{layout:?}");
        let s = Space {
            origin: Pos2::ZERO,
            clip: Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0)),
            kind: Kind::Tiles(layout),
            items: 7,
        };
        let one = layout.rect(Pos2::ZERO, 1);
        // Inside tile 1 only.
        assert_eq!(s.items_in(one.shrink(5.0)), vec![1]);
        // From inside tile 0 to inside the tile below tile 1.
        let below = layout.rect(Pos2::ZERO, 1 + layout.columns);
        let area = Rect::from_two_pos(layout.rect(Pos2::ZERO, 0).center(), below.center());
        assert_eq!(
            s.items_in(area),
            vec![0, 1, layout.columns, layout.columns + 1]
        );
        // Past the last item: nothing more.
        let all = Rect::from_min_size(Pos2::ZERO, Vec2::splat(5000.0));
        assert_eq!(s.items_in(all), (0..7).collect::<Vec<_>>());
    }

    #[test]
    fn content_and_screen_points_round_trip() {
        let s = rows(10);
        let p = Pos2::new(130.0, 80.0);
        assert_eq!(s.to_screen(s.to_content(p)), p);
        assert_eq!(s.to_content(p), Pos2::new(30.0, 30.0));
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
