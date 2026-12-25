//! The in-memory index of one volume.
//!
//! Slots are never reused: a deleted file's node is marked dead and its name
//! bytes stay in the buffers until the index is compacted (when it is saved,
//! and once they are a good part of it: [`VolumeIndex::is_wasteful`]).
//! So a child whose parent was deleted without its own delete record (a missed
//! change) points at a dead node and has no path, rather than a wrong one.
//!
//! Once sizes are filled in ([`VolumeIndex::set_file_sizes`]), every file
//! holds its size and every folder the total of everything below it. Deletes,
//! moves and new sizes ([`VolumeIndex::set_size`]) carry the difference up to
//! the root, so a folder's total is always one lookup away.

use crate::persist::{corrupt, Saved, SavedNode};
use crate::proto::Details;
use crate::record::UsnRecord;
use crate::wtf8;
use std::io;
use std::num::NonZeroU32;
use std::path::PathBuf;

/// What the Linux index needs on top.
#[cfg(target_os = "linux")]
mod linux;

/// MFT record number of a volume's root folder.
pub const ROOT_RECORD: u64 = 5;
/// The record number is the low 48 bits of a file reference number.
const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// Records below 16 are NTFS's own metadata files (`$MFT`, `$LogFile`, ...),
/// except the root folder.
const FIRST_USER_RECORD: u64 = 16;
/// Larger record numbers are refused rather than sizing `by_record` for them
/// (it would take 4 bytes per possible record). 268M files on one volume.
const MAX_RECORD: u64 = 1 << 28;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
/// A folder whose files are not in the index: not allowed to read it, or on
/// something that is not indexed (Linux only). No Windows attribute.
pub(crate) const UNREAD: u32 = 0x8000_0000;
/// The unnamed stream was overwritten, extended or truncated.
const USN_REASON_DATA: u32 = 0x1 | 0x2 | 0x4;
const USN_REASON_FILE_DELETE: u32 = 0x200;
const USN_REASON_RENAME_OLD_NAME: u32 = 0x1000;
const USN_REASON_RENAME_NEW_NAME: u32 = 0x2000;
const USN_REASON_HARD_LINK_CHANGE: u32 = 0x1_0000;
const USN_REASON_FILE_CREATE: u32 = 0x100;
const USN_REASON_CLOSE: u32 = 0x8000_0000;
/// Its dates or attributes were set: how a copy gets the original's date.
const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x8000;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
/// How many recently changed files each volume remembers.
const RECENT_CAP: usize = 256;
/// No path has more levels: NTFS paths stop at 32,767 UTF-16 units, at least
/// 2 per level. Stops path building on a parent loop in damaged data.
pub(crate) const MAX_DEPTH: usize = 16_384;
const NONE: Slot = Slot::MAX;

/// A file's or folder's position in a [`VolumeIndex`].
pub type Slot = u32;

/// A byte range in one of the name buffers.
#[derive(Clone, Copy, Debug)]
struct Span {
    off: u32,
    len: u32,
}

#[derive(Clone, Debug)]
struct Node {
    /// File reference number. A sequence number of 0 means "any" (the root, when
    /// the volume did not report it and it was added here). 0 marks a dead node
    /// (record 0 is `$MFT`, which is never stored).
    frn: u64,
    parent: Slot,
    attributes: u32,
    name: Span,
    /// A file's size, or a folder's total; 0 until sizes are filled in.
    size: u64,
}

/// A `FILETIME` (100 ns since 1601) as the index keeps it: seconds since
/// 1970, 0 for none. Earlier ones count as 1970.
pub(crate) fn date(filetime: i64) -> u32 {
    const UNIX_EPOCH: i64 = 11_644_473_600;
    if filetime == 0 {
        return 0;
    }
    let seconds = filetime.div_euclid(10_000_000) - UNIX_EPOCH;
    seconds.clamp(1, u32::MAX.into()) as u32
}

/// Where the volume's change journal stood when the index was read: changes
/// from `next_usn` on are not in it yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JournalPos {
    pub id: u64,
    pub next_usn: i64,
}

/// What [`VolumeIndex::apply`] did with a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Added,
    /// Renamed, moved or new attributes.
    Updated,
    Removed,
    /// Nothing to do: already up to date, NTFS metadata, or a record kind the
    /// index does not follow.
    None,
}

/// Every file and folder of one volume: names, parents and attributes.
#[derive(Debug)]
pub struct VolumeIndex {
    /// The volume's root as a path, `C:\`.
    root: String,
    nodes: Vec<Node>,
    /// When each node was last changed (see [`date`]); 0 for folders. Beside
    /// the nodes: inside, alignment would double its size.
    dates: Vec<u32>,
    /// Slot of each MFT record number, or `NONE`.
    by_record: Vec<Slot>,
    /// Names as WTF-8, back to back.
    names: Vec<u8>,
    root_slot: Slot,
    journal: JournalPos,
    /// Live nodes, the root included.
    live: usize,
    /// Name bytes (both buffers) that belong to dead nodes or old names.
    garbage: usize,
    /// Built or loaded: from now on the buffers grow by small steps, not by
    /// doubling (see [`make_room`]).
    settled: bool,
    /// Sizes are filled in and kept current.
    sized: bool,
    /// Files new or changed since [`Self::take_resized`]: their size and date
    /// have to be asked of the file system (journal records carry none).
    resized: Vec<u64>,
    /// Files that got or lost a name (a hard link) since
    /// [`Self::take_relinked`]: the one name kept here may be gone.
    relinked: Vec<u64>,
    /// Files written, made or renamed lately, as (reference number, time),
    /// newest last; at most [`RECENT_CAP`]. Not saved.
    recent: std::collections::VecDeque<(u64, i64)>,
}

impl VolumeIndex {
    fn empty(root: String) -> Self {
        Self {
            root,
            nodes: Vec::new(),
            dates: Vec::new(),
            by_record: Vec::new(),
            names: Vec::new(),
            root_slot: NONE,
            journal: JournalPos::default(),
            live: 0,
            garbage: 0,
            settled: false,
            sized: false,
            resized: Vec::new(),
            relinked: Vec::new(),
            recent: std::collections::VecDeque::new(),
        }
    }

    /// The volume's root, `C:\`.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Files and folders, not counting the root.
    pub fn len(&self) -> usize {
        self.live.saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One past the highest slot (dead slots included): the range to scan.
    pub fn slot_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn root_slot(&self) -> Slot {
        self.root_slot
    }

    /// How many folders down from the root `slot` is (a file in the root is
    /// at depth 1); `usize::MAX` without a path.
    pub fn depth(&self, slot: Slot) -> usize {
        let mut depth = 0;
        let mut at = slot;
        while at != self.root_slot {
            match self.node(at) {
                Some(node) if depth < MAX_DEPTH => {
                    depth += 1;
                    at = node.parent;
                }
                _ => return usize::MAX,
            }
        }
        depth
    }

    /// Every live slot except the root's.
    pub fn slots(&self) -> impl Iterator<Item = Slot> + '_ {
        let root = self.root_slot;
        (0..self.nodes.len() as Slot).filter(move |&s| s != root && self.node(s).is_some())
    }

    pub fn journal(&self) -> JournalPos {
        self.journal
    }

    /// Records that changes up to `pos.next_usn` are applied.
    pub fn set_journal(&mut self, pos: JournalPos) {
        self.journal = pos;
    }

    /// Name bytes no live node uses any more (freed when compacted).
    pub fn garbage_bytes(&self) -> usize {
        self.garbage
    }

