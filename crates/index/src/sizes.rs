//! File sizes and dates for a whole NTFS volume, from each file's MFT record.
//!
//! `FSCTL_ENUM_USN_DATA` (what builds the index) carries no sizes, and
//! opening every file for its size would take minutes for millions. So
//! [`fill`] asks NTFS for each file's MFT record (`FSCTL_GET_NTFS_FILE_RECORD`)
//! and takes the size from its unnamed `$DATA` attribute: the size Explorer
//! shows (named streams are not counted, as in Explorer). Folders have none;
//! their totals are added up in the index. When the file was last changed is
//! in the same record's `$STANDARD_INFORMATION`.
//!
//! This runs right after the index is read, which has just brought the MFT
//! into the file cache, so the records come from memory. Measured against
//! reading `$MFT` raw from the volume (docs/BENCHMARKS.md): C:, 2.0M files,
//! 5.8 s one record at a time, 19.6 s raw (3.1 GB of disk at 190 MB/s); and
//! E: refuses raw reads (a third-party filter driver), while records work.
//!
//! The record parsing below works on plain bytes, so it is tested anywhere;
//! only asking the volume needs Windows (and administrator rights).

// Elsewhere only the tests use the parsing.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::journal::{read, write, Shared};
use crate::store::VolumeIndex;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

const SIGNATURE: &[u8; 4] = b"FILE";
const IN_USE: u16 = 0x01;
const ATTR_STANDARD: u32 = 0x10;
const ATTR_LIST: u32 = 0x20;
const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;
/// The record number is the low 48 bits of a file reference number.
const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// The attributes of an MFT record (fixups already undone, as NTFS returns
/// records): `(type, attribute bytes)`, stopping at the end marker or at the
/// first attribute that does not fit.
fn attributes(record: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let mut at = u16_at(record, 0x14).map_or(usize::MAX, usize::from);
    std::iter::from_fn(move || {
        let kind = u32_at(record, at)?;
        if kind == ATTR_END {
            return None;
        }
        let len = u32_at(record, at + 4)? as usize;
        if len < 0x18 {
            return None;
        }
        let attr = record.get(at..at.checked_add(len)?)?;
        at += len;
        Some((kind, attr))
    })
}

/// The size one record gives, if any: the record its `$DATA` belongs to (0
/// for its own, else its base record's, for an extension record) and that
/// size. Only the unnamed stream's first piece carries the size.
fn record_size(record: &[u8]) -> Option<(u64, u64)> {
    if record.get(..4)? != SIGNATURE || u16_at(record, 0x16)? & IN_USE == 0 {
        return None;
    }
    let base = u64_at(record, 0x20)? & RECORD_MASK;
    let (_, attr) = attributes(record).find(|(kind, a)| *kind == ATTR_DATA && a[9] == 0)?;
    let size = if attr[8] == 0 {
        // Resident: the value is in the record.
        u64::from(u32_at(attr, 0x10)?)
    } else if u64_at(attr, 0x10)? == 0 {
        // Non-resident, first piece: the stream's real size.
        u64_at(attr, 0x30)?
    } else {
        // A later piece of a stream spread over several records.
        return None;
    };
    Some((base, size))
}

/// When the file of a base record was last changed (a `FILETIME`), from its
/// `$STANDARD_INFORMATION`; 0 if it has none.
fn record_modified(record: &[u8]) -> i64 {
    let read = || {
        let (_, attr) = attributes(record).find(|(kind, _)| *kind == ATTR_STANDARD)?;
        if attr[8] != 0 {
            return None; // Always resident.
        }
        let value = u16_at(attr, 0x14)? as usize;
        // After the time it was created.
        i64::try_from(u64_at(attr, value + 8)?).ok()
    };
    read().unwrap_or(0)
}

