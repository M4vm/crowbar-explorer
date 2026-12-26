//! A file-name index of whole NTFS volumes, read from the MFT.
//!
//! [`read_volume`] asks NTFS for one record per file and folder
//! (`FSCTL_ENUM_USN_DATA`): file reference number, parent reference number,
//! attributes and name. That takes seconds for millions of files, where walking
//! the folders takes minutes. It needs administrator rights: opening a volume
//! handle does. The elevated helper (a later step) runs it.
//!
//! The records go into a [`VolumeIndex`]: names in one contiguous buffer and
//! parents as slot numbers, so a full path is built only when one is shown.
//! [`search`] matches names in parallel, case-folding them as it goes.
//!
//! [`follow`] keeps an index current from the volume's change journal;
//! [`save`] and [`load`] keep it across restarts, so only the changes since
//! the last save are read again.
//!
//! Those records carry no sizes or dates: [`read_volume_sized`] reads them
//! from the MFT's own records afterwards, and following keeps them and every
//! folder's total current. Folders have no date.
//!
//! On Linux there is no such list of names to read: `local` walks the disks
//! instead, with the user's own rights, into the same [`VolumeIndex`].

use std::io;
use std::path::Path;

mod badge;
mod engine;
pub mod filter;
pub mod fuzzy;
mod journal;
#[cfg(target_os = "linux")]
pub mod local;
pub mod map;
mod mft;
mod persist;
#[cfg(windows)]
pub mod pipe;
pub mod proto;
mod record;
pub mod remote;
mod removal;
mod search;
mod sizes;
mod store;
mod volumes;
#[cfg(windows)]
mod win;
mod wtf8;

pub use badge::Badge;
pub use engine::{noise, Engine, MAX_RECENT, SAVE_EVERY};
pub use journal::{apply_journal_buffer, follow, FollowEvent, Follower, Shared};
pub use mft::{read_volume, read_volume_sized, DEFAULT_BUFFER};
pub use persist::{index_file, load, save};
pub use record::{enum_buffer, Records, UsnRecord};
pub use search::{search, Hit, Hits, Query};
pub use sizes::fill as fill_sizes;
pub use store::{Builder, Change, JournalPos, Slot, VolumeIndex, ROOT_RECORD};
pub use volumes::{fixed_ntfs_volumes, new_fixed_ntfs_volumes};
pub use wtf8::{fold_str, fold_wtf8, push_folded_utf16, push_utf16, to_utf16};

/// The file reference number of `path` (MFT record and sequence number), the
/// key [`VolumeIndex::slot_of`] takes. Reads metadata only: a cloud-only file
/// stays online-only, and a link is not followed.
pub fn file_reference(path: &Path) -> io::Result<u64> {
    #[cfg(windows)]
    {
        win::file_reference(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "file reference numbers need Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(windows)]
    fn file_references_tell_files_apart_and_survive_a_rename() {
        let dir = std::env::temp_dir().join(format!("crowbar-frn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let fa = super::file_reference(&a).unwrap();
        assert_ne!(fa, super::file_reference(&b).unwrap());
        let moved = dir.join("moved.txt");
        std::fs::rename(&a, &moved).unwrap();
        assert_eq!(super::file_reference(&moved).unwrap(), fa);
        assert!(super::file_reference(&a).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
