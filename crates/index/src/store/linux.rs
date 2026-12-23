//! What the Linux index (`crate::local`) does to a [`VolumeIndex`]: it adds,
//! resizes and removes by slot. There are no file reference numbers here
//! (inode numbers are shared by hard links and by filesystems), so each node
//! gets a number made from its slot, only to mark it live and to fit the
//! saved form, and the record-number table stays empty.

use super::{
    make_room, push_span, too_big, Node, Slot, VolumeIndex, FILE_ATTRIBUTE_DIRECTORY,
    FIRST_USER_RECORD, MAX_NAME_BYTES, MAX_RECORD, NONE, ROOT_RECORD,
};
use crate::persist::Saved;
use std::io;

impl VolumeIndex {
    /// An index that holds only its root folder. `root` ends with `/`.
    pub(crate) fn local(root: String) -> io::Result<Self> {
        let mut ix = Self::empty(root);
        ix.root_slot = ix.push_node(ROOT_RECORD, NONE, FILE_ATTRIBUTE_DIRECTORY, b"", 0)?;
        Ok(ix)
    }

    /// Adds a file or folder. Its size joins the folders above it once
    /// [`Self::start_totals`] was called.
    pub(crate) fn push_local(
        &mut self,
        parent: Slot,
        attributes: u32,
        name: &[u8],
        size: u64,
    ) -> io::Result<Slot> {
        let number = self.nodes.len() as u64 + FIRST_USER_RECORD;
        if number >= MAX_RECORD {
            return Err(too_big("more than 268 million files".into()));
        }
        let slot = self.push_node(number, parent, attributes, name, size)?;
        self.carry(parent, size, true);
        Ok(slot)
    }

    fn push_node(
        &mut self,
        frn: u64,
        parent: Slot,
        attributes: u32,
        name: &[u8],
        size: u64,
    ) -> io::Result<Slot> {
        // Below MAX_RECORD, so it fits.
        let slot = self.nodes.len() as Slot;
        make_room(&mut self.names, MAX_NAME_BYTES, self.settled);
        let name = push_span(&mut self.names, |buf| buf.extend_from_slice(name))?;
        make_room(&mut self.nodes, 1, self.settled);
        self.nodes.push(Node {
            frn,
            parent,
            attributes,
            name,
            size,
        });
        make_room(&mut self.dates, 1, self.settled);
        self.dates.push(0);
        self.live += 1;
        Ok(slot)
    }

    /// Removes one node, taking its size (a folder's total) from the folders
    /// above. The caller removes what is below a folder, after the folder:
    /// then those sizes are not taken away twice.
    pub(crate) fn remove_local(&mut self, slot: Slot) {
        self.kill(slot);
    }

    /// Sets a file's size. False if it had it already.
    pub(crate) fn resize_local(&mut self, slot: Slot, size: u64) -> bool {
        let Some(node) = self.nodes.get_mut(slot as usize).filter(|n| n.frn != 0) else {
            return false;
        };
        let (old, parent) = (node.size, node.parent);
        node.size = size;
        self.carry(parent, size.saturating_sub(old), true);
        self.carry(parent, old.saturating_sub(size), false);
        old != size
    }

    /// Sets when a file was last changed (as a `FILETIME`; 0: not known).
    /// False if it was that already.
    pub(crate) fn date_local(&mut self, slot: Slot, modified: i64) -> bool {
        self.set_date(slot, modified)
    }

    pub(crate) fn set_attributes_local(&mut self, slot: Slot, attributes: u32) {
        if let Some(node) = self.nodes.get_mut(slot as usize) {
            node.attributes = attributes;
        }
    }

    /// The first read is done: adds up every folder's total and keeps them
    /// current from now on, and gives back spare room.
    pub(crate) fn start_totals(&mut self) {
        self.sized = true;
        self.add_up_folders();
        self.nodes.shrink_to_fit();
        self.dates.shrink_to_fit();
        self.names.shrink_to_fit();
        self.settled = true;
    }

    /// Back from the saved form, checked as on Windows.
    pub(crate) fn from_saved_local(saved: Saved) -> io::Result<Self> {
        let mut ix = Self::from_saved(saved)?;
        ix.by_record = Vec::new();
        // Numbers follow the slots again, so new ones are never taken.
        let root = ix.root_slot as usize;
        for (slot, node) in ix.nodes.iter_mut().enumerate() {
            if slot != root {
                node.frn = slot as u64 + FIRST_USER_RECORD;
            }
        }
        Ok(ix)
    }

    /// Slots of removed files.
    pub(crate) fn dead(&self) -> usize {
        self.nodes.len() - self.live
    }

    /// Drops dead nodes and old names. Returns each old slot's new one
    /// (`Slot::MAX` for the dead).
    pub(crate) fn compact_local(&mut self) -> io::Result<Vec<Slot>> {
        let saved = self.to_saved()?;
        let mut next: Slot = 0;
        let moved = self
            .nodes
            .iter()
            .map(|node| {
                if node.frn == 0 {
                    return NONE;
                }
                next += 1;
                next - 1
            })
            .collect();
        *self = Self::from_saved_local(saved)?;
        Ok(moved)
    }
}
