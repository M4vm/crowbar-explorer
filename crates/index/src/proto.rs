//! Messages between the app and the index helper, and how they are framed.
//!
//! A frame is a little-endian `u32` length and that many payload bytes; a
//! payload is a tag byte and the message's fields. Hand-written rather than
//! derived, so the code the SYSTEM helper runs on untrusted input is small
//! and every length is checked: requests over [`MAX_REQUEST`] bytes, strings
//! or lists longer than what is left, unknown tags and trailing bytes are all
//! errors. Responses come from the helper and get a larger cap.

use crate::filter::{Files, Filter};
use crate::map::MapItem;
use std::io::{self, Read, Write};
use std::num::NonZeroU32;

/// Bumped when a message changes; the app offers to update the helper when
/// the versions differ. 2: folder sizes. 3: recent changes. 4: project
/// badges with folder sizes. 5: search filters, size maps. 6: size and date
/// with the search results.
pub const PROTOCOL_VERSION: u32 = 6;
/// The largest request the helper reads.
pub const MAX_REQUEST: usize = 64 * 1024;
/// The largest response the app reads.
pub const MAX_RESPONSE: usize = 16 * 1024 * 1024;
/// Results per search the helper sends at most.
pub const MAX_LIMIT: u32 = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// The first message on a connection.
    Hello {
        version: u32,
    },
    Status,
    /// Starts search `id`, once those before it are done (answered with
    /// `Hits` or `Error`, unless it is cancelled).
    Search {
        id: u32,
        /// Words only: the app has taken the filters out.
        text: String,
        filter: Filter,
        scope: Option<Scope>,
        limit: u32,
    },
    Cancel {
        id: u32,
    },
    /// The size of a folder and of each folder in it (answered with `Sizes`
    /// or `Error`).
    Sizes {
        id: u32,
        folder: Scope,
    },
    /// Files changed lately on every drive, newest first (answered with
    /// `Recent`).
    Recent {
        id: u32,
        limit: u32,
    },
    /// The largest files and folders below a folder (answered with `Map` or
    /// `Error`).
    Map {
        id: u32,
        folder: Scope,
        limit: u32,
    },
}

/// A folder to search below: its drive letter and file reference number,
/// both found by the app with the user's own rights (the helper never opens a
/// path for a client).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope {
    pub drive: u8,
    pub frn: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Hello {
        version: u32,
    },
    Status(Vec<VolumeStatus>),
    /// Results of search `id`, in batches; the last has `done` set.
    Hits {
        id: u32,
        total: u64,
        done: bool,
        items: Vec<Item>,
    },
    Error {
        id: u32,
        message: String,
    },
    /// Answers `Sizes`: the folder's total and its folders' totals, in bytes.
    Sizes {
        id: u32,
        total: u64,
        folders: Vec<FolderSize>,
    },
    /// Answers `Recent`.
    Recent {
        id: u32,
        items: Vec<RecentChange>,
    },
    /// Answers `Map`: see [`crate::map`].
    Map {
        id: u32,
        items: Vec<MapItem>,
    },
}

/// A file changed lately: its full path (WTF-8) and when (100 ns units
/// since 1601, as a `FILETIME`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentChange {
    pub path: Vec<u8>,
    pub time: i64,
}

/// A folder's name (WTF-8, see [`crate::to_utf16`]) and the total size of
/// everything below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSize {
    pub name: Vec<u8>,
    pub size: u64,
    /// What kind of project the folder holds, if any.
    pub badge: Option<crate::Badge>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeStatus {
    /// `C:\`
    pub root: String,
    pub state: VolumeState,
    pub records: u64,
    pub memory: u64,
    /// Why it is rebuilding or stopped, or how long loading took.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeState {
    Loading,
    /// Up to date and following changes.
    Ready,
    /// Answering from an older index while reading the volume again.
    Rebuilding,
    /// Not following changes any more (or never could): see `detail`.
    Stopped,
}

/// One search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Lower is better; comparable across volumes.
    pub rank: u64,
    pub attributes: u32,
    /// None: the disk has to be asked (see [`crate::VolumeIndex::details`]).
    pub details: Option<Details>,
    /// Full path as WTF-8 (see [`crate::to_utf16`]).
    pub path: Vec<u8>,
}

