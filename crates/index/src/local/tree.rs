//! A [`VolumeIndex`] with what keeping it current by looking takes: the
//! children of every folder, when each folder last changed, and the files
//! changed lately.

use super::noise;
use crate::persist::Saved;
use crate::store::{Slot, VolumeIndex};
use std::collections::HashMap;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

pub const NONE: Slot = Slot::MAX;
pub const DIRECTORY: u32 = 0x10;
pub const HIDDEN: u32 = 0x2;
/// A symbolic link (Windows calls it a reparse point).
pub const LINK: u32 = 0x400;
pub(super) use crate::store::UNREAD;
/// How many changed files are remembered.
const RECENT: usize = 256;

/// What a folder holds, as read from the disk.
#[derive(Debug, Default)]
pub struct Listing {
    /// Names back to back: one buffer, not one allocation a file.
    names: Vec<u8>,
    items: Vec<Item>,
}

#[derive(Debug)]
struct Item {
    /// Where the name ends in `names`; it starts where the last one ended.
    end: usize,
    attributes: u32,
    size: u64,
    /// 100 ns units since 1601; 0 for a folder.
    modified: i64,
}

/// One file or folder of a [`Listing`].
#[derive(Debug, Clone, Copy)]
pub struct Found<'a> {
    pub name: &'a [u8],
    pub attributes: u32,
    pub size: u64,
    pub modified: i64,
}

/// A name in a folder that changed, and what is there now.
#[derive(Debug)]
pub struct Renewed {
    pub name: Vec<u8>,
    /// Attributes, size and time of change (as in [`Found`]); none: gone.
    pub found: Option<(u32, u64, i64)>,
    /// When it arrived, for a new or moved file: its own time can be old.
    pub arrived: Option<i64>,
}

impl Listing {
    pub fn push(&mut self, found: Found<'_>) {
        self.names.extend_from_slice(found.name);
        self.items.push(Item {
            end: self.names.len(),
            attributes: found.attributes,
            size: found.size,
            modified: found.modified,
        });
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// The same, but for `names`, which were looked at later.
    pub fn renewed(&self, names: &[Renewed]) -> Listing {
        let later: std::collections::HashSet<&[u8]> =
            names.iter().map(|n| n.name.as_slice()).collect();
        let mut new = Listing::default();
        for found in self.iter().filter(|f| !later.contains(f.name)) {
            new.push(found);
        }
        for renewed in names {
            if let Some((attributes, size, modified)) = renewed.found {
                new.push(Found {
                    name: &renewed.name,
                    attributes,
                    size,
                    modified,
                });
            }
        }
        new
    }

    pub fn iter(&self) -> impl Iterator<Item = Found<'_>> {
        let mut start = 0;
        self.items.iter().map(move |i| {
            let name = &self.names[start..i.end];
            start = i.end;
            Found {
                name,
                attributes: i.attributes,
                size: i.size,
                modified: i.modified,
            }
        })
    }
}

/// What a change to the tree did.
#[derive(Debug, Default)]
pub struct Applied {
    /// Files and folders added, removed or resized.
    pub changes: usize,
    /// Folders that are new: to be read.
    pub new: Vec<Slot>,
    /// Folders that are gone.
    pub gone: Vec<Slot>,
}

#[derive(Debug, Clone, Copy)]
struct Dir {
    /// Its first child; the others follow in `Tree::next`.
    first: Slot,
    /// When it last changed (its ctime, ns since 1970) as of the last read;
    /// 0: read it again.
    stamp: i64,
}

pub struct Tree {
    pub ix: VolumeIndex,
    /// The next child of the same folder, for every slot.
    next: Vec<Slot>,
    dirs: HashMap<Slot, Dir>,
    /// Files changed lately and when (100 ns since 1601), oldest first.
    recent: Vec<(Slot, i64)>,
    /// Files changed after this may be news (100 ns since 1601).
    pub news_since: i64,
    /// When every folder was last read, not only the changed ones (seconds
    /// since 1970).
    pub full_at: u64,
}

