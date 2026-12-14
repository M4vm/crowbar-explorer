//! Parsing USN records, as `FSCTL_ENUM_USN_DATA` and `FSCTL_READ_USN_JOURNAL`
//! return them.
//!
//! Portable and bounds-checked: the parser never trusts a length field, so a
//! short or damaged buffer gives an error, not a panic or a read out of bounds.

use std::io;

/// Size of the record header every version shares: length and version.
const HEADER: usize = 8;
const V2_NAME: usize = 60;
const V3_NAME: usize = 76;

/// One file or folder as a USN record describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnRecord<'a> {
    /// File reference number: MFT record number (low 48 bits) and sequence
    /// number (high 16 bits), which changes when the record is reused.
    pub frn: u64,
    /// The parent folder's file reference number.
    pub parent: u64,
    pub usn: i64,
    /// When the change was made: 100 ns units since 1601 (a `FILETIME`).
    pub time: i64,
    /// `USN_REASON_*` flags (zero from `FSCTL_ENUM_USN_DATA`).
    pub reason: u32,
    pub attributes: u32,
    /// The name as UTF-16LE bytes (even length).
    name: &'a [u8],
}

impl UsnRecord<'_> {
    /// The name's UTF-16 code units.
    pub fn name_units(&self) -> impl Iterator<Item = u16> + Clone + '_ {
        self.name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| u16::from_le_bytes(b))
    }
}

/// Splits an `FSCTL_ENUM_USN_DATA` result: the reference number to continue
/// from (the first 8 bytes) and the records after it.
pub fn enum_buffer(buf: &[u8]) -> io::Result<(u64, Records<'_>)> {
    let next = read_u64(buf, 0)?;
    Ok((next, Records::new(&buf[8..])))
}

/// The records in a buffer, in order. Stops after the first error.
pub struct Records<'a> {
    rest: &'a [u8],
}

impl<'a> Records<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { rest: buf }
    }
}

impl<'a> Iterator for Records<'a> {
    type Item = io::Result<UsnRecord<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.rest.is_empty() {
                return None;
            }
            match parse_one(self.rest) {
                Ok((record, len)) => {
                    self.rest = &self.rest[len..];
                    if let Some(record) = record {
                        return Some(Ok(record));
                    }
                }
                Err(e) => {
                    self.rest = &[];
                    return Some(Err(e));
                }
            }
        }
    }
}

/// Parses the record at the start of `buf`: the record (`None` for a version
/// to skip) and its length.
fn parse_one(buf: &[u8]) -> io::Result<(Option<UsnRecord<'_>>, usize)> {
    let len = read_u32(buf, 0)? as usize;
    let major = read_u16(buf, 4)?;
    if len < HEADER || len > buf.len() {
        return Err(bad(format!(
            "record length {len} with {} bytes left",
            buf.len()
        )));
    }
    let rec = &buf[..len];
    let (frn, parent, usn, time, reason, attributes, name_len, name_off, min) = match major {
        2 => (
            read_u64(rec, 8)?,
            read_u64(rec, 16)?,
            read_i64(rec, 24)?,
            read_i64(rec, 32)?,
            read_u32(rec, 40)?,
            read_u32(rec, 52)?,
            read_u16(rec, 56)?,
            read_u16(rec, 58)?,
            V2_NAME,
        ),
        3 => (
            id_128(rec, 8)?,
            id_128(rec, 24)?,
            read_i64(rec, 40)?,
            read_i64(rec, 48)?,
            read_u32(rec, 56)?,
            read_u32(rec, 68)?,
            read_u16(rec, 72)?,
            read_u16(rec, 74)?,
            V3_NAME,
        ),
        // Version 4 records describe changed byte ranges and come in addition
        // to the version 2/3 record for the same change: nothing to index.
        4 => return Ok((None, len)),
        v => return Err(bad(format!("USN record version {v} is not supported"))),
    };
    let (name_len, name_off) = (usize::from(name_len), usize::from(name_off));
    if name_off < min || name_len % 2 != 0 || name_off + name_len > len {
        return Err(bad(format!(
            "name at {name_off}+{name_len} in a {len}-byte record"
        )));
    }
    let record = UsnRecord {
        frn,
        parent,
        usn,
        time,
        reason,
        attributes,
        name: &rec[name_off..name_off + name_len],
    };
    Ok((Some(record), len))
}

/// A 128-bit file ID that must fit in 64 bits, as NTFS's do. ReFS uses the
/// high half; it is not supported yet.
fn id_128(buf: &[u8], at: usize) -> io::Result<u64> {
    let low = read_u64(buf, at)?;
    if read_u64(buf, at + 8)? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "128-bit file IDs (ReFS) are not supported yet",
        ));
    }
    Ok(low)
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn bytes<const N: usize>(buf: &[u8], at: usize) -> io::Result<[u8; N]> {
    buf.get(at..at + N)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| bad(format!("{N} bytes at {at} past the end ({})", buf.len())))
}

fn read_u16(buf: &[u8], at: usize) -> io::Result<u16> {
    bytes(buf, at).map(u16::from_le_bytes)
}

fn read_u32(buf: &[u8], at: usize) -> io::Result<u32> {
    bytes(buf, at).map(u32::from_le_bytes)
}

fn read_u64(buf: &[u8], at: usize) -> io::Result<u64> {
    bytes(buf, at).map(u64::from_le_bytes)
}

fn read_i64(buf: &[u8], at: usize) -> io::Result<i64> {
    bytes(buf, at).map(i64::from_le_bytes)
}

