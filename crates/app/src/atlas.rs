//! Where thumbnails go in atlas textures: square slots of a few fixed sizes
//! (one per thumbnail cache size, and the preview pane's two), on pages of
//! slots, the GPU side kept apart
//! (`thumbs::Gpu`).
//!
//! One texture per thumbnail cost 64 KB of video memory and a 64 KB staging
//! buffer each on DirectX 12, whatever its size: 130 MB for a grid of 462
//! screenshots (docs/BENCHMARKS.md, "Process memory").

/// Empty pixels right and below each slot's picture, so filtering at its
/// edge never reads the next slot. A whole BC7 block.
pub const GUTTER: u32 = 4;

/// One slot size and how its pages are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Class {
    /// The longest picture side a slot takes, a multiple of 4 (BC7 blocks).
    pub edge: u32,
    /// Slots per page row (and column).
    pub per_row: u32,
}

impl Class {
    /// A slot's side with its gutter.
    pub fn slot(&self) -> u32 {
        self.edge + GUTTER
    }

    /// A page's side in pixels.
    pub fn page_px(&self) -> u32 {
        self.slot() * self.per_row
    }

    pub fn slots(&self) -> u32 {
        self.per_row * self.per_row
    }
}

/// The thumbnail cache sizes (`crowbar_thumbs::cache::SIZES`), pages of
/// 1,000–2,100 px: 784 row thumbnails, 100 tiles of 96 px, 64 of 256 px.
/// Then the preview pane's large pictures (`ui::preview::preview_edge`):
/// four of 512 px, one of 1024 px, pages of about 1,030 px.
pub const CLASSES: [Class; 5] = [
    Class {
        edge: 32,
        per_row: 28,
    },
    Class {
        edge: 96,
        per_row: 10,
    },
    Class {
        edge: 256,
        per_row: 8,
    },
    Class {
        edge: 512,
        per_row: 2,
    },
    Class {
        edge: 1024,
        per_row: 1,
    },
];

/// A slot: which class, which page of it, which slot on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Spot {
    pub class: usize,
    pub page: usize,
    pub slot: u32,
}

impl Spot {
    /// The slot's top-left pixel on its page.
    pub fn origin(&self) -> (u32, u32) {
        let class = CLASSES[self.class];
        let (col, row) = (self.slot % class.per_row, self.slot / class.per_row);
        (col * class.slot(), row * class.slot())
    }
}

/// What `alloc` did besides finding a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// The slot is on a page that already has a texture.
    Existing,
    /// The slot is on a new page: make its texture.
    New,
}

/// The slots in use, per class and page. A page index stays valid while
/// the page lives; a released page's index is reused for the next new one.
#[derive(Debug, Default)]
pub struct Atlas {
    pages: [Vec<Option<Slots>>; CLASSES.len()],
}

#[derive(Debug)]
struct Slots {
    /// Free slots, the lowest last (taken first).
    free: Vec<u32>,
    used: u32,
}

impl Atlas {
    /// The smallest class whose slots take a `width` x `height` picture
    /// (BC7-padded), or `None` if it is larger than the largest.
    pub fn class_for(width: u32, height: u32) -> Option<usize> {
        let side = width.max(height);
        CLASSES.iter().position(|c| side <= c.edge)
    }

    /// A free slot of `class`, on a new page if every page is full.
    pub fn alloc(&mut self, class: usize) -> (Spot, Page) {
        let pages = &mut self.pages[class];
        let open = pages
            .iter()
            .position(|p| p.as_ref().is_some_and(|s| !s.free.is_empty()));
        let (page, made) = match open {
            Some(page) => (page, Page::Existing),
            None => {
                let slots = Slots {
                    free: (0..CLASSES[class].slots()).rev().collect(),
                    used: 0,
                };
                match pages.iter().position(Option::is_none) {
                    Some(gap) => {
                        pages[gap] = Some(slots);
                        (gap, Page::New)
                    }
                    None => {
                        pages.push(Some(slots));
                        (pages.len() - 1, Page::New)
                    }
                }
            }
        };
        // The page was just found or made with a free slot.
        let slots = pages[page].as_mut().map(|s| {
            s.used += 1;
            s.free.pop()
        });
        let slot = slots.flatten().unwrap_or(0);
        (Spot { class, page, slot }, made)
    }