/// The record holding the first piece of the unnamed `$DATA` stream of a file
/// whose attributes spread over several records, from its (resident)
/// `$ATTRIBUTE_LIST`.
fn data_record(record: &[u8]) -> Option<u64> {
    let (_, attr) = attributes(record).find(|(kind, _)| *kind == ATTR_LIST)?;
    if attr[8] != 0 {
        return None; // A non-resident list: left to the open-by-ID fallback.
    }
    let value_len = u32_at(attr, 0x10)? as usize;
    let value_off = u16_at(attr, 0x14)? as usize;
    let list = attr.get(value_off..value_off.checked_add(value_len)?)?;
    let mut at = 0;
    while at + 0x1A <= list.len() {
        let kind = u32_at(list, at)?;
        let len = u16_at(list, at + 4)? as usize;
        if len < 0x1A {
            return None;
        }
        if kind == ATTR_DATA && list[at + 6] == 0 && u64_at(list, at + 8)? == 0 {
            return Some(u64_at(list, at + 0x10)? & RECORD_MASK);
        }
        at += len;
    }
    None
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// Fills in the size and date of every file in `ix` (see the module docs) and says
/// how many it found. Needs administrator rights.
pub fn fill(ix: &mut VolumeIndex) -> io::Result<usize> {
    fill_until(ix, &AtomicBool::new(false))
}

/// [`fill`], given up between files once `stop` is set: `ix` then stays as it
/// was, without sizes.
pub(crate) fn fill_until(ix: &mut VolumeIndex, stop: &AtomicBool) -> io::Result<usize> {
    let facts = read_facts(ix.root(), &ix.file_references(), stop)?;
    set_facts(ix, &facts);
    Ok(facts.len())
}

/// [`fill_until`] for an index that is searched meanwhile, and that nothing
/// else changes: it is locked only while the sizes are put in.
pub(crate) fn fill_shared(index: &Shared, stop: &AtomicBool) -> io::Result<()> {
    let (root, frns) = {
        let ix = read(index);
        (ix.root().to_owned(), ix.file_references())
    };
    let facts = read_facts(&root, &frns, stop)?;
    set_facts(&mut write(index), &facts);
    Ok(())
}

/// Reads the size and date of the files `frns` (in record order).
fn read_facts(root: &str, frns: &[u64], stop: &AtomicBool) -> io::Result<Vec<Facts>> {
    #[cfg(windows)]
    {
        imp::read_facts(root, frns, stop)
    }
    #[cfg(not(windows))]
    {
        let _ = (root, frns, stop);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "reading the MFT needs Windows",
        ))
    }
}

/// Puts `facts` (in record order) into `ix`.
fn set_facts(ix: &mut VolumeIndex, facts: &[Facts]) {
    ix.set_file_facts(|frn| {
        facts
            .binary_search_by_key(&(frn & RECORD_MASK), |&(record, ..)| record)
            .ok()
            .map(|i| (facts[i].1, facts[i].2))
    });
}

/// A file's record number, size and date (a `FILETIME`).
type Facts = (u64, u64, i64);

/// The facts of the files `frns`, from `facts_of`, where it has any. Gives up
/// between two files once `stop` is set.
fn facts_until(
    frns: &[u64],
    stop: &AtomicBool,
    mut facts_of: impl FnMut(u64) -> Option<(u64, i64)>,
) -> io::Result<Vec<Facts>> {
    let mut facts = Vec::with_capacity(frns.len());
    for &frn in frns {
        if stop.load(Ordering::Relaxed) {
            return Err(crate::mft::stopped());
        }
        if let Some((size, modified)) = facts_of(frn) {
            facts.push((frn & RECORD_MASK, size, modified));
        }
    }
    Ok(facts)
}