/// Builds USN records byte for byte, for tests here and in other modules.
#[cfg(test)]
pub(crate) mod build {
    /// A version 2 record, padded to 8 bytes like the real ones. Its time
    /// is its `usn`, so tests order changes by it.
    pub fn v2(
        frn: u64,
        parent: u64,
        usn: i64,
        reason: u32,
        attributes: u32,
        name: &str,
    ) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let len = (super::V2_NAME + name.len()).next_multiple_of(8);
        let mut r = vec![0u8; len];
        r[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        r[4..6].copy_from_slice(&2u16.to_le_bytes());
        r[8..16].copy_from_slice(&frn.to_le_bytes());
        r[16..24].copy_from_slice(&parent.to_le_bytes());
        r[24..32].copy_from_slice(&usn.to_le_bytes());
        r[32..40].copy_from_slice(&usn.to_le_bytes());
        r[40..44].copy_from_slice(&reason.to_le_bytes());
        r[52..56].copy_from_slice(&attributes.to_le_bytes());
        r[56..58].copy_from_slice(&(name.len() as u16).to_le_bytes());
        r[58..60].copy_from_slice(&(super::V2_NAME as u16).to_le_bytes());
        r[60..60 + name.len()].copy_from_slice(&name);
        r
    }

    /// A version 3 record with 128-bit IDs (`frn_high` goes in the high half).
    pub fn v3(frn: u64, frn_high: u64, parent: u64, attributes: u32, name: &str) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let len = (super::V3_NAME + name.len()).next_multiple_of(8);
        let mut r = vec![0u8; len];
        r[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        r[4..6].copy_from_slice(&3u16.to_le_bytes());
        r[8..16].copy_from_slice(&frn.to_le_bytes());
        r[16..24].copy_from_slice(&frn_high.to_le_bytes());
        r[24..32].copy_from_slice(&parent.to_le_bytes());
        r[68..72].copy_from_slice(&attributes.to_le_bytes());
        r[72..74].copy_from_slice(&(name.len() as u16).to_le_bytes());
        r[74..76].copy_from_slice(&(super::V3_NAME as u16).to_le_bytes());
        r[76..76 + name.len()].copy_from_slice(&name);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::build::{v2, v3};
    use super::*;

    fn name(r: &UsnRecord<'_>) -> String {
        String::from_utf16(&r.name_units().collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn reads_an_enum_buffer_of_v2_and_v3_records() {
        let mut buf = 0x1234u64.to_le_bytes().to_vec();
        buf.extend(v2(0x0001_0000_0000_0040, 5, 77, 0x100, 0x20, "notes.txt"));
        buf.extend(v3(0x41, 0, 0x40, 0x10, "Ünïcode"));
        let (next, records) = enum_buffer(&buf).unwrap();
        let records: Vec<_> = records.collect::<io::Result<_>>().unwrap();
        assert_eq!(next, 0x1234);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].frn, 0x0001_0000_0000_0040);
        assert_eq!((records[0].parent, records[0].usn), (5, 77));
        assert_eq!((records[0].reason, records[0].attributes), (0x100, 0x20));
        assert_eq!(name(&records[0]), "notes.txt");
        assert_eq!((records[1].frn, records[1].parent), (0x41, 0x40));
        assert_eq!(name(&records[1]), "Ünïcode");
    }

    #[test]
    fn version_4_records_are_skipped() {
        let mut v4 = vec![0u8; 16];
        v4[0..4].copy_from_slice(&16u32.to_le_bytes());
        v4[4..6].copy_from_slice(&4u16.to_le_bytes());
        let mut buf = v4;
        buf.extend(v2(0x40, 5, 0, 0, 0, "a"));
        let records: Vec<_> = Records::new(&buf).collect::<io::Result<_>>().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(name(&records[0]), "a");
    }

    #[test]
    fn refs_ids_are_refused() {
        let buf = v3(0x40, 1, 5, 0, "x");
        let err = Records::new(&buf).next().unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn damaged_buffers_are_errors_not_panics() {
        let good = v2(0x40, 5, 0, 0, 0, "name.txt");
        // Every truncation of a good record.
        for cut in 1..good.len() {
            let mut it = Records::new(&good[..cut]);
            assert!(it.next().unwrap().is_err(), "cut at {cut}");
            assert!(it.next().is_none(), "stops after an error");
        }
        // A length of zero would loop forever if it were accepted.
        let mut zero = good.clone();
        zero[0..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(Records::new(&zero).next().unwrap().is_err());
        // A name that runs past the record.
        let mut long_name = good.clone();
        long_name[56..58].copy_from_slice(&200u16.to_le_bytes());
        assert!(Records::new(&long_name).next().unwrap().is_err());
        // A name inside the fixed fields.
        let mut early_name = good.clone();
        early_name[58..60].copy_from_slice(&8u16.to_le_bytes());
        assert!(Records::new(&early_name).next().unwrap().is_err());
        // An odd name length.
        let mut odd = good;
        odd[56..58].copy_from_slice(&3u16.to_le_bytes());
        assert!(Records::new(&odd).next().unwrap().is_err());
        // An unknown version.
        let mut v9 = v2(0x40, 5, 0, 0, 0, "x");
        v9[4..6].copy_from_slice(&9u16.to_le_bytes());
        assert!(Records::new(&v9).next().unwrap().is_err());
        assert!(enum_buffer(&[1, 2, 3]).is_err());
    }
}