    /// The slot of the file with reference number `frn`: same MFT record, and
    /// the same sequence number unless either is 0.
    pub fn slot_of(&self, frn: u64) -> Option<Slot> {
        let slot = *self.by_record.get((frn & RECORD_MASK) as usize)?;
        let node = self.node(slot)?;
        let (want, have) = (frn >> 48, node.frn >> 48);
        (want == 0 || have == 0 || want == have).then_some(slot)
    }

    /// Applies one change-journal record: a delete removes the file, anything
    /// else adds it or brings its name, parent and attributes up to date.
    /// Applying a record twice, or one the index already reflects, changes
    /// nothing, so records from while the volume was being read are safe: at
    /// the last of them every name and parent is right. On the way there an
    /// older record can put a folder below one that is inside it by now, so
    /// [`Self::add_up_folders`] has to follow.
    pub fn apply(&mut self, r: &UsnRecord<'_>) -> io::Result<Change> {
        let change = self.apply_record(r)?;
        if noteworthy(r) {
            self.note_recent(r.frn, r.time);
        }
        Ok(change)
    }

    fn note_recent(&mut self, frn: u64, time: i64) {
        if let Some(at) = self.recent.iter().position(|&(f, _)| f == frn) {
            self.recent.remove(at);
        }
        if self.recent.len() == RECENT_CAP {
            self.recent.pop_front();
        }
        self.recent.push_back((frn, time));
    }

