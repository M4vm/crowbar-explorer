//! The in-memory index of one volume.

use crate::wtf8;
use std::io;
use std::path::PathBuf;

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
/// No path has more levels: NTFS paths stop at 32,767 UTF-16 units, at least
/// 2 per level. Stops path building on a parent loop in damaged data.
const MAX_DEPTH: usize = 16_384;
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
    /// the volume did not report it and it was added here).
    frn: u64,
    parent: Slot,
    attributes: u32,
    name: Span,
    folded: Span,
}

/// Where the volume's change journal stood when the index was read: changes
/// from `next_usn` on are not in it yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JournalPos {
    pub id: u64,
    pub next_usn: i64,
}

/// Every file and folder of one volume: names, parents and attributes.
#[derive(Debug)]
pub struct VolumeIndex {
    /// The volume's root as a path, `C:\`.
    root: String,
    nodes: Vec<Node>,
    /// Slot of each MFT record number, or `NONE`.
    by_record: Vec<Slot>,
    /// Names as WTF-8, back to back.
    names: Vec<u8>,
    /// The same names case-folded, for matching.
    folded: Vec<u8>,
    root_slot: Slot,
    journal: JournalPos,
}

impl VolumeIndex {
    /// The volume's root, `C:\`.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Files and folders, not counting the root.
    pub fn len(&self) -> usize {
        self.nodes.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every slot except the root's.
    pub fn slots(&self) -> impl Iterator<Item = Slot> + '_ {
        let root = self.root_slot;
        (0..self.nodes.len() as Slot).filter(move |&s| s != root)
    }

    pub fn journal(&self) -> JournalPos {
        self.journal
    }

    /// The name as WTF-8 (see [`crate::to_utf16`]).
    pub fn name(&self, slot: Slot) -> Option<&[u8]> {
        self.node(slot).map(|n| self.bytes(&self.names, n.name))
    }

    /// The case-folded name, for matching against [`crate::fold_str`].
    pub fn folded(&self, slot: Slot) -> Option<&[u8]> {
        self.node(slot).map(|n| self.bytes(&self.folded, n.folded))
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

    /// The full path as WTF-8 with `\` separators, or `None` when the parents
    /// do not lead to the root.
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
        let mut out = self.root.as_bytes().to_vec();
        for (i, span) in parts.iter().rev().enumerate() {
            if i > 0 {
                out.push(b'\\');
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

    /// [`Self::memory_bytes`] by part: nodes, the record-number table, names
    /// and folded names.
    pub fn memory(&self) -> [(&'static str, usize); 4] {
        [
            ("nodes", self.nodes.capacity() * size_of::<Node>()),
            (
                "record table",
                self.by_record.capacity() * size_of::<Slot>(),
            ),
            ("names", self.names.capacity()),
            ("folded names", self.folded.capacity()),
        ]
    }

    fn node(&self, slot: Slot) -> Option<&Node> {
        self.nodes.get(slot as usize)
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
            index: VolumeIndex {
                root: root.into(),
                nodes: Vec::new(),
                by_record: Vec::new(),
                names: Vec::new(),
                folded: Vec::new(),
                root_slot: NONE,
                journal: JournalPos::default(),
            },
            parents: Vec::new(),
        }
    }

    /// Adds one record. NTFS's metadata files and a second record for the same
    /// MFT record are skipped.
    pub fn add<I>(&mut self, frn: u64, parent: u64, attributes: u32, name: I) -> io::Result<()>
    where
        I: IntoIterator<Item = u16>,
        I::IntoIter: Clone,
    {
        let record = frn & RECORD_MASK;
        if record < FIRST_USER_RECORD && record != ROOT_RECORD {
            return Ok(());
        }
        if record >= MAX_RECORD {
            return Err(too_big(format!("MFT record {record}")));
        }
        let index = &mut self.index;
        let record = record as usize;
        if index.by_record.len() <= record {
            index.by_record.resize(record + 1, NONE);
        }
        if index.by_record[record] != NONE {
            return Ok(());
        }
        let slot = Slot::try_from(index.nodes.len())
            .ok()
            .filter(|&s| s != NONE)
            .ok_or_else(|| too_big("more than 4 billion records".into()))?;
        let units = name.into_iter();
        let name = push_span(&mut index.names, |buf| wtf8::push_utf16(buf, units.clone()))?;
        let folded = push_span(&mut index.folded, |buf| wtf8::push_folded_utf16(buf, units))?;
        index.nodes.push(Node {
            frn,
            parent: NONE,
            attributes,
            name,
            folded,
        });
        index.by_record[record] = slot;
        self.parents.push(parent);
        Ok(())
    }

    /// Links every node to its parent and returns the index. A root folder is
    /// added if the volume did not report one.
    pub fn finish(mut self, journal: JournalPos) -> VolumeIndex {
        if self.find(ROOT_RECORD).is_none() {
            // Cannot fail: record 5 is below MAX_RECORD and its name is empty.
            let _ = self.add(ROOT_RECORD, 0, FILE_ATTRIBUTE_DIRECTORY, []);
        }
        let root_slot = self.find(ROOT_RECORD).unwrap_or(NONE);
        let parents = std::mem::take(&mut self.parents);
        for (slot, parent) in parents.into_iter().enumerate() {
            let link = if slot as Slot == root_slot {
                NONE
            } else {
                self.find(parent).unwrap_or(NONE)
            };
            self.index.nodes[slot].parent = link;
        }
        self.index.root_slot = root_slot;
        self.index.journal = journal;
        self.index.nodes.shrink_to_fit();
        self.index.names.shrink_to_fit();
        self.index.folded.shrink_to_fit();
        self.index
    }

    /// The slot holding `frn`: same record number, and the same sequence number
    /// unless either is 0.
    fn find(&self, frn: u64) -> Option<Slot> {
        let index = &self.index;
        let slot = *index.by_record.get((frn & RECORD_MASK) as usize)?;
        let node = index.nodes.get(slot as usize)?;
        let (want, have) = (frn >> 48, node.frn >> 48);
        (want == 0 || have == 0 || want == have).then_some(slot)
    }
}

/// Appends to `buf` with `write` and returns the range written.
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
        assert_eq!(ix.folded(notes), Some(&b"notes.txt"[..]));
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

    #[test]
    fn memory_is_counted() {
        let mut b = Builder::new(r"C:\");
        add(&mut b, frn(16, 1), frn(5, 5), 0, "abc");
        let ix = b.finish(JournalPos::default());
        assert!(ix.memory_bytes() >= 2 * size_of::<Node>() + 17 * 4 + 6);
    }
}