/// Everything saved: the index as on Windows, and what is only here.
#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(crate) struct SavedTree {
    pub index: Saved,
    /// Each folder's slot (in `index`) and stamp.
    pub stamps: Vec<(u32, i64)>,
    pub recent: Vec<(u32, i64)>,
    pub full_at: u64,
}

impl Tree {
    /// A tree of only its root. `root` ends with `/`.
    pub fn new(root: String) -> io::Result<Self> {
        let ix = VolumeIndex::local(root)?;
        let root = Dir {
            first: NONE,
            stamp: 0,
        };
        Ok(Self {
            next: vec![NONE],
            dirs: HashMap::from([(ix.root_slot(), root)]),
            ix,
            recent: Vec::new(),
            news_since: 0,
            full_at: 0,
        })
    }

    pub fn is_folder(&self, slot: Slot) -> bool {
        self.dirs.contains_key(&slot)
    }

    pub fn stamp(&self, slot: Slot) -> Option<i64> {
        self.dirs.get(&slot).map(|d| d.stamp)
    }

    pub fn set_stamp(&mut self, slot: Slot, stamp: i64) {
        if let Some(d) = self.dirs.get_mut(&slot) {
            d.stamp = stamp;
        }
    }

    /// The folder `slot` is there but was not read: only `listing` (what
    /// leads to a disk mounted below it, mostly nothing) is known of it.
    pub fn apply_unread(&mut self, slot: Slot, stamp: i64, listing: &Listing) -> Applied {
        let applied = self.apply(slot, stamp, listing);
        if self.is_folder(slot) {
            self.mark(slot, true);
        }
        applied
    }

    fn mark(&mut self, slot: Slot, unread: bool) {
        let old = self.ix.attributes(slot).unwrap_or(DIRECTORY);
        let new = if unread { old | UNREAD } else { old & !UNREAD };
        self.ix.set_attributes_local(slot, new);
    }

    /// Whether `slot`'s files are in the index.
    pub fn is_read(&self, slot: Slot) -> bool {
        self.ix.attributes(slot).is_some_and(|a| a & UNREAD == 0)
    }