    /// Files written, made or renamed lately, newest first, with the time
    /// of the change (100 ns since 1601). Files deleted since are left out.
    pub fn recent(&self) -> impl Iterator<Item = (Slot, i64)> + '_ {
        self.recent
            .iter()
            .rev()
            .filter_map(|&(frn, time)| Some((self.slot_of(frn)?, time)))
    }

    /// Whether a folder above `slot` is hidden or a system folder (AppData,
    /// ProgramData, the Recycle Bin).
    pub fn under_hidden(&self, slot: Slot) -> bool {
        let mut at = self.parent(slot);
        for _ in 0..MAX_DEPTH {
            let Some(s) = at else {
                return false;
            };
            if s == self.root_slot {
                return false;
            }
            let attrs = self.attributes(s).unwrap_or(0);
            if attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 {
                return true;
            }
            at = self.parent(s);
        }
        false
    }

    fn apply_record(&mut self, r: &UsnRecord<'_>) -> io::Result<Change> {
        let record = r.frn & RECORD_MASK;
        if record < FIRST_USER_RECORD {
            return Ok(Change::None);
        }
        if r.reason & USN_REASON_FILE_DELETE != 0 {
            return Ok(match self.slot_of(r.frn) {
                Some(slot) => {
                    self.kill(slot);
                    Change::Removed
                }
                None => Change::None,
            });
        }
        // The old-name record carries the name being left; the new-name record
        // that follows carries the one to keep.
        let old_name_only = r.reason & (USN_REASON_RENAME_OLD_NAME | USN_REASON_RENAME_NEW_NAME)
            == USN_REASON_RENAME_OLD_NAME;
        if old_name_only {
            return Ok(Change::None);
        }
        if self.sized
            && r.reason & (USN_REASON_DATA | USN_REASON_FILE_CREATE | USN_REASON_BASIC_INFO_CHANGE)
                != 0
            && r.attributes & FILE_ATTRIBUTE_DIRECTORY == 0
        {
            self.resized.push(r.frn);
        }
        if r.reason & USN_REASON_HARD_LINK_CHANGE != 0 {
            self.relinked.push(r.frn);
        }
        let parent = self.slot_of(r.parent).unwrap_or(NONE);
        let Some(slot) = self.slot_of(r.frn) else {
            // A node left for this record number belongs to a deleted file
            // whose delete was missed (its sequence number differs).
            if let Some(&stale) = self.by_record.get(record as usize) {
                if stale != NONE {
                    self.kill(stale);
                }
            }
            self.insert(r.frn, parent, r.attributes, r.name_units())?;
            return Ok(Change::Added);
        };
        // It does not say whether a link was added or removed, and can name any
        // of the file's links.
        if r.reason & USN_REASON_HARD_LINK_CHANGE != 0 {
            return Ok(Change::None);
        }
        let mut name = Vec::new();
        wtf8::push_utf16(&mut name, r.name_units());
        let node = &self.nodes[slot as usize];
        let same_name = self.bytes(&self.names, node.name) == name.as_slice();
        if same_name && node.parent == parent && node.attributes == r.attributes {
            return Ok(Change::None);
        }
        if !same_name {
            let old = node.name.len as usize;
            make_room(&mut self.names, name.len(), self.settled);
            let name = push_span(&mut self.names, |buf| buf.extend_from_slice(&name))?;
            self.garbage += old;
            self.nodes[slot as usize].name = name;
        }
        let old_parent = self.nodes[slot as usize].parent;
        if old_parent != parent {
            // Moved: its size leaves the old folders and joins the new ones.
            let size = self.nodes[slot as usize].size;
            self.carry(old_parent, size, false);
            self.carry(parent, size, true);
        }
        let node = &mut self.nodes[slot as usize];
        node.parent = parent;
        node.attributes = r.attributes;
        Ok(Change::Updated)
    }

    /// Whether sizes are filled in and followed.
    pub fn has_sizes(&self) -> bool {
        self.sized
    }

    /// A file's size or a folder's total, once sizes are filled in.
    pub fn size(&self, slot: Slot) -> Option<u64> {
        self.node(slot).filter(|_| self.sized).map(|n| n.size)
    }

    /// When a file was last changed, in seconds since 1970, if known.
    pub fn modified(&self, slot: Slot) -> Option<i64> {
        let date = *self.dates.get(slot as usize)?;
        (date != 0 && self.node(slot).is_some()).then(|| date.into())
    }

    /// A file's size and date for a search result. None where the disk has to
    /// be asked: for a folder (it has no date here, and its size is a total),
    /// before sizes are filled in, and for a date that is not known or past
    /// what [`date`] holds. (One before 1970 comes as 1970: files with no date
    /// of their own have the first second of it, all of a Flatpak's do.)
    pub fn details(&self, slot: Slot) -> Option<Details> {
        let node = self.node(slot).filter(|_| self.sized)?;
        if node.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return None;
        }
        let modified = *self.dates.get(slot as usize)?;
        Some(Details {
            size: node.size,
            modified: NonZeroU32::new(modified).filter(|&m| m != NonZeroU32::MAX)?,
        })
    }

    /// The reference numbers of every live file (not folder), in record order.
    pub fn file_references(&self) -> Vec<u64> {
        let mut frns: Vec<u64> = self
            .nodes
            .iter()
            .filter(|n| n.frn != 0 && n.attributes & FILE_ATTRIBUTE_DIRECTORY == 0)
            .map(|n| n.frn)
            .collect();
        frns.sort_unstable_by_key(|f| f & RECORD_MASK);
        frns
    }

    /// Sets every file's size from `size_of` (by reference number; `None`
    /// counts as 0), adds up every folder's total, and from now on keeps them
    /// current.
    pub fn set_file_sizes(&mut self, mut size_of: impl FnMut(u64) -> Option<u64>) {
        self.set_file_facts(|frn| Some((size_of(frn)?, 0)));
    }

    /// [`Self::set_file_sizes`] with each file's date (a `FILETIME`, 0 for
    /// none) too.
    pub fn set_file_facts(&mut self, mut facts_of: impl FnMut(u64) -> Option<(u64, i64)>) {
        let live = |(n, _): &(&mut Node, &mut u32)| n.frn != 0;
        for (node, day) in self.nodes.iter_mut().zip(&mut self.dates).filter(live) {
            let facts = if node.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                facts_of(node.frn)
            } else {
                None
            };
            let (size, modified) = facts.unwrap_or_default();
            (node.size, *day) = (size, date(modified));
        }
        self.sized = true;
        self.add_up_folders();
    }

    /// Sets the size of the file `frn` (a folder's is its total: refused) and
    /// carries the difference up to the root. False if nothing changed: not a
    /// live file, no sizes, or the same size.
    pub fn set_size(&mut self, frn: u64, size: u64) -> bool {
        let Some(slot) = self.slot_of(frn).filter(|&s| !self.is_dir(s)) else {
            return false;
        };
        if !self.sized {
            return false;
        }
        let node = &mut self.nodes[slot as usize];
        let (old, parent) = (node.size, node.parent);
        if old == size {
            return false;
        }
        node.size = size;
        if size >= old {
            self.carry(parent, size - old, true);
        } else {
            self.carry(parent, old - size, false);
        }
        true
    }

    /// Sets when the file `frn` was last changed (a `FILETIME`). False if
    /// nothing changed, as for [`Self::set_size`].
    pub fn set_modified(&mut self, frn: u64, modified: i64) -> bool {
        let Some(slot) = self.slot_of(frn).filter(|&s| !self.is_dir(s)) else {
            return false;
        };
        self.sized && self.set_date(slot, modified)
    }

    fn set_date(&mut self, slot: Slot, modified: i64) -> bool {
        let new = date(modified);
        self.dates
            .get_mut(slot as usize)
            .is_some_and(|old| std::mem::replace(old, new) != new)
    }

    /// Files new or changed since the last call, each once.
    pub fn take_resized(&mut self) -> Vec<u64> {
        each_once(std::mem::take(&mut self.resized))
    }

    /// Files that got or lost a hard link since the last call, each once. The
    /// file system has to be asked for a name they have now: a record of it
    /// (its reason 0) goes to [`Self::apply`].
    pub(crate) fn take_relinked(&mut self) -> Vec<u64> {
        each_once(std::mem::take(&mut self.relinked))
    }

    /// Every live file and folder of `least` bytes or more: its slot, its
    /// folder's, and its size.
    pub(crate) fn at_least(&self, least: u64) -> Vec<crate::map::Candidate> {
        use rayon::prelude::*;
        self.nodes
            .par_iter()
            .enumerate()
            .filter(|(_, n)| n.frn != 0 && n.size >= least)
            .map(|(i, n)| (i as Slot, n.parent, n.size))
            .collect()
    }

    /// The live children of folder `slot` that are folders themselves.
    pub fn child_folders(&self, slot: Slot) -> Vec<Slot> {
        use rayon::prelude::*;
        self.nodes
            .par_iter()
            .enumerate()
            .filter(|(i, n)| {
                n.frn != 0
                    && n.parent == slot
                    && n.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
                    && *i as Slot != self.root_slot
            })
            .map(|(i, _)| i as Slot)
            .collect()
    }

    /// For each of `folders` (from [`Self::child_folders`]), the greatest
    /// `mark` of the names directly inside it. One pass over the volume that
    /// looks at a name only when its parent is one of `folders`.
    pub fn marks_in<T>(
        &self,
        folders: &[Slot],
        mark: impl Fn(&[u8]) -> Option<T> + Sync,
    ) -> std::collections::HashMap<Slot, T>
    where
        T: Ord + Copy + Send,
    {
        use rayon::prelude::*;
        let mut wanted = vec![false; self.nodes.len()];
        for &f in folders {
            if let Some(w) = wanted.get_mut(f as usize) {
                *w = true;
            }
        }
        let found: Vec<(Slot, T)> = self
            .nodes
            .par_iter()
            .filter(|n| n.frn != 0 && wanted.get(n.parent as usize) == Some(&true))
            .filter_map(|n| Some((n.parent, mark(self.bytes(&self.names, n.name))?)))
            .collect();
        let mut best = std::collections::HashMap::new();
        for (folder, t) in found {
            best.entry(folder)
                .and_modify(|b: &mut T| *b = (*b).max(t))
                .or_insert(t);
        }
        best
    }

    /// Recomputes every folder's total from its files' sizes, if they are known.
    pub(crate) fn add_up_folders(&mut self) {
        if !self.sized {
            return;
        }
        for node in self.nodes.iter_mut().filter(|n| n.frn != 0) {
            if node.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                node.size = 0;
            }
        }
        for slot in 0..self.nodes.len() {
            let n = &self.nodes[slot];
            if n.frn != 0 && n.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 && n.size > 0 {
                let (parent, size) = (n.parent, n.size);
                self.carry(parent, size, true);
            }
        }
    }

    /// Adds (or takes away) `amount` to folder `from` and every folder above
    /// it, up to the root. Stops at a dead or missing folder (its files left
    /// the totals with it), and on a parent loop in damaged data.
    fn carry(&mut self, from: Slot, amount: u64, add: bool) {
        if !self.sized || amount == 0 {
            return;
        }
        let mut at = from;
        for _ in 0..MAX_DEPTH {
            let Some(node) = self.nodes.get_mut(at as usize).filter(|n| n.frn != 0) else {
                return;
            };
            node.size = if add {
                node.size.saturating_add(amount)
            } else {
                node.size.saturating_sub(amount)
            };
            if at == self.root_slot {
                return;
            }
            at = node.parent;
        }
    }

    /// Slots of deleted files.
    pub(crate) fn dead(&self) -> usize {
        self.nodes.len() - self.live
    }

    /// Whether deleted files, or names files no longer have, take enough room
    /// to be worth [`Self::compacted`]: over 10,000 slots and a quarter of
    /// them, or over 1 MB of names and a quarter of them.
    pub fn is_wasteful(&self) -> bool {
        let most = |waste: usize, least: usize, all: usize| waste > least && waste > all / 4;
        most(self.dead(), 10_000, self.nodes.len()) || most(self.garbage, 1 << 20, self.names.len())
    }

    /// A copy without dead nodes and old names. Its slots are others than
    /// this index's. Briefly, both and the copy between them are in memory.
    pub fn compacted(&self) -> io::Result<Self> {
        let mut ix = Self::from_saved(self.to_saved()?)?;
        // Not in the saved form. By reference number, so still right.
        ix.resized.clone_from(&self.resized);
        ix.relinked.clone_from(&self.relinked);
        ix.recent.clone_from(&self.recent);
        Ok(ix)
    }

    /// The live nodes in slot order, names back to back (see `persist`).
    pub(crate) fn to_saved(&self) -> io::Result<Saved> {
        let mut remap = vec![NONE; self.nodes.len()];
        let mut next: Slot = 0;
        for (i, node) in self.nodes.iter().enumerate() {
            if node.frn != 0 {
                remap[i] = next;
                next += 1;
            }
        }
        let mut saved = Saved {
            root: self.root.clone(),
            journal_id: self.journal.id,
            next_usn: self.journal.next_usn,
            root_slot: remap.get(self.root_slot as usize).copied().unwrap_or(NONE),
            sized: self.sized,
            nodes: Vec::with_capacity(next as usize),
            names: Vec::with_capacity(self.names.len().saturating_sub(self.garbage)),
        };
        let len16 = |n: u32| u16::try_from(n).map_err(|_| too_big("a name over 64 KB".into()));
        for (node, &modified) in self.nodes.iter().zip(&self.dates) {
            if node.frn == 0 {
                continue;
            }
            saved
                .names
                .extend_from_slice(self.bytes(&self.names, node.name));
            saved.nodes.push(SavedNode {
                frn: node.frn,
                parent: remap.get(node.parent as usize).copied().unwrap_or(NONE),
                attributes: node.attributes,
                name_len: len16(node.name.len)?,
                // Files only: folder totals are added up again on load.
                size: if node.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                    node.size
                } else {
                    0
                },
                modified,
            });
        }
        Ok(saved)
    }

    /// Rebuilds an index from its saved form, checking everything a lookup
    /// relies on: name lengths add up, parents and the root are in range,
    /// record numbers are plausible and unique.
    pub(crate) fn from_saved(saved: Saved) -> io::Result<Self> {
        let count = saved.nodes.len();
        if Slot::try_from(count).map_or(true, |n| n == NONE) {
            return Err(corrupt(format!("{count} nodes")));
        }
        let mut ix = Self::empty(saved.root);
        ix.nodes.reserve_exact(count);
        ix.dates.reserve_exact(count);
        let mut name_off = 0usize;
        for (slot, s) in saved.nodes.iter().enumerate() {
            let record = s.frn & RECORD_MASK;
            if s.frn == 0 || record >= MAX_RECORD {
                return Err(corrupt(format!("record number {record}")));
            }
            if s.parent != NONE && s.parent as usize >= count {
                return Err(corrupt(format!("parent {} of {count} nodes", s.parent)));
            }
            let record = record as usize;
            if ix.by_record.len() <= record {
                ix.by_record.resize(record + 1, NONE);
            }
            if ix.by_record[record] != NONE {
                return Err(corrupt(format!("record {record} twice")));
            }
            ix.by_record[record] = slot as Slot;
            ix.nodes.push(Node {
                frn: s.frn,
                parent: s.parent,
                attributes: s.attributes,
                name: Span {
                    off: u32::try_from(name_off)
                        .map_err(|_| corrupt("over 4 GB of names".into()))?,
                    len: u32::from(s.name_len),
                },
                size: s.size,
            });
            ix.dates.push(s.modified);
            name_off += usize::from(s.name_len);
        }
        if name_off != saved.names.len() {
            return Err(corrupt("name lengths do not add up".into()));
        }
        let root_ok = ix
            .nodes
            .get(saved.root_slot as usize)
            .is_some_and(|n| n.frn & RECORD_MASK == ROOT_RECORD);
        if !root_ok {
            return Err(corrupt(format!("root slot {}", saved.root_slot)));
        }
        ix.names = saved.names;
        ix.root_slot = saved.root_slot;
        ix.journal = JournalPos {
            id: saved.journal_id,
            next_usn: saved.next_usn,
        };
        ix.live = count;
        ix.by_record.shrink_to_fit();
        ix.settled = true;
        if saved.sized {
            ix.sized = true;
            ix.add_up_folders();
        }
        Ok(ix)
    }

    /// Adds a live node (the record number must be free) and returns its slot.
    fn insert<I>(&mut self, frn: u64, parent: Slot, attributes: u32, name: I) -> io::Result<Slot>
    where
        I: IntoIterator<Item = u16>,
    {
        let record = frn & RECORD_MASK;
        if record >= MAX_RECORD {
            return Err(too_big(format!("MFT record {record}")));
        }
        let slot = Slot::try_from(self.nodes.len())
            .ok()
            .filter(|&s| s != NONE)
            .ok_or_else(|| too_big("more than 4 billion records".into()))?;
        make_room(&mut self.names, MAX_NAME_BYTES, self.settled);
        let name = push_span(&mut self.names, |buf| wtf8::push_utf16(buf, name))?;
        let record = record as usize;
        if self.by_record.len() <= record {
            let more = record + 1 - self.by_record.len();
            make_room(&mut self.by_record, more, self.settled);
            self.by_record.resize(record + 1, NONE);
        }
        make_room(&mut self.nodes, 1, self.settled);
        self.nodes.push(Node {
            frn,
            parent,
            attributes,
            name,
            size: 0,
        });
        make_room(&mut self.dates, 1, self.settled);
        self.dates.push(0);
        self.by_record[record] = slot;
        self.live += 1;
        Ok(slot)
    }

    /// Marks a live node dead and frees its record number.
    fn kill(&mut self, slot: Slot) {
        let Some(node) = self.nodes.get_mut(slot as usize).filter(|n| n.frn != 0) else {
            return;
        };
        let record = (node.frn & RECORD_MASK) as usize;
        let (parent, size) = (node.parent, node.size);
        // Leaves the totals before the node dies (`carry` skips dead nodes).
        self.carry(parent, size, false);
        let node = &mut self.nodes[slot as usize];
        node.frn = 0;
        self.garbage += node.name.len as usize;
        self.live -= 1;
        if self.by_record.get(record) == Some(&slot) {
            self.by_record[record] = NONE;
        }
    }

    /// The name as WTF-8 (see [`crate::to_utf16`]).
    pub fn name(&self, slot: Slot) -> Option<&[u8]> {
        self.node(slot).map(|n| self.bytes(&self.names, n.name))
    }

    /// The case-folded name, as search matches it (see [`crate::fold_wtf8`]).
    pub fn folded(&self, slot: Slot) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        wtf8::fold_wtf8(self.name(slot)?, &mut out);
        Some(out)
    }

    pub fn attributes(&self, slot: Slot) -> Option<u32> {
        self.node(slot).map(|n| n.attributes)
    }

    pub fn is_dir(&self, slot: Slot) -> bool {
        self.node(slot)
            .is_some_and(|n| n.attributes & FILE_ATTRIBUTE_DIRECTORY != 0)
    }

    /// The parent folder's slot; `None` for the root and for a file whose
    /// parent is not in the index (NTFS metadata, or damaged data).
    pub fn parent(&self, slot: Slot) -> Option<Slot> {
        self.node(slot)
            .map(|n| n.parent)
            .filter(|&p| p != NONE && (p as usize) < self.nodes.len())
    }

    /// What goes between a path's names: `/` for a root such as `/`, else `\`.
    fn separator(&self) -> u8 {
        if self.root.starts_with('/') {
            b'/'
        } else {
            b'\\'
        }
    }

    /// The full path as WTF-8 with `\` separators (`/` on Linux, where names
    /// are the bytes the disk holds), or `None` when the parents do not lead
    /// to the root.
    pub fn path_wtf8(&self, slot: Slot) -> Option<Vec<u8>> {
        let mut parts = Vec::new();
        let mut at = slot;
        while at != self.root_slot {
            if parts.len() >= MAX_DEPTH {
                return None;
            }
            let node = self.node(at)?;
            parts.push(node.name);
            at = node.parent;
        }
        let separator = self.separator();
        let mut out = self.root.as_bytes().to_vec();
        for (i, span) in parts.iter().rev().enumerate() {
            if i > 0 {
                out.push(separator);
            }
            out.extend_from_slice(self.bytes(&self.names, *span));
        }
        Some(out)
    }

    /// The full path, or `None` when the parents do not lead to the root.
    pub fn path(&self, slot: Slot) -> Option<PathBuf> {
        let bytes = self.path_wtf8(slot)?;
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            Some(std::ffi::OsString::from_wide(&wtf8::to_utf16(&bytes)).into())
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::ffi::OsStringExt;
            Some(std::ffi::OsString::from_vec(bytes).into())
        }
    }

    /// Heap bytes the index holds (capacities, not just lengths).
    pub fn memory_bytes(&self) -> usize {
        self.memory().iter().map(|(_, bytes)| bytes).sum()
    }

    /// [`Self::memory_bytes`] by part.
    pub fn memory(&self) -> [(&'static str, usize); 4] {
        [
            ("nodes", self.nodes.capacity() * size_of::<Node>()),
            (
                "record table",
                self.by_record.capacity() * size_of::<Slot>(),
            ),
            ("names", self.names.capacity()),
            ("dates", self.dates.capacity() * size_of::<u32>()),
        ]
    }

    /// The live node at `slot`.
    fn node(&self, slot: Slot) -> Option<&Node> {
        self.nodes.get(slot as usize).filter(|n| n.frn != 0)
    }

    fn bytes<'a>(&self, buf: &'a [u8], span: Span) -> &'a [u8] {
        let (off, len) = (span.off as usize, span.len as usize);
        buf.get(off..off + len).unwrap_or_default()
    }
}