impl Item {
    /// The most bytes a message takes for it.
    pub(crate) fn wire_bytes(&self) -> usize {
        28 + self.path.len()
    }
}

/// A file's size and date, as the index has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Details {
    pub size: u64,
    /// When it was last changed, in seconds since 1970; 1 for earlier too.
    pub modified: NonZeroU32,
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Vec::new();
        match self {
            Request::Hello { version } => {
                w.push(1);
                put_u32(&mut w, *version);
            }
            Request::Status => w.push(2),
            Request::Search {
                id,
                text,
                filter,
                scope,
                limit,
            } => {
                w.push(3);
                put_u32(&mut w, *id);
                put_bytes(&mut w, text.as_bytes());
                put_filter(&mut w, filter);
                match scope {
                    None => w.push(0),
                    Some(s) => {
                        w.push(1);
                        w.push(s.drive);
                        put_u64(&mut w, s.frn);
                    }
                }
                put_u32(&mut w, *limit);
            }
            Request::Cancel { id } => {
                w.push(4);
                put_u32(&mut w, *id);
            }
            Request::Sizes { id, folder } => {
                w.push(5);
                put_u32(&mut w, *id);
                w.push(folder.drive);
                put_u64(&mut w, folder.frn);
            }
            Request::Recent { id, limit } => {
                w.push(6);
                put_u32(&mut w, *id);
                put_u32(&mut w, *limit);
            }
            Request::Map { id, folder, limit } => {
                w.push(7);
                put_u32(&mut w, *id);
                w.push(folder.drive);
                put_u64(&mut w, folder.frn);
                put_u32(&mut w, *limit);
            }
        }
        w
    }

    pub fn decode(payload: &[u8]) -> io::Result<Self> {
        let mut r = Cursor(payload);
        let request = match r.u8()? {
            1 => Request::Hello { version: r.u32()? },
            2 => Request::Status,
            3 => Request::Search {
                id: r.u32()?,
                text: r.string()?,
                filter: r.filter()?,
                scope: match r.u8()? {
                    0 => None,
                    1 => Some(r.scope()?),
                    t => return Err(bad(format!("scope tag {t}"))),
                },
                limit: r.u32()?,
            },
            4 => Request::Cancel { id: r.u32()? },
            5 => Request::Sizes {
                id: r.u32()?,
                folder: r.scope()?,
            },
            6 => Request::Recent {
                id: r.u32()?,
                limit: r.u32()?,
            },
            7 => Request::Map {
                id: r.u32()?,
                folder: r.scope()?,
                limit: r.u32()?,
            },
            t => return Err(bad(format!("request tag {t}"))),
        };
        r.end()?;
        Ok(request)
    }
}

