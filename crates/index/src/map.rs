//! What a map of a folder's sizes is drawn from: the largest files and
//! folders below it, as a tree, picked largest first.
//!
//! A drive has millions of files and a screen room for a few thousand, so the
//! rest is left out: a folder's size less that of its items here is what its
//! smaller files take.

use crate::store::{Slot, VolumeIndex, MAX_DEPTH};
use std::collections::{BinaryHeap, HashMap, HashSet};

/// The most items one answer holds.
pub const MAX_ITEMS: usize = 20_000;

/// One file or folder of a size map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapItem {
    /// Where its folder is in the list: always before it. The first item is
    /// the folder asked about, and its own parent.
    pub parent: u32,
    pub is_dir: bool,
    /// A file's size, or everything below a folder.
    pub size: u64,
    /// As WTF-8 (see [`crate::to_utf16`]); empty for the first.
    pub name: Vec<u8>,
}

/// A file or folder that may be in the map: its number, its folder's, and
/// its size.
pub type Candidate = (u32, u32, u64);

/// The smallest size worth offering to [`pick`] for a map of `total` bytes:
/// anything less would be a speck, and `limit` larger ones come first.
pub fn least(total: u64, limit: usize) -> u64 {
    (total / (2 * limit.max(1) as u64)).max(1)
}

/// The `limit` largest of `candidates` that are below `root`, largest first
/// (so a folder comes before what is in it): each one's number, and where
/// its folder is in the answer. `root` itself comes first.
pub fn pick(candidates: &[Candidate], root: u32, limit: usize) -> Vec<(u32, u32)> {
    let mut inside: HashMap<u32, Vec<(u64, u32)>> = HashMap::new();
    for &(id, parent, size) in candidates.iter().filter(|c| c.0 != root) {
        inside.entry(parent).or_default().push((size, id));
    }
    // (size, number, where its folder is). Reached from the root only, and
    // each folder's list is taken once: a parent loop cannot hang it.
    let mut heap = BinaryHeap::from([(u64::MAX, root, 0u32)]);
    let mut out = Vec::new();
    while let Some((_, id, parent)) = heap.pop() {
        if out.len() >= limit.max(1) {
            break;
        }
        let at = out.len() as u32;
        out.push((id, parent));
        for (size, child) in inside.remove(&id).unwrap_or_default() {
            heap.push((size, child, at));
        }
    }
    out
}

impl VolumeIndex {
    /// The map of folder `folder`: at most `limit` items ([`MAX_ITEMS`]).
    /// One pass over the volume. Needs the sizes filled in.
    pub fn size_map(&self, folder: Slot, limit: usize) -> Vec<MapItem> {
        self.size_map_without(folder, limit, &HashSet::new())
    }