    /// Frees `spot`. True when its page is now empty and released (free its
    /// texture): an empty page is kept only while it is its class's last one.
    pub fn free(&mut self, spot: Spot) -> bool {
        let pages = &mut self.pages[spot.class];
        let Some(Some(slots)) = pages.get_mut(spot.page) else {
            return false;
        };
        if slots.free.contains(&spot.slot) {
            return false;
        }
        slots.free.push(spot.slot);
        slots.used -= 1;
        if slots.used > 0 {
            return false;
        }
        let others = pages
            .iter()
            .enumerate()
            .any(|(i, p)| i != spot.page && p.is_some());
        if others {
            pages[spot.page] = None;
        }
        others
    }

    /// Pages that have a texture, for all classes.
    #[cfg(test)]
    pub fn pages(&self) -> usize {
        self.pages.iter().flatten().filter(|p| p.is_some()).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_fit_bc7_blocks_and_a_texture() {
        for c in CLASSES {
            assert_eq!(c.edge % 4, 0);
            assert_eq!(c.slot() % 4, 0);
            // Within the device limit egui asks for (8192).
            assert!(c.page_px() <= 8192, "{c:?}");
        }
        assert_eq!(Atlas::class_for(32, 18), Some(0));
        assert_eq!(Atlas::class_for(33, 4), Some(1));
        assert_eq!(Atlas::class_for(96, 54), Some(1));
        assert_eq!(Atlas::class_for(192, 256), Some(2));
        assert_eq!(Atlas::class_for(260, 4), Some(3));
        // The preview pane's sizes have slots (they used to fail to upload,
        // so the preview showed the icon).
        assert_eq!(Atlas::class_for(512, 384), Some(3));
        assert_eq!(Atlas::class_for(1024, 683), Some(4));
        assert_eq!(Atlas::class_for(1028, 4), None);
    }

    #[test]
    fn slots_fill_a_page_then_open_the_next() {
        let mut a = Atlas::default();
        let n = CLASSES[2].slots();
        let spots: Vec<Spot> = (0..n)
            .map(|i| {
                let (spot, page) = a.alloc(2);
                assert_eq!(page, if i == 0 { Page::New } else { Page::Existing });
                spot
            })
            .collect();
        assert!(spots.iter().all(|s| s.page == 0));
        assert_eq!(spots[0].origin(), (0, 0));
        assert_eq!(spots[1].origin(), (260, 0));
        assert_eq!(spots[8].origin(), (0, 260));
        let (next, page) = a.alloc(2);
        assert_eq!((next.page, next.slot, page), (1, 0, Page::New));
        assert_eq!(a.pages(), 2);
        // A freed slot is used again before the second page's free ones.
        assert!(!a.free(spots[5]));
        assert!(!a.free(spots[5]), "freeing twice does nothing");
        assert_eq!(a.alloc(2).0, spots[5]);
    }

    #[test]
    fn an_empty_page_is_released_unless_it_is_the_last() {
        let mut a = Atlas::default();
        let (first, _) = a.alloc(1);
        assert!(!a.free(first), "the class's only page stays");
        assert_eq!(a.pages(), 1);
        let full: Vec<Spot> = (0..CLASSES[1].slots()).map(|_| a.alloc(1).0).collect();
        let (second, made) = a.alloc(1);
        assert_eq!((second.page, made), (1, Page::New));
        assert!(a.free(second), "an empty page with another one is released");
        assert_eq!(a.pages(), 1);
        // Its index is reused for the next new page.
        let (again, made) = a.alloc(1);
        assert_eq!((again.page, made), (1, Page::New));
        for spot in full {
            a.free(spot);
        }
        assert_eq!(a.pages(), 1, "page 0 released, page 1 kept");
        assert_eq!(a.alloc(0).1, Page::New, "classes have pages of their own");
    }
}