#[cfg(windows)]
pub(crate) mod imp {
    use super::{data_record, facts_until, record_modified, record_size, Facts, RECORD_MASK};
    use crate::win::{as_bytes, open_volume, win_err, Owned};
    use std::ffi::c_void;
    use std::io;
    use std::sync::atomic::AtomicBool;
    use windows::Win32::Storage::FileSystem::{
        FileBasicInfo, FileIdType, FileStandardInfo, GetFileInformationByHandleEx, OpenFileById,
        FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
    };
    use windows::Win32::System::Ioctl::{
        FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA, NTFS_FILE_RECORD_INPUT_BUFFER,
        NTFS_VOLUME_DATA_BUFFER,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    /// Threads asking for records at once, each with its own volume handle (a
    /// synchronous handle serves one request at a time).
    const THREADS: usize = 8;

    pub fn read_facts(root: &str, frns: &[u64], stop: &AtomicBool) -> io::Result<Vec<Facts>> {
        let record_bytes = volume_data(&open_volume(root, false)?)?.BytesPerFileRecordSegment;
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, THREADS);
        // Contiguous runs of record numbers per thread: each reads nearby
        // records, as the MFT lies on disk.
        let per = frns.len().div_ceil(threads).max(1);
        let parts: Vec<io::Result<Vec<Facts>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = frns
                .chunks(per)
                .map(|part| {
                    scope.spawn(move || -> io::Result<Vec<Facts>> {
                        let volume = open_volume(root, false)?;
                        let mut buf = vec![0u64; (record_bytes as usize + 16).div_ceil(8)];
                        facts_until(part, stop, |frn| {
                            facts_from_record(&volume, frn, &mut buf)
                                .or_else(|| facts_by_id(&volume, frn))
                        })
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(io::Error::other("a size thread panicked")))
                })
                .collect()
        });
        // Parts in order, each in record order: the whole is sorted by record.
        let mut table = Vec::with_capacity(frns.len());
        for part in parts {
            table.extend(part?);
        }
        Ok(table)
    }

    /// The size and date of file `frn` from its MFT record (and the record holding its
    /// data, for a file spread over several), as NTFS returns them.
    fn facts_from_record(volume: &Owned, frn: u64, buf: &mut [u64]) -> Option<(u64, i64)> {
        let record = frn & RECORD_MASK;
        let bytes = file_record(volume, record, buf)?;
        let modified = record_modified(bytes);
        let own = match record_size(bytes) {
            Some((0, size)) => return Some((size, modified)),
            _ => data_record(bytes)?,
        };
        match record_size(file_record(volume, own, buf)?)? {
            (base, size) if base == record => Some((size, modified)),
            _ => None,
        }
    }

    /// MFT record `record` (fixups already undone by NTFS), or `None` if it
    /// is not in use (NTFS then returns the nearest record below it).
    fn file_record<'a>(volume: &Owned, record: u64, buf: &'a mut [u64]) -> Option<&'a [u8]> {
        let input = NTFS_FILE_RECORD_INPUT_BUFFER {
            FileReferenceNumber: i64::try_from(record).ok()?,
        };
        let mut returned = 0u32;
        let size = u32::try_from(size_of_val(buf)).ok()?;
        // SAFETY: input and output pointers and sizes describe `input` and
        // `buf`, both alive across the synchronous call.
        unsafe {
            DeviceIoControl(
                volume.0,
                FSCTL_GET_NTFS_FILE_RECORD,
                Some(&input as *const _ as *const c_void),
                size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
                Some(buf.as_mut_ptr() as *mut c_void),
                size,
                Some(&mut returned),
                None,
            )
        }
        .ok()?;
        // NTFS_FILE_RECORD_OUTPUT_BUFFER: reference number, length, record.
        let bytes = as_bytes(buf);
        let bytes = bytes.get(..(returned as usize).min(bytes.len()))?;
        let got = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
        let len = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
        (got & RECORD_MASK == record).then_some(())?;
        bytes.get(12..12usize.checked_add(len)?)
    }

    /// The current size and date (a `FILETIME`) of file `frn` on the volume `volume` is on, from the
    /// file system (opened by ID for its attributes only: no data is read, a
    /// cloud file stays online-only). `None` if it is gone or a folder.
    pub fn facts_by_id(volume: &Owned, frn: u64) -> Option<(u64, i64)> {
        let id = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 {
                FileId: i64::from_ne_bytes(frn.to_ne_bytes()),
            },
        };
        // SAFETY: `id` is a complete descriptor that lives across the call; no
        // security attributes. The handle is owned and closed on drop.
        let file = unsafe {
            OpenFileById(
                volume.0,
                &id,
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            )
        }
        .ok()
        .map(Owned)?;
        let mut info = FILE_STANDARD_INFO::default();
        // SAFETY: the output pointer and size describe `info`, alive across
        // the call.
        unsafe {
            GetFileInformationByHandleEx(
                file.0,
                FileStandardInfo,
                &mut info as *mut _ as *mut c_void,
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        }
        .ok()?;
        if info.Directory != 0 {
            return None;
        }
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: as above, for `basic`.
        let dated = unsafe {
            GetFileInformationByHandleEx(
                file.0,
                FileBasicInfo,
                &mut basic as *mut _ as *mut c_void,
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        let modified = dated.map_or(0, |()| basic.LastWriteTime);
        Some((u64::try_from(info.EndOfFile).unwrap_or(0), modified))
    }

    fn volume_data(volume: &Owned) -> io::Result<NTFS_VOLUME_DATA_BUFFER> {
        let mut data = NTFS_VOLUME_DATA_BUFFER::default();
        let mut returned = 0u32;
        // SAFETY: the output pointer and size describe `data`, alive across
        // the synchronous call; no input buffer.
        unsafe {
            DeviceIoControl(
                volume.0,
                FSCTL_GET_NTFS_VOLUME_DATA,
                None,
                0,
                Some(&mut data as *mut _ as *mut c_void),
                size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
                Some(&mut returned),
                None,
            )
        }
        .map_err(win_err)?;
        if !(1024..=65536).contains(&data.BytesPerFileRecordSegment) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected MFT record size",
            ));
        }
        Ok(data)
    }

    #[cfg(test)]
    mod tests {
        /// Fills sizes for the whole system drive: opt-in, elevated.
        #[test]
        #[ignore = "reads the whole system drive"]
        fn sizes_match_the_file_system() {
            let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
            let mut ix = match crate::read_volume(&format!(r"{system}\"), crate::DEFAULT_BUFFER) {
                Err(e) => {
                    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
                    return;
                }
                Ok(ix) => ix,
            };
            let found = crate::fill_sizes(&mut ix).unwrap();
            assert!(found > 10_000, "{found} sizes");
            for file in [r"Windows\notepad.exe", r"Windows\explorer.exe"] {
                let path = std::path::PathBuf::from(format!(r"{system}\{file}"));
                let frn = crate::file_reference(&path).unwrap();
                let slot = ix.slot_of(frn).unwrap();
                let meta = std::fs::metadata(&path).unwrap();
                assert_eq!(ix.size(slot), Some(meta.len()));
                let modified = meta.modified().unwrap();
                let since = modified.duration_since(std::time::UNIX_EPOCH).unwrap();
                assert_eq!(ix.modified(slot), Some(since.as_secs() as i64));
            }
            let windows = ix
                .slot_of(
                    crate::file_reference(std::path::Path::new(&format!(r"{system}\Windows")))
                        .unwrap(),
                )
                .unwrap();
            assert!(ix.size(windows).unwrap() > 1 << 30, "Windows is over 1 GB");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORD: usize = 1024;

    #[test]
    fn reading_sizes_stops_between_files() {
        let stop = AtomicBool::new(false);
        let mut asked = 0;
        let mut facts = |frn: u64| {
            asked += 1;
            stop.store(asked == 3, Ordering::Relaxed);
            (frn != 7 << 48 | 21).then_some((frn & 0xFF, 5))
        };
        let frns: Vec<u64> = (20..30).map(|r| 7 << 48 | r).collect();
        let two = facts_until(&frns[..2], &stop, &mut facts).unwrap();
        assert_eq!(two, [(20, 20, 5)]);
        let err = facts_until(&frns, &stop, &mut facts).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(asked, 3);
    }

    /// A record as NTFS returns it (fixups undone), holding `attrs`.
    fn record(base: u64, in_use: bool, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; RECORD];
        r[..4].copy_from_slice(SIGNATURE);
        r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        r[0x16..0x18].copy_from_slice(&u16::from(in_use).to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
        let mut at = 0x38;
        for a in attrs {
            r[at..at + a.len()].copy_from_slice(a);
            at += a.len();
        }
        r[at..at + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        r
    }

    fn resident(kind: u32, name_len: u8, value: &[u8]) -> Vec<u8> {
        let len = (0x18 + value.len()).next_multiple_of(8);
        let mut a = vec![0u8; len];
        a[..4].copy_from_slice(&kind.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[9] = name_len;
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
        a[0x18..0x18 + value.len()].copy_from_slice(value);
        a
    }

    fn resident_data(name_len: u8, value_len: usize) -> Vec<u8> {
        resident(ATTR_DATA, name_len, &vec![7; value_len])
    }

    fn nonresident_data(start_vcn: u64, size: u64) -> Vec<u8> {
        let mut a = vec![0u8; 0x48];
        a[..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        a[4..8].copy_from_slice(&0x48u32.to_le_bytes());
        a[8] = 1;
        a[0x10..0x18].copy_from_slice(&start_vcn.to_le_bytes());
        a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
        a
    }

    /// An `$ATTRIBUTE_LIST` entry: type, name length, first VCN, record.
    fn list_entry(kind: u32, name_len: u8, vcn: u64, record: u64) -> Vec<u8> {
        let mut e = vec![0u8; 0x20];
        e[..4].copy_from_slice(&kind.to_le_bytes());
        e[4..6].copy_from_slice(&0x20u16.to_le_bytes());
        e[6] = name_len;
        e[8..16].copy_from_slice(&vcn.to_le_bytes());
        e[0x10..0x18].copy_from_slice(&(record | 3 << 48).to_le_bytes());
        e
    }

    #[test]
    fn dates_come_from_the_standard_information() {
        let mut times = [0u8; 0x30];
        times[..8].copy_from_slice(&1u64.to_le_bytes());
        times[8..16].copy_from_slice(&134_000_000_000_000_000u64.to_le_bytes());
        let r = record(0, true, &[resident(0x10, 0, &times), resident_data(0, 3)]);
        assert_eq!(record_modified(&r), 134_000_000_000_000_000);
        // None, cut short, or nonsense: not known.
        assert_eq!(record_modified(&record(0, true, &[resident_data(0, 3)])), 0);
        let short = record(0, true, &[resident(0x10, 0, &times[..8])]);
        assert_eq!(record_modified(&short), 0);
        let odd = record(0, true, &[resident(0x10, 0, &[0xFF; 0x30])]);
        assert_eq!(record_modified(&odd), 0);
        assert_eq!(record_modified(&[]), 0);
    }

    #[test]
    fn sizes_come_from_the_unnamed_data_stream() {
        let other = resident(0x10, 0, &[0; 0x30]);
        // Resident data after another attribute.
        let r = record(0, true, &[other.clone(), resident_data(0, 300)]);
        assert_eq!(record_size(&r), Some((0, 300)));
        // A named stream only (Zone.Identifier): no size.
        assert_eq!(
            record_size(&record(0, true, &[resident_data(15, 26)])),
            None
        );
        // A named stream first, then the unnamed one.
        let r = record(0, true, &[resident_data(15, 26), resident_data(0, 9)]);
        assert_eq!(record_size(&r), Some((0, 9)));
        // Big file, non-resident.
        let r = record(0, true, &[nonresident_data(0, 5_000_000_000)]);
        assert_eq!(record_size(&r), Some((0, 5_000_000_000)));
        // Not in use.
        assert_eq!(record_size(&record(0, false, &[resident_data(0, 9)])), None);
        // An extension record: a later piece says nothing, the first piece
        // gives the base record's size.
        let r = record(77 | 4 << 48, true, &[nonresident_data(100, 7)]);
        assert_eq!(record_size(&r), None);
        let r = record(77 | 4 << 48, true, &[nonresident_data(0, 42)]);
        assert_eq!(record_size(&r), Some((77, 42)));
        // A folder: no data.
        assert_eq!(record_size(&record(0, true, &[other])), None);
    }

    #[test]
    fn spread_files_name_the_record_with_their_data() {
        let list = [
            list_entry(0x10, 0, 0, 50),
            list_entry(ATTR_DATA, 4, 0, 60),   // a named stream
            list_entry(ATTR_DATA, 0, 900, 61), // a later piece
            list_entry(ATTR_DATA, 0, 0, 62),   // the first piece
        ]
        .concat();
        let r = record(0, true, &[resident(ATTR_LIST, 0, &list)]);
        assert_eq!(record_size(&r), None);
        assert_eq!(data_record(&r), Some(62));
        // A list without the unnamed stream's first piece.
        let r = record(0, true, &[resident(ATTR_LIST, 0, &list[..0x40])]);
        assert_eq!(data_record(&r), None);
        // A non-resident list is not read.
        let mut nonres = resident(ATTR_LIST, 0, &list);
        nonres[8] = 1;
        assert_eq!(data_record(&record(0, true, &[nonres])), None);
    }

    #[test]
    fn damaged_records_are_skipped() {
        let good = record(0, true, &[resident_data(0, 5)]);
        assert_eq!(record_size(&good), Some((0, 5)));
        let mut bad_sig = good.clone();
        bad_sig[0] = b'B';
        let mut runaway = good.clone();
        runaway[0x3C..0x40].copy_from_slice(&u32::MAX.to_le_bytes()); // attribute length
        let mut tiny = good.clone();
        tiny[0x3C..0x40].copy_from_slice(&0u32.to_le_bytes());
        let mut far = good.clone();
        far[0x14..0x16].copy_from_slice(&0xFFF0u16.to_le_bytes()); // first attribute
        for r in [bad_sig, runaway, tiny, far] {
            assert_eq!(record_size(&r), None);
            assert_eq!(data_record(&r), None);
        }
        assert_eq!(record_size(&good[..0x30]), None);
    }

    #[test]
    fn garbage_never_panics() {
        let list = [list_entry(ATTR_DATA, 0, 0, 62)].concat();
        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..5000 {
            let mut r = record(
                0,
                true,
                &[resident(ATTR_LIST, 0, &list), resident_data(0, 5)],
            );
            for _ in 0..8 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let at = (seed % 0x100) as usize;
                r[at] = (seed >> 32) as u8;
            }
            let _ = record_size(&r);
            let _ = data_record(&r);
        }
    }
}
