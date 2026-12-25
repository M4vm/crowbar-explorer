//! Saving an index to disk and loading it back.
//!
//! A file is a 16-byte header (magic and format version) and an rkyv archive
//! of [`Saved`]. Loading validates the archive (`bytecheck`) and then the
//! contents (lengths, parents, record numbers), because the elevated helper
//! reads it: a damaged or crafted file gives an error, never a panic or an
//! index whose lookups go out of bounds.
//!
//! Saving compacts: dead nodes and old names are left out, so a loaded index
//! has no garbage.

use crate::store::VolumeIndex;
use rkyv::rancor;
use rkyv::util::AlignedVec;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const MAGIC: [u8; 8] = *b"CRWBIDX\0";
/// Bump when [`Saved`] changes, or what older versions put in it was wrong: an
/// old file is then rebuilt, not misread.
/// 2: no folded names (folded while searching instead).
/// 3: file sizes. 4: when each file was last changed. 5: the files in folders
/// that changed while the drive was read have a path.
const VERSION: u32 = 5;
/// Magic, version, 4 bytes reserved. A multiple of 16 keeps the archive aligned.
const HEADER: usize = 16;

/// An index as saved: live nodes only, names back to back in node order (so
/// lengths are enough), the record-number table left to be rebuilt.
#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize, Debug)]
pub(crate) struct Saved {
    pub root: String,
    pub journal_id: u64,
    pub next_usn: i64,
    pub root_slot: u32,
    /// Sizes are filled in (else every `size` is 0 and means unknown).
    pub sized: bool,
    pub nodes: Vec<SavedNode>,
    pub names: Vec<u8>,
}

#[derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize, Debug, Clone, Copy)]
pub(crate) struct SavedNode {
    pub frn: u64,
    /// Slot in `nodes`, or `u32::MAX` for none.
    pub parent: u32,
    pub attributes: u32,
    pub name_len: u16,
    /// A file's size; 0 for folders (their totals are added up on load).
    pub size: u64,
    /// Seconds since 1970; 0 for folders and where it is not known.
    pub modified: u32,
}

/// Where the index of the volume at `root` (`C:\`) is kept in `dir`.
pub fn index_file(dir: &Path, root: &str) -> PathBuf {
    let letter: String = root.chars().take_while(|&c| c != ':').collect();
    dir.join(format!("{letter}.crowbar-index"))
}

/// Saves `ix` to `path` (compacted) and returns the file's size. Writes a
/// temporary file and renames it over `path`, so a crash never leaves half a
/// file behind.
pub fn save(ix: &VolumeIndex, path: &Path) -> io::Result<u64> {
    write_saved(&ix.to_saved()?, path)
}