/// Collects records in any order (children may come before their parents) and
/// links them up in [`Builder::finish`].
pub struct Builder {
    index: VolumeIndex,
    /// Each node's parent reference number, until `finish` turns them into slots.
    parents: Vec<u64>,
}

impl Builder {
    /// `root` is the volume's root path, `C:\`.
    pub fn new(root: impl Into<String>) -> Self {
        Self {
            index: VolumeIndex::empty(root.into()),
            parents: Vec::new(),
        }
    }

    /// Adds one record. NTFS's metadata files and a second record for the same
    /// MFT record are skipped.
    pub fn add<I>(&mut self, frn: u64, parent: u64, attributes: u32, name: I) -> io::Result<()>
    where
        I: IntoIterator<Item = u16>,
    {
        let record = frn & RECORD_MASK;
        if record < FIRST_USER_RECORD && record != ROOT_RECORD {
            return Ok(());
        }
        let taken = self
            .index
            .by_record
            .get(record as usize)
            .is_some_and(|&s| s != NONE);
        if !taken {
            self.index.insert(frn, NONE, attributes, name)?;
            self.parents.push(parent);
        }
        Ok(())
    }

    /// Links every node to its parent and returns the index. A root folder is
    /// added if the volume did not report one.
    pub fn finish(mut self, journal: JournalPos) -> VolumeIndex {
        if self.index.slot_of(ROOT_RECORD).is_none() {
            // Cannot fail: record 5 is below MAX_RECORD and its name is empty.
            let _ = self.add(ROOT_RECORD, 0, FILE_ATTRIBUTE_DIRECTORY, []);
        }
        let root_slot = self.index.slot_of(ROOT_RECORD).unwrap_or(NONE);
        let parents = std::mem::take(&mut self.parents);
        for (slot, parent) in parents.into_iter().enumerate() {
            let link = if slot as Slot == root_slot {
                NONE
            } else {
                self.index.slot_of(parent).unwrap_or(NONE)
            };
            self.index.nodes[slot].parent = link;
        }
        self.index.root_slot = root_slot;
        self.index.journal = journal;
        self.index.nodes.shrink_to_fit();
        self.index.dates.shrink_to_fit();
        self.index.names.shrink_to_fit();
        self.index.by_record.shrink_to_fit();
        self.index.settled = true;
        self.index
    }
}