    /// [`Self::size_map`] as if the folders `others` were not there (other
    /// disks, mounted below `folder`).
    pub fn size_map_without(
        &self,
        folder: Slot,
        limit: usize,
        others: &HashSet<Slot>,
    ) -> Vec<MapItem> {
        let limit = limit.min(MAX_ITEMS);
        // What the folders above lose by it.
        let mut less: HashMap<Slot, u64> = HashMap::new();
        for &other in others {
            let above = std::iter::successors(self.parent(other), |&s| self.parent(s));
            // As `VolumeIndex::carry`: ends on a loop in damaged data.
            let above: Vec<Slot> = above.take(MAX_DEPTH).collect();
            let Some(end) = above.iter().position(|&s| s == folder) else {
                continue;
            };
            // In one that is left out already.
            if above[..end].iter().any(|s| others.contains(s)) {
                continue;
            }
            for &slot in &above[..=end] {
                *less.entry(slot).or_default() += self.size(other).unwrap_or(0);
            }
        }
        let left = |slot: Slot, size: u64| size.saturating_sub(*less.get(&slot).unwrap_or(&0));
        let total = left(folder, self.size(folder).unwrap_or(0));
        let mut candidates = self.at_least(least(total, limit));
        if !others.is_empty() {
            candidates.retain(|c| !others.contains(&c.0));
            for (slot, _, size) in &mut candidates {
                *size = left(*slot, *size);
            }
        }
        pick(&candidates, folder, limit)
            .into_iter()
            .map(|(slot, parent)| MapItem {
                parent,
                is_dir: self.is_dir(slot),
                size: left(slot, self.size(slot).unwrap_or(0)),
                name: match slot == folder {
                    true => Vec::new(),
                    false => self.name(slot).unwrap_or_default().to_vec(),
                },
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Builder, JournalPos, ROOT_RECORD};

    #[test]
    fn the_largest_come_first_each_after_its_folder() {
        // 1 holds 2 (90) and 3 (10); 2 holds 4 (60) and 5 (30). 9 is elsewhere.
        let all = [(4, 2, 60), (2, 1, 90), (3, 1, 10), (5, 2, 30), (9, 8, 70)];
        assert_eq!(pick(&all, 1, 10), [(1, 0), (2, 0), (4, 1), (5, 1), (3, 0)]);
        assert_eq!(pick(&all, 1, 3), [(1, 0), (2, 0), (4, 1)]);
        assert_eq!(pick(&all, 2, 10), [(2, 0), (4, 0), (5, 0)]);
        // A loop in damaged data ends.
        assert_eq!(pick(&[(2, 3, 5), (3, 2, 5)], 2, 10).len(), 2);
        assert_eq!((least(0, 10), least(1_000, 10)), (1, 50));
    }

    #[test]
    fn a_volumes_map_leaves_out_specks_and_the_deleted() {
        let mut b = Builder::new(r"C:\");
        for (frn, parent, dir, name) in [
            (20, ROOT_RECORD, 0x10, "Videos"),
            (30, 20, 0x20, "film.mkv"),
            (31, 20, 0x20, "speck.txt"),
            (32, ROOT_RECORD, 0x20, "pagefile.sys"),
        ] {
            b.add(frn, parent, dir, name.encode_utf16()).unwrap();
        }
        let mut ix = b.finish(JournalPos::default());
        ix.set_file_sizes(|frn| match frn {
            30 => Some(900_000),
            31 => Some(4_800),
            _ => Some(100_000),
        });
        let map = ix.size_map(ix.root_slot(), 100);
        let got: Vec<(&[u8], u32, bool, u64)> = map
            .iter()
            .map(|i| (i.name.as_slice(), i.parent, i.is_dir, i.size))
            .collect();
        assert_eq!(
            got,
            [
                (&b""[..], 0, true, 1_004_800),
                (b"Videos", 0, true, 904_800),
                (b"film.mkv", 1, false, 900_000),
                (b"pagefile.sys", 0, false, 100_000),
            ]
        );
        let videos = ix.slot_of(20).unwrap();
        assert_eq!(ix.size_map(videos, 100).len(), 3, "finer inside a folder");
    }

    /// Another disk mounted in a folder does not count, nor one in that.
    #[test]
    fn a_map_leaves_other_disks_out() {
        let mut b = Builder::new("/");
        for (frn, parent, dir, name) in [
            (20, ROOT_RECORD, 0x10, "data"),
            (21, 20, 0x10, "disk"),
            (22, 21, 0x10, "inner"),
            (30, 20, 0x20, "mine"),
            (31, 21, 0x20, "film"),
            (32, 22, 0x20, "song"),
        ] {
            b.add(frn, parent, dir, name.encode_utf16()).unwrap();
        }
        let mut ix = b.finish(JournalPos::default());
        ix.set_file_sizes(|frn| Some([10, 5_000, 700][(frn as usize - 30).min(2)]));
        let slot = |frn| ix.slot_of(frn).unwrap();
        let others = HashSet::from([slot(21), slot(22)]);
        let map = |folder| {
            let map = ix.size_map_without(folder, 100, &others);
            let of = |i: MapItem| (String::from_utf8(i.name).unwrap(), i.size);
            map.into_iter().map(of).collect::<Vec<_>>()
        };
        let item = |name: &str, size| (name.to_owned(), size);
        assert_eq!(
            map(ix.root_slot()),
            [item("", 10), item("data", 10), item("mine", 10)]
        );
        // Its own map has it, without the one in it.
        assert_eq!(map(slot(21)), [item("", 5_000), item("film", 5_000)]);
    }

    #[test]
    #[ignore = "a timing: run in release"]
    fn map_timing() {
        const NAMES: u64 = 2_400_000;
        let mut b = Builder::new(r"C:\");
        for i in 0..NAMES {
            let parent = if i < 64 {
                ROOT_RECORD
            } else {
                20 + (i / 9) / 8 * 8
            };
            let attributes = if i % 8 == 0 { 0x10 } else { 0x20 };
            let name = format!("file{i}.dat");
            b.add(20 + i, parent, attributes, name.encode_utf16())
                .unwrap();
        }
        let mut ix = b.finish(JournalPos::default());
        // Few large files and many small ones, as on a disk.
        ix.set_file_sizes(|frn| Some((frn.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40).pow(2) >> 18));
        for _ in 0..5 {
            let started = std::time::Instant::now();
            let map = ix.size_map(ix.root_slot(), 6_000);
            let took = started.elapsed();
            println!("{} of {NAMES} names in {took:?}", map.len());
        }
    }
}