/// The second half of [`save`]: callers holding a lock take the copy under
/// it and write after releasing it.
pub(crate) fn write_saved(saved: &Saved, path: &Path) -> io::Result<u64> {
    let bytes = rkyv::to_bytes::<rancor::Error>(saved).map_err(io::Error::other)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written = (|| {
        let mut file = File::create(&tmp)?;
        let mut header = [0u8; HEADER];
        header[..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        file.write_all(&header)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok((HEADER + bytes.len()) as u64)
}

/// Loads an index saved by [`save`]. Its journal position says where to
/// catch up from ([`crate::follow`] does that).
pub fn load(path: &Path) -> io::Result<VolumeIndex> {
    let mut file = File::open(path)?;
    let len = usize::try_from(file.metadata()?.len()).unwrap_or(usize::MAX);
    let mut bytes = AlignedVec::<16>::with_capacity(len.min(1 << 34));
    bytes.extend_from_reader(&mut file)?;
    if bytes.len() < HEADER || bytes[..8] != MAGIC {
        return Err(corrupt("not a Crowbar index file".into()));
    }
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if version != VERSION {
        return Err(corrupt(format!(
            "index format {version}, this build reads {VERSION}"
        )));
    }
    // The archive starts at offset 16 of a 16-aligned buffer, so it is aligned.
    let saved = rkyv::from_bytes::<Saved, rancor::Error>(&bytes[HEADER..])
        .map_err(|e| corrupt(e.to_string()))?;
    drop(bytes);
    VolumeIndex::from_saved(saved)
}

pub(crate) fn corrupt(msg: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("damaged index file: {msg}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{build::v2, Records};
    use crate::store::{Builder, JournalPos};

    const DIR: u32 = 0x10;

    fn frn(record: u64, seq: u64) -> u64 {
        (seq << 48) | record
    }

    fn sample() -> VolumeIndex {
        let mut b = Builder::new(r"C:\");
        for (f, p, a, n) in [
            (frn(20, 1), frn(5, 5), DIR, "Users"),
            (frn(30, 1), frn(20, 1), DIR, "Docs"),
            (frn(40, 1), frn(30, 1), 0x20, "Ünïcode.TXT"),
            (frn(41, 1), frn(30, 1), 0, "gone.txt"),
        ] {
            b.add(f, p, a, n.encode_utf16()).unwrap();
        }
        let mut ix = b.finish(JournalPos {
            id: 3,
            next_usn: 900,
        });
        let mut apply = |f, p, reason, a, n: &str| {
            let buf = v2(f, p, 0, reason, a, n);
            ix.apply(&Records::new(&buf).next().unwrap().unwrap())
                .unwrap();
        };
        apply(frn(41, 1), frn(30, 1), 0x200, 0, "gone.txt");
        apply(frn(30, 1), frn(20, 1), 0x2000, DIR, "Documents");
        ix
    }

    fn paths(ix: &VolumeIndex) -> Vec<(u64, String, Vec<u8>, u32)> {
        let mut v: Vec<_> = ix
            .slots()
            .map(|s| {
                let path = String::from_utf8(ix.path_wtf8(s).unwrap()).unwrap();
                let frn = [frn(20, 1), frn(30, 1), frn(40, 1)]
                    .into_iter()
                    .find(|&f| ix.slot_of(f) == Some(s))
                    .unwrap();
                (frn, path, ix.folded(s).unwrap(), ix.attributes(s).unwrap())
            })
            .collect();
        v.sort();
        v
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crowbar-persist-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_saved_index_loads_back_compacted() {
        let ix = sample();
        assert!(ix.garbage_bytes() > 0);
        let dir = scratch("roundtrip");
        let file = index_file(&dir, ix.root());
        assert_eq!(file.file_name().unwrap(), "C.crowbar-index");
        let size = save(&ix, &file).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().len(), size);
        let loaded = load(&file).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(paths(&loaded), paths(&ix));
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded.root(), r"C:\");
        assert_eq!(
            loaded.journal(),
            JournalPos {
                id: 3,
                next_usn: 900
            }
        );
        assert_eq!(loaded.garbage_bytes(), 0);
        assert_eq!(loaded.slot_of(frn(41, 1)), None);
    }

    #[test]
    fn compacting_in_memory_keeps_everything_live() {
        let ix = sample();
        let before = paths(&ix);
        let ix = ix.compacted().unwrap();
        assert_eq!(paths(&ix), before);
        assert_eq!(ix.garbage_bytes(), 0);
    }

    #[test]
    fn damaged_files_are_errors_not_panics() {
        let dir = scratch("damaged");
        let file = dir.join("C.crowbar-index");
        save(&sample(), &file).unwrap();
        let good = std::fs::read(&file).unwrap();
        let check = |bytes: &[u8]| {
            std::fs::write(&file, bytes).unwrap();
            // Either an error or an index whose lookups all stay in bounds.
            if let Ok(ix) = load(&file) {
                for s in ix.slots() {
                    let _ = (ix.path_wtf8(s), ix.folded(s), ix.parent(s));
                }
            }
        };
        for cut in 0..good.len() {
            check(&good[..cut]);
        }
        for i in 0..good.len() {
            for bit in [0x01, 0x80] {
                let mut bad = good.clone();
                bad[i] ^= bit;
                check(&bad);
            }
        }
        let mut wrong_version = good.clone();
        wrong_version[8] = 99;
        std::fs::write(&file, &wrong_version).unwrap();
        let err = load(&file).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("format 99"), "{err}");
        std::fs::write(&file, b"not an index at all").unwrap();
        assert_eq!(load(&file).unwrap_err().kind(), io::ErrorKind::InvalidData);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inconsistent_contents_are_refused() {
        let good = || sample().to_saved().unwrap();
        let mut s = good();
        s.nodes[1].parent = 99;
        assert!(VolumeIndex::from_saved(s).is_err(), "parent out of range");
        let mut s = good();
        let f = s.nodes[0].frn;
        s.nodes[1].frn = f;
        assert!(VolumeIndex::from_saved(s).is_err(), "duplicate record");
        let mut s = good();
        s.nodes[0].name_len += 1;
        assert!(VolumeIndex::from_saved(s).is_err(), "names do not add up");
        let mut s = good();
        s.root_slot = 99;
        assert!(VolumeIndex::from_saved(s).is_err(), "root out of range");
        let mut s = good();
        s.nodes[0].frn = 1 << 40;
        assert!(VolumeIndex::from_saved(s).is_err(), "absurd record number");
        let mut s = good();
        s.nodes[0].frn = 0;
        assert!(VolumeIndex::from_saved(s).is_err(), "dead node");
        assert!(VolumeIndex::from_saved(good()).is_ok());
    }
}