/// Appends to `buf` with `write` and returns the range written.
/// The most WTF-8 bytes an NTFS name takes: 255 UTF-16 units, 3 bytes each.
const MAX_NAME_BYTES: usize = 255 * 3;

/// Makes room for `more` items. While building, Vec's own doubling (fast);
/// once settled, steps of 1/32: a followed index would otherwise double its
/// memory on the first new file (C: went from 134 to 248 MB).
/// A change people would want to see in "Recent changes": a file (not a
/// folder, not hidden, system or temporary) written, made or renamed, on
/// the record that closes it (one per change, not one per write).
fn noteworthy(r: &UsnRecord<'_>) -> bool {
    let wanted = USN_REASON_DATA | USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME;
    let skipped = FILE_ATTRIBUTE_DIRECTORY
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_TEMPORARY;
    r.reason & USN_REASON_CLOSE != 0
        && r.reason & USN_REASON_FILE_DELETE == 0
        && r.reason & wanted != 0
        && r.attributes & skipped == 0
}

fn each_once(mut frns: Vec<u64>) -> Vec<u64> {
    frns.sort_unstable();
    frns.dedup();
    frns
}

fn make_room<T>(v: &mut Vec<T>, more: usize, settled: bool) {
    if v.capacity() - v.len() >= more {
        return;
    }
    if settled {
        v.reserve_exact(more.max(v.len() / 32));
    } else {
        v.reserve(more);
    }
}

fn push_span(buf: &mut Vec<u8>, write: impl FnOnce(&mut Vec<u8>)) -> io::Result<Span> {
    let start = buf.len();
    write(buf);
    let off = u32::try_from(start).map_err(|_| too_big("over 4 GB of names".into()))?;
    let len = u32::try_from(buf.len() - start).map_err(|_| too_big("a huge name".into()))?;
    Ok(Span { off, len })
}