impl Response {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Vec::new();
        match self {
            Response::Hello { version } => {
                w.push(1);
                put_u32(&mut w, *version);
            }
            Response::Status(volumes) => {
                w.push(2);
                put_u32(&mut w, volumes.len() as u32);
                for v in volumes {
                    put_bytes(&mut w, v.root.as_bytes());
                    w.push(match v.state {
                        VolumeState::Loading => 0,
                        VolumeState::Ready => 1,
                        VolumeState::Rebuilding => 2,
                        VolumeState::Stopped => 3,
                    });
                    put_u64(&mut w, v.records);
                    put_u64(&mut w, v.memory);
                    put_bytes(&mut w, v.detail.as_bytes());
                }
            }
            Response::Hits {
                id,
                total,
                done,
                items,
            } => {
                w.push(3);
                put_u32(&mut w, *id);
                put_u64(&mut w, *total);
                w.push(u8::from(*done));
                put_u32(&mut w, items.len() as u32);
                for item in items {
                    put_u64(&mut w, item.rank);
                    put_u32(&mut w, item.attributes);
                    put_details(&mut w, item.details);
                    put_bytes(&mut w, &item.path);
                }
            }
            Response::Error { id, message } => {
                w.push(4);
                put_u32(&mut w, *id);
                put_bytes(&mut w, message.as_bytes());
            }
            Response::Sizes { id, total, folders } => {
                w.push(5);
                put_u32(&mut w, *id);
                put_u64(&mut w, *total);
                put_u32(&mut w, folders.len() as u32);
                for f in folders {
                    put_bytes(&mut w, &f.name);
                    put_u64(&mut w, f.size);
                    w.push(crate::Badge::to_u8(f.badge));
                }
            }
            Response::Recent { id, items } => {
                w.push(6);
                put_u32(&mut w, *id);
                put_u32(&mut w, items.len() as u32);
                for item in items {
                    put_bytes(&mut w, &item.path);
                    put_u64(&mut w, item.time as u64);
                }
            }
            Response::Map { id, items } => {
                w.push(7);
                put_u32(&mut w, *id);
                put_u32(&mut w, items.len() as u32);
                for item in items {
                    put_u32(&mut w, item.parent);
                    w.push(u8::from(item.is_dir));
                    put_u64(&mut w, item.size);
                    put_bytes(&mut w, &item.name);
                }
            }
        }
        w
    }

    pub fn decode(payload: &[u8]) -> io::Result<Self> {
        let mut r = Cursor(payload);
        let response = match r.u8()? {
            1 => Response::Hello { version: r.u32()? },
            2 => {
                // Each volume takes at least 22 bytes: a count past that is a lie.
                let n = r.count(22)?;
                let mut volumes = Vec::with_capacity(n);
                for _ in 0..n {
                    volumes.push(VolumeStatus {
                        root: r.string()?,
                        state: match r.u8()? {
                            0 => VolumeState::Loading,
                            1 => VolumeState::Ready,
                            2 => VolumeState::Rebuilding,
                            3 => VolumeState::Stopped,
                            s => return Err(bad(format!("volume state {s}"))),
                        },
                        records: r.u64()?,
                        memory: r.u64()?,
                        detail: r.string()?,
                    });
                }
                Response::Status(volumes)
            }
            3 => {
                let id = r.u32()?;
                let total = r.u64()?;
                let done = match r.u8()? {
                    0 => false,
                    1 => true,
                    d => return Err(bad(format!("done flag {d}"))),
                };
                // Each result takes at least 20 bytes.
                let n = r.count(20)?;
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(Item {
                        rank: r.u64()?,
                        attributes: r.u32()?,
                        details: r.details()?,
                        path: r.bytes()?.to_vec(),
                    });
                }
                Response::Hits {
                    id,
                    total,
                    done,
                    items,
                }
            }
            4 => Response::Error {
                id: r.u32()?,
                message: r.string()?,
            },
            5 => {
                let id = r.u32()?;
                let total = r.u64()?;
                // Each folder takes at least 13 bytes.
                let n = r.count(13)?;
                let mut folders = Vec::with_capacity(n);
                for _ in 0..n {
                    folders.push(FolderSize {
                        name: r.bytes()?.to_vec(),
                        size: r.u64()?,
                        badge: crate::Badge::from_u8(r.u8()?),
                    });
                }
                Response::Sizes { id, total, folders }
            }
            6 => {
                let id = r.u32()?;
                // Each change takes at least 12 bytes.
                let n = r.count(12)?;
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(RecentChange {
                        path: r.bytes()?.to_vec(),
                        time: r.u64()? as i64,
                    });
                }
                Response::Recent { id, items }
            }
            7 => {
                let id = r.u32()?;
                // Each item takes at least 17 bytes.
                let n = r.count(17)?;
                let mut items = Vec::with_capacity(n);
                for at in 0..n {
                    let parent = r.u32()?;
                    if parent as usize >= at.max(1) {
                        return Err(bad(format!("item {at} in {parent}, after it")));
                    }
                    items.push(MapItem {
                        parent,
                        is_dir: r.u8()? != 0,
                        size: r.u64()?,
                        name: r.bytes()?.to_vec(),
                    });
                }
                Response::Map { id, items }
            }
            t => return Err(bad(format!("response tag {t}"))),
        };
        r.end()?;
        Ok(response)
    }
}

/// Writes one frame: length, then payload.
pub fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| bad("frame over 4 GB".into()))?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    w.write_all(&frame)
}

