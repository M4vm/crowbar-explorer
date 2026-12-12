//! A file-name index of whole NTFS volumes, read from the MFT.
//!
//! [`read_volume`] asks NTFS for one record per file and folder
//! (`FSCTL_ENUM_USN_DATA`): file reference number, parent reference number,
//! attributes and name. That takes seconds for millions of files, where walking
//! the folders takes minutes. It needs administrator rights: opening a volume
//! handle does. The elevated helper (a later step) runs it.
//!
//! The records go into a [`VolumeIndex`]: names in one contiguous buffer, a
//! case-folded copy for matching, and parents as slot numbers, so a full path is
//! built only when one is shown.
//!
//! The index holds no sizes or dates: the records do not carry them.

mod mft;
mod record;
mod store;
mod volumes;
mod wtf8;

pub use mft::{read_volume, DEFAULT_BUFFER};
pub use record::{enum_buffer, Records, UsnRecord};
pub use store::{Builder, JournalPos, Slot, VolumeIndex, ROOT_RECORD};
pub use volumes::fixed_ntfs_volumes;
pub use wtf8::{fold_str, push_folded_utf16, push_utf16, to_utf16};