    pub fn children(&self, folder: Slot) -> impl Iterator<Item = Slot> + '_ {
        let mut at = self.dirs.get(&folder).map_or(NONE, |d| d.first);
        std::iter::from_fn(move || {
            let slot = at;
            at = *self.next.get(slot as usize)?;
            Some(slot)
        })
    }

    /// The folders right inside `folder`.
    pub fn folders(&self, folder: Slot) -> impl Iterator<Item = Slot> + '_ {
        self.children(folder).filter(|s| self.is_folder(*s))
    }

    /// Every folder, parents mostly before what is in them.
    pub fn all_folders(&self) -> Vec<Slot> {
        let mut all: Vec<Slot> = self.dirs.keys().copied().collect();
        all.sort_unstable();
        all
    }

    /// `folder` and every folder below it.
    pub fn folders_below(&self, folder: Slot) -> Vec<Slot> {
        let mut all = vec![folder];
        let mut at = 0;
        while let Some(&f) = all.get(at) {
            all.extend(self.folders(f));
            at += 1;
        }
        all
    }

    pub fn child(&self, folder: Slot, name: &[u8]) -> Option<Slot> {
        self.children(folder)
            .find(|&s| self.ix.name(s) == Some(name))
    }

    /// The slot of `path`, following no links. None if it is not in the
    /// index.
    pub fn slot_of(&self, path: &Path) -> Option<Slot> {
        let below = path.strip_prefix(self.ix.root()).ok()?;
        let mut at = self.ix.root_slot();
        for part in below.components() {
            match part {
                std::path::Component::Normal(name) => at = self.child(at, name.as_bytes())?,
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        Some(at)
    }

    /// `slot`'s path as the disk's own bytes.
    pub fn path(&self, slot: Slot) -> Option<PathBuf> {
        let bytes = self.ix.path_wtf8(slot)?;
        Some(std::ffi::OsString::from_vec(bytes).into())
    }

    /// `slot`'s path from the tree's own root (which is `/`, but in tests).
    pub fn path_below(&self, slot: Slot) -> Option<Vec<u8>> {
        let path = self.ix.path_wtf8(slot)?;
        path.get(self.ix.root().len().saturating_sub(1)..)
            .map(|p| p.to_vec())
    }

    /// Makes `folder` hold what `listing` says.
    pub fn apply(&mut self, folder: Slot, stamp: i64, listing: &Listing) -> Applied {
        let mut applied = Applied::default();
        if !self.is_folder(folder) {
            return applied; // removed meanwhile
        }
        let old: Vec<Slot> = self.children(folder).collect();
        // A folder read for the first time has nothing to compare with.
        let known: HashMap<Vec<u8>, Slot> = old
            .iter()
            .filter_map(|&s| Some((self.ix.name(s)?.to_vec(), s)))
            .collect();
        let mut kept = std::collections::HashSet::new();
        let mut news = News::of(folder);
        let mut chain = Vec::with_capacity(listing.len());
        for found in listing.iter() {
            let (before, slot) = match known.get(found.name).copied() {
                Some(slot) if self.same_kind(slot, &found) => {
                    kept.insert(slot);
                    let resized = !self.is_folder(slot) && self.ix.resize_local(slot, found.size);
                    let dated = self.ix.date_local(slot, found.modified);
                    applied.changes += usize::from(resized || dated);
                    (Some(resized), slot)
                }
                _ => match self.add(folder, &found, &mut applied) {
                    Some(slot) => (None, slot),
                    None => continue, // full
                },
            };
            chain.push(slot);
            // Written since the last look, new, or another size.
            if before != Some(false) || found.modified > self.news_since {
                news.note(self, slot, &found, found.modified);
            }
        }
        for slot in old {
            if !kept.contains(&slot) {
                self.remove(slot, &mut applied);
            }
        }
        self.link(folder, &chain);
        self.set_stamp(folder, stamp);
        self.mark(folder, false);
        applied
    }

    /// Some names in `folder` changed.
    pub fn apply_names(&mut self, folder: Slot, names: &[Renewed]) -> Applied {
        let mut applied = Applied::default();
        if !self.is_folder(folder) {
            return applied;
        }
        let mut wanted: HashMap<&[u8], Option<Slot>> =
            names.iter().map(|n| (n.name.as_slice(), None)).collect();
        for slot in self.children(folder) {
            if let Some(place) = self.ix.name(slot).and_then(|n| wanted.get_mut(n)) {
                *place = Some(slot);
            }
        }
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        let mut news = News::of(folder);
        for renewed in names {
            let old = wanted.get(renewed.name.as_slice()).copied().flatten();
            let found = renewed.found.map(|(attributes, size, modified)| Found {
                name: &renewed.name,
                attributes,
                size,
                modified,
            });
            let kept = old.filter(|&s| found.is_some_and(|f| self.same_kind(s, &f)));
            if let (Some(slot), None) = (old, kept) {
                self.remove(slot, &mut applied);
                removed.push(slot);
            }
            let Some(found) = found else { continue };
            let slot = match kept {
                Some(slot) => {
                    let resized = !self.is_folder(slot) && self.ix.resize_local(slot, found.size);
                    let dated = self.ix.date_local(slot, found.modified);
                    applied.changes += usize::from(resized || dated);
                    slot
                }
                None => {
                    let Some(slot) = self.add(folder, &found, &mut applied) else {
                        continue;
                    };
                    added.push(slot);
                    slot
                }
            };
            news.note(
                self,
                slot,
                &found,
                renewed.arrived.unwrap_or(found.modified),
            );
        }
        if !added.is_empty() || !removed.is_empty() {
            let removed: std::collections::HashSet<Slot> = removed.into_iter().collect();
            added.extend(self.children(folder).filter(|s| !removed.contains(s)));
            self.link(folder, &added);
        }
        applied
    }

    fn same_kind(&self, slot: Slot, found: &Found<'_>) -> bool {
        let kind = DIRECTORY | LINK;
        self.ix
            .attributes(slot)
            .is_some_and(|a| a & kind == found.attributes & kind)
    }

    fn add(&mut self, folder: Slot, found: &Found<'_>, applied: &mut Applied) -> Option<Slot> {
        let slot = self
            .ix
            .push_local(folder, found.attributes, found.name, found.size)
            .ok()?;
        self.ix.date_local(slot, found.modified);
        self.next.resize(slot as usize + 1, NONE);
        if found.attributes & DIRECTORY != 0 {
            let dir = Dir {
                first: NONE,
                stamp: 0,
            };
            self.dirs.insert(slot, dir);
            applied.new.push(slot);
        }
        applied.changes += 1;
        Some(slot)
    }

    /// Removes `slot` and everything below it. Its folder's chain is the
    /// caller's to mend.
    fn remove(&mut self, slot: Slot, applied: &mut Applied) {
        let mut all = vec![slot];
        while let Some(s) = all.pop() {
            // The folder first: see `remove_local`.
            self.ix.remove_local(s);
            applied.changes += 1;
            if self.is_folder(s) {
                all.extend(self.children(s));
                self.dirs.remove(&s);
                applied.gone.push(s);
            }
        }
    }

    fn link(&mut self, folder: Slot, chain: &[Slot]) {
        for (i, &slot) in chain.iter().enumerate() {
            self.next[slot as usize] = chain.get(i + 1).copied().unwrap_or(NONE);
        }
        if let Some(d) = self.dirs.get_mut(&folder) {
            d.first = chain.first().copied().unwrap_or(NONE);
        }
    }

    /// Files changed lately, newest first, that are still there.
    pub fn recent(&self) -> impl Iterator<Item = (Slot, i64)> + '_ {
        self.recent
            .iter()
            .rev()
            .copied()
            .filter(|(s, _)| self.ix.name(*s).is_some())
    }

    fn note(&mut self, slot: Slot, time: i64) {
        let full = self.recent.len() >= RECENT;
        if full && self.recent.first().is_some_and(|r| time <= r.1) {
            return;
        }
        if let Some(at) = self.recent.iter().position(|r| r.0 == slot) {
            if self.recent[at].1 >= time {
                return;
            }
            self.recent.remove(at);
        } else if full {
            // Files gone since make room first.
            let dead = self
                .recent
                .iter()
                .position(|r| self.ix.name(r.0).is_none())
                .unwrap_or(0);
            self.recent.remove(dead);
        }
        let at = self.recent.partition_point(|r| r.1 <= time);
        self.recent.insert(at, (slot, time));
    }

    /// Heap bytes held.
    pub fn memory(&self) -> usize {
        // A hash map keeps about 1/8 of its places free, and a byte a place.
        let dirs = self.dirs.capacity() * 8 / 7 * (size_of::<(Slot, Dir)>() + 1);
        self.ix.memory_bytes() + self.next.capacity() * size_of::<Slot>() + dirs
    }

    /// Whether removed files take enough room to be worth compacting.
    pub fn is_wasteful(&self) -> bool {
        self.ix.dead() > 10_000 && self.ix.dead() > self.ix.slot_count() / 4
    }

    /// Frees what removed files took. Slots change: the answer gives each
    /// old slot's new one ([`NONE`] for the dead).
    pub fn compact(&mut self) -> io::Result<Vec<Slot>> {
        let moved = self.ix.compact_local()?;
        let to = |s: Slot| moved.get(s as usize).copied().unwrap_or(NONE);
        let mut next = vec![NONE; self.ix.slot_count()];
        for (old, &n) in self.next.iter().enumerate() {
            if let Some(place) = next.get_mut(to(old as Slot) as usize) {
                *place = to(n);
            }
        }
        self.next = next;
        self.dirs = self
            .dirs
            .iter()
            .map(|(&s, d)| {
                let first = to(d.first);
                (to(s), Dir { first, ..*d })
            })
            .collect();
        self.recent.retain_mut(|r| {
            r.0 = to(r.0);
            r.0 != NONE
        });
        Ok(moved)
    }

    pub(crate) fn to_saved(&self) -> io::Result<SavedTree> {
        let mut slots = vec![NONE; self.ix.slot_count()];
        let mut next = 0;
        for (slot, to) in slots.iter_mut().enumerate() {
            if self.ix.attributes(slot as Slot).is_some() {
                *to = next;
                next += 1;
            }
        }
        let to = |s: Slot| slots[s as usize];
        Ok(SavedTree {
            index: self.ix.to_saved()?,
            stamps: self
                .all_folders()
                .into_iter()
                .map(|s| (to(s), self.stamp(s).unwrap_or(0)))
                .collect(),
            recent: self
                .recent
                .iter()
                .filter(|r| self.ix.name(r.0).is_some())
                .map(|&(s, t)| (to(s), t))
                .collect(),
            full_at: self.full_at,
        })
    }

    /// The tree as saved. The index is checked as on Windows; the children
    /// are linked again from the parents, so they cannot be wrong.
    pub(crate) fn from_saved(saved: SavedTree) -> io::Result<Self> {
        let ix = VolumeIndex::from_saved_local(saved.index)?;
        let mut stamps: HashMap<Slot, i64> = saved.stamps.into_iter().collect();
        let count = ix.slot_count();
        let mut dirs = HashMap::with_capacity(stamps.len());
        let mut next = vec![NONE; count];
        for slot in 0..count as Slot {
            if ix.is_dir(slot) {
                let stamp = stamps.remove(&slot).unwrap_or(0);
                dirs.insert(slot, Dir { first: NONE, stamp });
            }
        }
        for slot in 0..count as Slot {
            if slot == ix.root_slot() {
                continue;
            }
            // Parents come before their children, so no loop gets through.
            let parent = ix.parent(slot).filter(|p| *p < slot);
            let Some(d) = parent.and_then(|p| dirs.get_mut(&p)) else {
                return Err(crate::persist::corrupt(format!(
                    "slot {slot} has no folder"
                )));
            };
            next[slot as usize] = d.first;
            d.first = slot;
        }
        let recent = saved
            .recent
            .into_iter()
            .filter(|r| (r.0 as usize) < count && r.0 != ix.root_slot())
            .take(RECENT)
            .collect();
        Ok(Self {
            ix,
            next,
            dirs,
            recent,
            news_since: 0,
            full_at: saved.full_at,
        })
    }
}

/// Decides which changes in one folder are worth showing. The folder's path
/// is looked at once, and only when a file asks.
struct News {
    folder: Slot,
    noise: Option<bool>,
}

impl News {
    fn of(folder: Slot) -> Self {
        Self {
            folder,
            noise: None,
        }
    }

    fn note(&mut self, tree: &mut Tree, slot: Slot, found: &Found<'_>, time: i64) {
        let full = tree.recent.len() >= RECENT;
        if found.attributes & (DIRECTORY | LINK) != 0
            || time == 0
            || (full && tree.recent.first().is_some_and(|r| time <= r.1))
            || noise::is_noise_name(found.name)
        {
            return;
        }
        let noise = *self.noise.get_or_insert_with(|| {
            let path = tree.path_below(self.folder);
            path.is_none_or(|p| noise::is_noise_folder(&p))
        });
        if !noise {
            tree.note(slot, time);
        }
    }
}