/// Reads one frame of at most `max` payload bytes. A longer length is an
/// error before anything is allocated for it.
pub fn read_frame(r: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > max {
        return Err(bad(format!("frame of {len} bytes, at most {max}")));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(payload)
}

fn put_u32(w: &mut Vec<u8>, v: u32) {
    w.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(w: &mut Vec<u8>, v: u64) {
    w.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(w: &mut Vec<u8>, b: &[u8]) {
    put_u32(w, b.len() as u32);
    w.extend_from_slice(b);
}

/// The date, 0 for no details; the size follows only if there are some.
fn put_details(w: &mut Vec<u8>, details: Option<Details>) {
    put_u32(w, details.map_or(0, |d| d.modified.get()));
    if let Some(d) = details {
        put_u64(w, d.size);
    }
}

/// What a filter holds: bits of its first byte.
const FOLDERS: u8 = 1;
const EXTENSIONS: u8 = 2;
const SIZE: u8 = 4;
const MODIFIED: u8 = 8;

fn put_filter(w: &mut Vec<u8>, f: &Filter) {
    let bit = |on: bool, bit| if on { bit } else { 0 };
    let extensions = match &f.files {
        Files::All => None,
        Files::Extensions(list) => Some(list),
    };
    w.push(
        bit(f.folders, FOLDERS)
            | bit(extensions.is_some(), EXTENSIONS)
            | bit(f.size.is_some(), SIZE)
            | bit(f.modified.is_some(), MODIFIED),
    );
    if let Some(list) = extensions {
        put_u32(w, list.len() as u32);
        for e in list {
            put_bytes(w, e.as_bytes());
        }
    }
    if let Some((min, max)) = f.size {
        put_u64(w, min);
        put_u64(w, max);
    }
    if let Some((from, until)) = f.modified {
        put_u64(w, from as u64);
        put_u64(w, until as u64);
    }
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Reads fields off the front of a payload, checking every length.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(bad(format!("{n} bytes wanted, {} left", self.0.len())));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    /// A drive letter and a file reference number.
    fn scope(&mut self) -> io::Result<Scope> {
        let drive = self.u8()?;
        if !drive.is_ascii_alphabetic() {
            return Err(bad(format!("drive letter {drive}")));
        }
        Ok(Scope {
            drive,
            frn: self.u64()?,
        })
    }

    fn details(&mut self) -> io::Result<Option<Details>> {
        let Some(modified) = NonZeroU32::new(self.u32()?) else {
            return Ok(None);
        };
        let size = self.u64()?;
        Ok(Some(Details { size, modified }))
    }

    fn filter(&mut self) -> io::Result<Filter> {
        let holds = self.u8()?;
        if holds & !(FOLDERS | EXTENSIONS | SIZE | MODIFIED) != 0 {
            return Err(bad(format!("filter bits {holds:#x}")));
        }
        let files = if holds & EXTENSIONS != 0 {
            let mut list = (0..self.count(4)?)
                .map(|_| self.string())
                .collect::<io::Result<Vec<_>>>()?;
            // Matching looks them up as sorted.
            list.sort_unstable();
            Files::Extensions(list)
        } else {
            Files::All
        };
        let size = match holds & SIZE {
            0 => None,
            _ => Some((self.u64()?, self.u64()?)),
        };
        let modified = match holds & MODIFIED {
            0 => None,
            _ => Some((self.u64()? as i64, self.u64()? as i64)),
        };
        Ok(Filter {
            folders: holds & FOLDERS != 0,
            files,
            size,
            modified,
        })
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> io::Result<u64> {
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(a))
    }

    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    fn string(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| bad("text is not UTF-8".into()))
    }

    /// A list length, refused if its items (at least `min` bytes each) could
    /// not fit in what is left: no allocation is ever sized by a lie.
    fn count(&mut self, min: usize) -> io::Result<usize> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min) > self.0.len() {
            return Err(bad(format!("{n} items in {} bytes", self.0.len())));
        }
        Ok(n)
    }

    fn end(&self) -> io::Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(bad(format!("{} bytes left over", self.0.len())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests() -> Vec<Request> {
        vec![
            Request::Hello { version: 7 },
            Request::Status,
            Request::Search {
                id: 3,
                text: "report *.pdf".into(),
                filter: Filter::default(),
                scope: None,
                limit: 10_000,
            },
            Request::Search {
                id: 4,
                text: "Ünïcode".into(),
                filter: Filter {
                    folders: false,
                    files: Files::Extensions(vec!["jpg".into(), "tar.gz".into()]),
                    size: Some((1, u64::MAX)),
                    modified: Some((i64::MIN, 1_797_897_600)),
                },
                scope: Some(Scope {
                    drive: b'C',
                    frn: 0x0005_0000_0000_1234,
                }),
                limit: 5,
            },
            Request::Cancel { id: 4 },
            Request::Sizes {
                id: 5,
                folder: Scope {
                    drive: b'e',
                    frn: 7 << 48 | 99,
                },
            },
            Request::Recent { id: 6, limit: 8 },
            Request::Map {
                id: 7,
                folder: Scope {
                    drive: b'C',
                    frn: 5,
                },
                limit: 6_000,
            },
        ]
    }

    fn details(size: u64, modified: u32) -> Option<Details> {
        let modified = NonZeroU32::new(modified)?;
        Some(Details { size, modified })
    }

    fn responses() -> Vec<Response> {
        vec![
            Response::Hello { version: 1 },
            Response::Status(vec![
                VolumeStatus {
                    root: r"C:\".into(),
                    state: VolumeState::Ready,
                    records: 2_367_264,
                    memory: 133_500_000,
                    detail: "loaded in 98 ms".into(),
                },
                VolumeStatus {
                    root: r"E:\".into(),
                    state: VolumeState::Stopped,
                    records: 0,
                    memory: 0,
                    detail: "the change journal is off".into(),
                },
            ]),
            Response::Hits {
                id: 3,
                total: 12_089,
                done: true,
                items: [None, details(0, 1), details(u64::MAX, u32::MAX)]
                    .map(|details| Item {
                        rank: 1 << 62,
                        attributes: 0x20,
                        details,
                        path: br"C:\Users\a\report.pdf".to_vec(),
                    })
                    .into(),
            },
            Response::Error {
                id: 9,
                message: "not in the index".into(),
            },
            Response::Sizes {
                id: 5,
                total: 434_000_000_000,
                folders: vec![
                    FolderSize {
                        name: b"Users".to_vec(),
                        size: 227_000_000_000,
                        badge: None,
                    },
                    FolderSize {
                        name: "Ünï".as_bytes().to_vec(),
                        size: 0,
                        badge: Some(crate::Badge::Rojo),
                    },
                ],
            },
            Response::Sizes {
                id: 6,
                total: 0,
                folders: Vec::new(),
            },
            Response::Recent {
                id: 7,
                items: vec![
                    RecentChange {
                        path: br"C:\Users\a\report.pdf".to_vec(),
                        time: 134_000_000_000_000_000,
                    },
                    RecentChange {
                        path: "E:\\Ünï.txt".as_bytes().to_vec(),
                        time: -1,
                    },
                ],
            },
            Response::Recent {
                id: 8,
                items: Vec::new(),
            },
            Response::Map {
                id: 9,
                items: vec![
                    MapItem {
                        parent: 0,
                        is_dir: true,
                        size: u64::MAX,
                        name: Vec::new(),
                    },
                    MapItem {
                        parent: 0,
                        is_dir: false,
                        size: 5,
                        name: "Ünï.mkv".as_bytes().to_vec(),
                    },
                ],
            },
        ]
    }

    #[test]
    fn a_result_takes_as_many_bytes_as_batches_count() {
        let bytes = |details| {
            let item = Item {
                rank: 1,
                attributes: 2,
                details,
                path: b"/a".to_vec(),
            };
            let most = item.wire_bytes();
            let hits = |items| Response::Hits {
                id: 1,
                total: 1,
                done: true,
                items,
            };
            let taken = hits(vec![item]).encode().len() - hits(Vec::new()).encode().len();
            (taken, most)
        };
        assert_eq!(bytes(details(0, 1)), (30, 30));
        assert_eq!(bytes(None), (22, 30));
    }

    /// An item's folder must come before it: whoever draws the map relies on
    /// that.
    #[test]
    fn a_map_item_after_itself_is_refused() {
        let item = |parent| MapItem {
            parent,
            is_dir: true,
            size: 1,
            name: Vec::new(),
        };
        let decode = |items| Response::decode(&Response::Map { id: 1, items }.encode());
        assert!(decode(vec![item(0), item(0), item(1)]).is_ok());
        assert!(decode(vec![item(0), item(1)]).is_err());
        assert!(decode(vec![item(7)]).is_err());
    }

    #[test]
    fn every_message_round_trips_through_a_frame() {
        for req in requests() {
            let mut wire = Vec::new();
            write_frame(&mut wire, &req.encode()).unwrap();
            let payload = read_frame(&mut wire.as_slice(), MAX_REQUEST).unwrap();
            assert_eq!(Request::decode(&payload).unwrap(), req);
        }
        for resp in responses() {
            let mut wire = Vec::new();
            write_frame(&mut wire, &resp.encode()).unwrap();
            let payload = read_frame(&mut wire.as_slice(), MAX_RESPONSE).unwrap();
            assert_eq!(Response::decode(&payload).unwrap(), resp);
        }
    }

    #[test]
    fn oversized_frames_are_refused_before_allocating() {
        let mut wire = (MAX_REQUEST as u32 + 1).to_le_bytes().to_vec();
        wire.extend([0; 16]);
        let err = read_frame(&mut wire.as_slice(), MAX_REQUEST).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let huge = u32::MAX.to_le_bytes();
        assert!(read_frame(&mut huge.as_slice(), MAX_RESPONSE).is_err());
        // A frame cut short.
        let mut cut = 10u32.to_le_bytes().to_vec();
        cut.extend([1, 2, 3]);
        assert!(read_frame(&mut cut.as_slice(), MAX_REQUEST).is_err());
    }

    #[test]
    fn every_truncation_and_trailing_byte_is_an_error() {
        for req in requests() {
            let p = req.encode();
            for cut in 0..p.len() {
                assert!(Request::decode(&p[..cut]).is_err(), "{req:?} cut at {cut}");
            }
            let mut extra = p.clone();
            extra.push(0);
            assert!(Request::decode(&extra).is_err());
        }
        for resp in responses() {
            let p = resp.encode();
            for cut in 0..p.len() {
                assert!(
                    Response::decode(&p[..cut]).is_err(),
                    "{resp:?} cut at {cut}"
                );
            }
        }
    }

    #[test]
    fn garbage_never_panics() {
        // Every one- and two-byte payload, and bit flips of real messages.
        for a in 0..=255u8 {
            let _ = Request::decode(&[a]);
            let _ = Response::decode(&[a]);
            for b in 0..=255u8 {
                let _ = Request::decode(&[a, b]);
                let _ = Response::decode(&[a, b]);
            }
        }
        for req in requests() {
            let p = req.encode();
            for i in 0..p.len() {
                for bit in 0..8 {
                    let mut bad = p.clone();
                    bad[i] ^= 1 << bit;
                    let _ = Request::decode(&bad);
                }
            }
        }
        for resp in responses() {
            let p = resp.encode();
            for i in 0..p.len() {
                for bit in 0..8 {
                    let mut bad = p.clone();
                    bad[i] ^= 1 << bit;
                    let _ = Response::decode(&bad);
                }
            }
        }
    }

    #[test]
    fn lying_counts_and_bad_fields_are_refused() {
        // A Hits response claiming a billion items in a few bytes.
        let mut p = vec![3];
        p.extend(1u32.to_le_bytes());
        p.extend(0u64.to_le_bytes());
        p.push(1);
        p.extend(1_000_000_000u32.to_le_bytes());
        assert!(Response::decode(&p).is_err());
        // Search text that is not UTF-8.
        let mut p = vec![3];
        p.extend(1u32.to_le_bytes());
        p.extend(2u32.to_le_bytes());
        p.extend([0xFF, 0xFE]);
        p.push(1);
        p.push(0);
        p.extend(10u32.to_le_bytes());
        assert!(Request::decode(&p).is_err());
        // A filter with a bit no version has, and one with a billion
        // extensions.
        let search = |filter: &[u8]| {
            let mut p = vec![3];
            p.extend(1u32.to_le_bytes());
            p.extend(0u32.to_le_bytes());
            p.extend(filter);
            p.push(0);
            p.extend(10u32.to_le_bytes());
            Request::decode(&p)
        };
        assert!(search(&[1]).is_ok());
        assert!(search(&[0x11]).is_err());
        assert!(search(&[2, 0, 0, 0, 0]).is_ok());
        assert!(search(&[2, 0x00, 0xCA, 0x9A, 0x3B]).is_err());
        // A scope with a drive that is not a letter.
        let req = Request::Search {
            id: 1,
            text: "x".into(),
            filter: Filter::default(),
            scope: Some(Scope {
                drive: b'C',
                frn: 1,
            }),
            limit: 1,
        };
        let mut p = req.encode();
        let at = p.len() - 4 - 8 - 1;
        p[at] = b'1';
        assert!(Request::decode(&p).is_err());
    }
}