fn too_big(what: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("index too large: {what}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: u32 = FILE_ATTRIBUTE_DIRECTORY;
    /// A reference number with sequence number `seq`.
    fn frn(record: u64, seq: u64) -> u64 {
        (seq << 48) | record
    }

    fn add(b: &mut Builder, frn: u64, parent: u64, attributes: u32, name: &str) {
        b.add(frn, parent, attributes, name.encode_utf16()).unwrap();
    }

    fn path(ix: &VolumeIndex, slot: Slot) -> Option<String> {
        ix.path_wtf8(slot).map(|b| String::from_utf8(b).unwrap())
    }

    fn slot_named(ix: &VolumeIndex, name: &str) -> Slot {
        ix.slots()
            .find(|&s| ix.name(s) == Some(name.as_bytes()))
            .unwrap()
    }

    #[test]
    fn children_before_parents_still_get_paths() {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(40, 2), frn(30, 1), 0, "Notes.TXT");
        add(&mut b, frn(30, 1), frn(20, 1), DIR, "Docs");
        add(&mut b, frn(20, 1), frn(5, 5), DIR, "Users");
        add(&mut b, frn(5, 5), frn(5, 5), DIR, ".");
        let ix = b.finish(JournalPos {
            id: 9,
            next_usn: 100,
        });
        assert_eq!(ix.len(), 3);
        let notes = slot_named(&ix, "Notes.TXT");
        assert_eq!(
            path(&ix, notes).as_deref(),
            Some(r"C:\Users\Docs\Notes.TXT")
        );
        assert_eq!(ix.folded(notes), Some(b"notes.txt".to_vec()));
        assert!(!ix.is_dir(notes));
        assert!(ix.is_dir(slot_named(&ix, "Docs")));
        assert_eq!(
            ix.journal(),
            JournalPos {
                id: 9,
                next_usn: 100
            }
        );
        assert!(
            ix.slots().all(|s| ix.name(s) != Some(&b"."[..])),
            "root is not listed"
        );
        #[cfg(windows)]
        assert_eq!(
            ix.path(notes),
            Some(PathBuf::from(r"C:\Users\Docs\Notes.TXT"))
        );
    }

    #[test]
    fn a_missing_root_is_added() {
        let mut b = Builder::new(r"D:\");
        add(&mut b, frn(16, 1), frn(5, 5), 0, "top.txt");
        let ix = b.finish(JournalPos::default());
        assert_eq!(ix.len(), 1);
        assert_eq!(
            path(&ix, slot_named(&ix, "top.txt")).as_deref(),
            Some(r"D:\top.txt")
        );
    }

    #[test]
    fn a_stale_parent_reference_leaves_an_orphan() {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(20, 3), frn(5, 5), DIR, "new owner of record 20");
        add(
            &mut b,
            frn(21, 1),
            frn(20, 2),
            0,
            "child of the old record 20",
        );
        let ix = b.finish(JournalPos::default());
        let orphan = slot_named(&ix, "child of the old record 20");
        assert_eq!(ix.parent(orphan), None);
        assert_eq!(path(&ix, orphan), None);
    }

    #[test]
    fn a_parent_loop_ends_without_a_path() {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(20, 1), frn(21, 1), DIR, "a");
        add(&mut b, frn(21, 1), frn(20, 1), DIR, "b");
        let ix = b.finish(JournalPos::default());
        assert_eq!(path(&ix, slot_named(&ix, "a")), None);
    }

    #[test]
    fn metadata_files_and_duplicates_are_skipped() {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(0, 1), frn(5, 5), 0, "$MFT");
        add(&mut b, frn(11, 11), frn(5, 5), DIR, "$Extend");
        add(&mut b, frn(30, 1), frn(5, 5), 0, "first");
        add(&mut b, frn(30, 1), frn(5, 5), 0, "second link");
        let ix = b.finish(JournalPos::default());
        let names: Vec<_> = ix.slots().map(|s| ix.name(s).unwrap().to_vec()).collect();
        assert_eq!(names, [b"first".to_vec()]);
    }

    #[test]
    fn absurd_record_numbers_are_refused() {
        let mut b = Builder::new(r"C:\");
        assert!(b.add(frn(MAX_RECORD, 1), 5, 0, [b'x' as u16]).is_err());
        assert!(
            b.index.by_record.len() < 1024,
            "nothing was allocated for it"
        );
    }

    /// A small built index: C:\Users (20) \Docs (30) \a.txt (40).
    fn tree() -> VolumeIndex {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(20, 1), frn(5, 5), DIR, "Users");
        add(&mut b, frn(30, 1), frn(20, 1), DIR, "Docs");
        add(&mut b, frn(40, 1), frn(30, 1), 0, "a.txt");
        b.finish(JournalPos::default())
    }

    /// Applies a version 2 journal record.
    fn apply(
        ix: &mut VolumeIndex,
        frn: u64,
        parent: u64,
        reason: u32,
        attrs: u32,
        name: &str,
    ) -> Change {
        let buf = crate::record::build::v2(frn, parent, 0, reason, attrs, name);
        let record = crate::record::Records::new(&buf).next().unwrap().unwrap();
        ix.apply(&record).unwrap()
    }

    const CREATE: u32 = 0x100;
    const CLOSE: u32 = 0x8000_0000;

    /// C:\Users\Docs\{a.txt 100, b.bin 50}, C:\Users\top.log 7, sizes filled.
    fn sized() -> VolumeIndex {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(5, 5), frn(5, 5), DIR, ".");
        add(&mut b, frn(20, 1), frn(5, 5), DIR, "Users");
        add(&mut b, frn(30, 1), frn(20, 1), DIR, "Docs");
        add(&mut b, frn(40, 1), frn(30, 1), 0, "a.txt");
        add(&mut b, frn(41, 1), frn(30, 1), 0, "b.bin");
        add(&mut b, frn(42, 1), frn(20, 1), 0, "top.log");
        let mut ix = b.finish(JournalPos::default());
        assert_eq!(ix.size(slot_named(&ix, "Docs")), None, "no sizes yet");
        ix.set_file_sizes(|f| match f & RECORD_MASK {
            40 => Some(100),
            41 => Some(50),
            42 => Some(7),
            // Folders are never asked: their totals are added up.
            30 => Some(999_999),
            _ => None,
        });
        ix
    }

    fn total(ix: &VolumeIndex, name: &str) -> u64 {
        ix.size(slot_named(ix, name)).unwrap()
    }

    #[test]
    fn details_are_only_those_the_index_is_sure_of() {
        const UNIX_EPOCH: i64 = 116_444_736_000_000_000;
        let mut ix = sized();
        let slot = |ix: &VolumeIndex, name| slot_named(ix, name);
        // Sizes without a date, and folders.
        assert_eq!(ix.details(slot(&ix, "a.txt")), None);
        ix.set_file_facts(|f| match f & RECORD_MASK {
            40 => Some((0, UNIX_EPOCH + 1_700_000_000 * 10_000_000 + 9_999_999)),
            41 => Some((50, UNIX_EPOCH)),
            42 => Some((7, i64::MAX)),
            _ => None,
        });
        let known = ix.details(slot(&ix, "a.txt")).unwrap();
        assert_eq!((known.size, known.modified.get()), (0, 1_700_000_000));
        let first = ix.details(slot(&ix, "b.bin")).unwrap();
        assert_eq!((first.size, first.modified.get()), (50, 1));
        for name in ["top.log", "Docs"] {
            assert_eq!(ix.details(slot(&ix, name)), None, "{name}");
        }
        // One made since, until its size and date were asked for.
        apply(&mut ix, frn(43, 1), frn(20, 1), CREATE, 0, "new.txt");
        assert_eq!(ix.details(slot(&ix, "new.txt")), None);
        // Not read yet at all.
        let ix = tree();
        assert_eq!(ix.details(slot(&ix, "a.txt")), None);
    }

    #[test]
    fn folders_hold_the_total_of_everything_below() {
        let ix = sized();
        assert!(ix.has_sizes());
        assert_eq!(total(&ix, "a.txt"), 100);
        assert_eq!(total(&ix, "Docs"), 150);
        assert_eq!(total(&ix, "Users"), 157);
        assert_eq!(ix.size(ix.root_slot()), Some(157));
        let users = slot_named(&ix, "Users");
        let children: Vec<_> = ix.child_folders(users);
        assert_eq!(children, vec![slot_named(&ix, "Docs")]);
        // Names inside Docs mark Docs; Users' own names mark nothing.
        let marks = ix.marks_in(&children, |name| (name.len() > 3).then_some(name.len()));
        assert_eq!(
            marks.into_iter().collect::<Vec<_>>(),
            [(slot_named(&ix, "Docs"), 5)]
        );
        assert_eq!(ix.child_folders(ix.root_slot()), vec![users]);
        assert_eq!(
            ix.file_references()
                .iter()
                .map(|f| f & RECORD_MASK)
                .collect::<Vec<_>>(),
            [40, 41, 42]
        );
    }

    /// Applies a version 2 record whose time is `time`.
    fn apply_at(
        ix: &mut VolumeIndex,
        time: i64,
        frn: u64,
        parent: u64,
        reason: u32,
        attrs: u32,
        name: &str,
    ) {
        let buf = crate::record::build::v2(frn, parent, time, reason, attrs, name);
        let record = crate::record::Records::new(&buf).next().unwrap().unwrap();
        ix.apply(&record).unwrap();
    }

    #[test]
    fn recent_changes_are_closed_files_newest_first() {
        const EXTEND: u32 = 0x2;
        const DELETE: u32 = 0x200;
        let mut ix = tree();
        let (docs, a, new) = (frn(30, 1), frn(40, 1), frn(50, 1));
        let names = |ix: &VolumeIndex| -> Vec<(String, i64)> {
            ix.recent()
                .map(|(s, t)| (String::from_utf8_lossy(ix.name(s).unwrap()).into_owned(), t))
                .collect()
        };
        apply_at(&mut ix, 10, new, docs, CREATE | CLOSE, 0, "new.txt");
        // Writes without the closing record, folders, hidden and temporary
        // files are not shown.
        apply_at(&mut ix, 11, a, docs, EXTEND, 0, "a.txt");
        apply_at(&mut ix, 11, frn(60, 1), docs, CREATE | CLOSE, DIR, "Folder");
        apply_at(
            &mut ix,
            11,
            frn(61, 1),
            docs,
            CREATE | CLOSE,
            FILE_ATTRIBUTE_HIDDEN,
            "h",
        );
        apply_at(
            &mut ix,
            11,
            frn(62, 1),
            docs,
            CREATE | CLOSE,
            FILE_ATTRIBUTE_TEMPORARY,
            "t",
        );
        apply_at(&mut ix, 12, a, docs, EXTEND | CLOSE, 0, "a.txt");
        assert_eq!(names(&ix), [("a.txt".into(), 12), ("new.txt".into(), 10)]);
        // Changed again: moves to the front, once.
        apply_at(&mut ix, 13, new, docs, EXTEND | CLOSE, 0, "new.txt");
        assert_eq!(names(&ix), [("new.txt".into(), 13), ("a.txt".into(), 12)]);
        // Deleted files are left out.
        apply_at(&mut ix, 14, a, docs, DELETE | CLOSE, 0, "a.txt");
        assert_eq!(names(&ix), [("new.txt".into(), 13)]);
        // At most RECENT_CAP are kept.
        for i in 0..RECENT_CAP as u64 + 10 {
            apply_at(
                &mut ix,
                100 + i as i64,
                frn(1000 + i, 1),
                docs,
                CREATE | CLOSE,
                0,
                "f",
            );
        }
        assert_eq!(ix.recent().count(), RECENT_CAP);
        assert_eq!(ix.recent().next().unwrap().1, 100 + RECENT_CAP as i64 + 9);
    }

    #[test]
    fn files_under_hidden_folders_are_found() {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(5, 5), frn(5, 5), DIR, ".");
        add(&mut b, frn(20, 1), frn(5, 5), DIR, "Users");
        add(
            &mut b,
            frn(30, 1),
            frn(20, 1),
            DIR | FILE_ATTRIBUTE_HIDDEN,
            "AppData",
        );
        add(&mut b, frn(31, 1), frn(30, 1), DIR, "Local");
        add(&mut b, frn(40, 1), frn(31, 1), 0, "cache.db");
        add(&mut b, frn(41, 1), frn(20, 1), 0, "notes.txt");
        let ix = b.finish(JournalPos::default());
        assert!(ix.under_hidden(ix.slot_of(frn(40, 1)).unwrap()));
        assert!(!ix.under_hidden(ix.slot_of(frn(41, 1)).unwrap()));
    }

    #[test]
    fn totals_follow_resizes_deletes_and_moves() {
        let mut ix = sized();
        // A data change is noted, to be asked of the file system.
        let data_extend = 0x2;
        apply(&mut ix, frn(40, 1), frn(30, 1), data_extend, 0, "a.txt");
        assert_eq!(ix.take_resized(), [frn(40, 1)]);
        assert!(ix.take_resized().is_empty());
        assert!(ix.set_size(frn(40, 1), 1_000));
        assert!(!ix.set_size(frn(40, 1), 1_000), "same size: no change");
        assert!(!ix.set_size(frn(30, 1), 5), "a folder's size is its total");
        assert_eq!(total(&ix, "Docs"), 1_050);
        assert_eq!(total(&ix, "Users"), 1_057);
        // Shrinks too.
        assert!(ix.set_size(frn(40, 1), 10));
        assert_eq!(total(&ix, "Users"), 67);
        // Moving b.bin up to Users: Docs loses it, Users keeps it.
        apply(&mut ix, frn(41, 1), frn(20, 1), CLOSE, 0, "b.bin");
        assert_eq!(total(&ix, "Docs"), 10);
        assert_eq!(total(&ix, "Users"), 67);
        // Deleting a file takes it out of every total.
        apply(&mut ix, frn(42, 1), frn(20, 1), 0x200, 0, "top.log");
        assert_eq!(total(&ix, "Users"), 60);
        assert_eq!(ix.size(ix.root_slot()), Some(60));
        // A new file starts at 0 until its size is asked for.
        apply(
            &mut ix,
            frn(50, 1),
            frn(30, 1),
            CREATE | data_extend,
            0,
            "new.dat",
        );
        assert_eq!(total(&ix, "new.dat"), 0);
        assert_eq!(ix.take_resized(), [frn(50, 1)]);
        assert!(ix.set_size(frn(50, 1), 5));
        assert_eq!(total(&ix, "Users"), 65);
        // Moving a whole folder carries its total.
        apply(&mut ix, frn(60, 1), frn(5, 5), CREATE, DIR, "Elsewhere");
        apply(&mut ix, frn(30, 1), frn(60, 1), CLOSE, DIR, "Docs");
        assert_eq!(total(&ix, "Elsewhere"), 15);
        assert_eq!(total(&ix, "Users"), 50);
        assert_eq!(ix.size(ix.root_slot()), Some(65));
    }

    #[test]
    fn dates_follow_changes_and_survive_saving() {
        /// 2026-12-22 as a `FILETIME`.
        const DAY: i64 = (1_797_897_600 + 11_644_473_600) * 10_000_000;
        let mut ix = sized();
        let at = |ix: &VolumeIndex, name| ix.modified(slot_named(ix, name));
        assert_eq!(at(&ix, "a.txt"), None);
        ix.set_file_facts(|_| Some((7, DAY + 9_999_999)));
        assert_eq!(at(&ix, "a.txt"), Some(1_797_897_600));
        assert_eq!(at(&ix, "Docs"), None, "no folder has one");
        // Only its date set, as a copy does last: asked for again.
        apply(&mut ix, frn(40, 1), frn(30, 1), 0x8000, 0, "a.txt");
        apply(&mut ix, frn(50, 1), frn(30, 1), CREATE, 0, "new.dat");
        apply(&mut ix, frn(30, 1), frn(20, 1), 0x8000, DIR, "Docs");
        assert_eq!(ix.take_resized(), [frn(40, 1), frn(50, 1)]);
        assert_eq!(at(&ix, "new.dat"), None);
        assert!(ix.set_modified(frn(40, 1), DAY - 86_400 * 10_000_000));
        assert!(!ix.set_modified(frn(40, 1), DAY - 86_400 * 10_000_000));
        assert!(!ix.set_modified(frn(30, 1), DAY), "a folder");
        // Dead nodes go when saving; the dates stay with their files.
        apply(&mut ix, frn(41, 1), frn(30, 1), 0x200, 0, "b.bin");
        let back = VolumeIndex::from_saved(ix.to_saved().unwrap()).unwrap();
        for ix in [&ix, &back] {
            assert_eq!(at(ix, "a.txt"), Some(1_797_897_600 - 86_400));
            assert_eq!(at(ix, "top.log"), Some(1_797_897_600));
            assert_eq!(at(ix, "new.dat"), None);
        }
        // None, before 1970, and past what fits.
        assert_eq!((date(0), date(1), date(i64::MAX)), (0, 1, u32::MAX));
    }

    #[test]
    fn unsized_indexes_note_no_resizes() {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(40, 1), frn(5, 5), 0, "a.txt");
        let mut ix = b.finish(JournalPos::default());
        apply(&mut ix, frn(40, 1), frn(5, 5), 0x2, 0, "a.txt");
        assert!(ix.take_resized().is_empty());
        assert!(!ix.set_size(frn(40, 1), 5));
        assert_eq!(ix.size(slot_named(&ix, "a.txt")), None);
    }

    #[test]
    fn sizes_survive_saving() {
        let mut ix = sized();
        assert!(ix.set_size(frn(41, 1), 1));
        let back = VolumeIndex::from_saved(ix.to_saved().unwrap()).unwrap();
        assert!(back.has_sizes());
        assert_eq!(total(&back, "b.bin"), 1);
        assert_eq!(total(&back, "Docs"), 101);
        assert_eq!(total(&back, "Users"), 108);
        // Compacting (after a delete) keeps them too.
        apply(&mut ix, frn(40, 1), frn(30, 1), 0x200, 0, "a.txt");
        let ix = ix.compacted().unwrap();
        assert_eq!(total(&ix, "Users"), 8);
    }

    #[test]
    fn created_files_appear_once() {
        let mut ix = tree();
        assert_eq!(
            apply(&mut ix, frn(50, 1), frn(30, 1), CREATE, 0, "b.txt"),
            Change::Added
        );
        // The same file's later records (more reasons, then close) change nothing.
        assert_eq!(
            apply(&mut ix, frn(50, 1), frn(30, 1), CREATE | 0x2, 0, "b.txt"),
            Change::None
        );
        assert_eq!(
            apply(&mut ix, frn(50, 1), frn(30, 1), CREATE | CLOSE, 0, "b.txt"),
            Change::None
        );
        let b = ix.slot_of(frn(50, 1)).unwrap();
        assert_eq!(path(&ix, b).as_deref(), Some(r"C:\Users\Docs\b.txt"));
        assert_eq!(ix.len(), 4);
    }

    #[test]
    fn deletes_remove_and_repeat_safely() {
        let mut ix = tree();
        assert_eq!(
            apply(
                &mut ix,
                frn(40, 1),
                frn(30, 1),
                USN_REASON_FILE_DELETE | CLOSE,
                0,
                "a.txt"
            ),
            Change::Removed
        );
        assert_eq!(
            apply(
                &mut ix,
                frn(40, 1),
                frn(30, 1),
                USN_REASON_FILE_DELETE | CLOSE,
                0,
                "a.txt"
            ),
            Change::None
        );
        assert_eq!(ix.slot_of(frn(40, 1)), None);
        assert_eq!(ix.len(), 2);
        assert!(ix.slots().all(|s| ix.name(s) != Some(&b"a.txt"[..])));
        assert_eq!(ix.garbage_bytes(), 5, "the name \"a.txt\"");
    }

    #[test]
    fn renames_and_moves_follow_the_new_name() {
        let mut ix = tree();
        // Rename a.txt -> B.TXT in place: old-name record, then new-name record.
        assert_eq!(
            apply(
                &mut ix,
                frn(40, 1),
                frn(30, 1),
                USN_REASON_RENAME_OLD_NAME,
                0,
                "a.txt"
            ),
            Change::None
        );
        assert_eq!(
            apply(
                &mut ix,
                frn(40, 1),
                frn(30, 1),
                USN_REASON_RENAME_NEW_NAME,
                0,
                "B.TXT"
            ),
            Change::Updated
        );
        let a = ix.slot_of(frn(40, 1)).unwrap();
        assert_eq!(path(&ix, a).as_deref(), Some(r"C:\Users\Docs\B.TXT"));
        assert_eq!(ix.folded(a), Some(b"b.txt".to_vec()));
        // Move Docs up to the root: its child follows without a record of its own.
        apply(
            &mut ix,
            frn(30, 1),
            frn(20, 1),
            USN_REASON_RENAME_OLD_NAME,
            DIR,
            "Docs",
        );
        assert_eq!(
            apply(
                &mut ix,
                frn(30, 1),
                frn(5, 5),
                USN_REASON_RENAME_NEW_NAME,
                DIR,
                "Docs"
            ),
            Change::Updated
        );
        assert_eq!(path(&ix, a).as_deref(), Some(r"C:\Docs\B.TXT"));
        // An attribute change (hidden) updates the node.
        assert_eq!(
            apply(&mut ix, frn(40, 1), frn(30, 1), 0x8000, 0x2, "B.TXT"),
            Change::Updated
        );
        assert_eq!(ix.attributes(a), Some(0x2));
    }

    #[test]
    fn a_folder_deleted_with_its_children_leaves_no_wrong_paths() {
        let mut ix = tree();
        // Children first, as NTFS reports them...
        apply(
            &mut ix,
            frn(40, 1),
            frn(30, 1),
            USN_REASON_FILE_DELETE,
            0,
            "a.txt",
        );
        apply(
            &mut ix,
            frn(30, 1),
            frn(20, 1),
            USN_REASON_FILE_DELETE,
            DIR,
            "Docs",
        );
        assert_eq!(ix.len(), 1);
        // ...and if a child's delete was missed, it has no path rather than a wrong one.
        let mut ix = tree();
        apply(
            &mut ix,
            frn(30, 1),
            frn(20, 1),
            USN_REASON_FILE_DELETE,
            DIR,
            "Docs",
        );
        let a = ix.slot_of(frn(40, 1)).unwrap();
        assert_eq!(path(&ix, a), None);
    }

    #[test]
    fn a_reused_record_replaces_the_stale_file() {
        let mut ix = tree();
        // Record 40 now holds a new file (sequence 2); the old delete was missed.
        assert_eq!(
            apply(&mut ix, frn(40, 2), frn(20, 1), CREATE, 0, "new.txt"),
            Change::Added
        );
        assert_eq!(ix.slot_of(frn(40, 1)), None);
        let n = ix.slot_of(frn(40, 2)).unwrap();
        assert_eq!(path(&ix, n).as_deref(), Some(r"C:\Users\new.txt"));
        assert_eq!(ix.len(), 3);
    }

    #[test]
    fn hard_link_changes_keep_the_files_name() {
        let mut ix = tree();
        assert_eq!(
            apply(
                &mut ix,
                frn(40, 1),
                frn(20, 1),
                USN_REASON_HARD_LINK_CHANGE,
                0,
                "link.txt"
            ),
            Change::None
        );
        let a = ix.slot_of(frn(40, 1)).unwrap();
        assert_eq!(path(&ix, a).as_deref(), Some(r"C:\Users\Docs\a.txt"));
        // Metadata records and the root are never touched.
        assert_eq!(
            apply(
                &mut ix,
                frn(5, 5),
                frn(5, 5),
                USN_REASON_FILE_DELETE,
                DIR,
                "."
            ),
            Change::None
        );
        assert_eq!(
            apply(&mut ix, frn(9, 9), frn(5, 5), CREATE, 0, "$Secure"),
            Change::None
        );
    }

    #[test]
    fn memory_is_counted() {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(16, 1), frn(5, 5), 0, "abc");
        let ix = b.finish(JournalPos::default());
        assert!(ix.memory_bytes() >= 2 * size_of::<Node>() + 17 * 4 + 3);
    }

    #[test]
    fn a_settled_index_grows_by_small_steps() {
        let mut b = Builder::new(r"C:\");
        for i in 0..10_000u64 {
            add(&mut b, frn(16 + i, 1), frn(5, 5), 0, "some-file-name.txt");
        }
        let mut ix = b.finish(JournalPos::default());
        let before = ix.memory_bytes();
        assert_eq!(
            apply(&mut ix, frn(10_016, 1), frn(5, 5), CREATE, 0, "new.txt"),
            Change::Added
        );
        let after = ix.memory_bytes();
        assert!(after < before + before / 10, "{before} -> {after}");
        assert!(ix.slot_of(frn(10_016, 1)).is_some());
    }
}
