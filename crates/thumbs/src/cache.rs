//! The thumbnail disk cache: one append-only pack file per size, plus an index.
//!
//! Not a folder of small files: thousands of tiny files are slow to open on
//! NTFS, and antivirus scans each one.
//!
//! - **Pack** (`thumbs-256.pack`): records of a 36-byte header (magic, key,
//!   size, format, length, CRC-32 of the payload) and the payload (BC7
//!   blocks, or RGBA where there is no encoder or the GPU takes no BC7:
//!   [`Cache::rgba_only`]). Only ever appended to, except by compaction.
//! - **Index** (`thumbs-256.index`): key → place in the pack, and when each
//!   thumbnail was last used. Fixed-size records, so no serializer. Saved on
//!   drop, every [`SAVE_EVERY`] writes, and after compaction; written to a
//!   temporary file and renamed. It is only a speed-up: a missing or damaged
//!   index is rebuilt from the pack's headers, and records appended after it
//!   was saved (a crash) are picked up the same way.
//! - **Damage**: a pack record with a bad header or checksum ends the pack;
//!   it is cut off there. A payload that fails its checksum when read is a
//!   miss, and is forgotten.
//! - **Size**: past its share of the budget, a pack is compacted on a
//!   background thread: the most recently used thumbnails are copied to a new
//!   file until it is three quarters full, and the rest are dropped. The copy
//!   runs without a lock; only records appended meanwhile are copied under
//!   the pack's. The same is done once more than half of a pack is records
//!   replaced by newer ones (RGBA by BC7: [`Cache::encode_again`]).
//! - **Two windows**: one process writes, the first to lock `thumbs.lock`;
//!   it alone appends, compacts and saves the index. The others read what was
//!   there when they opened it, and store nothing. When the one that writes
//!   has ended, the next one with something to store takes over
//!   ([`Cache::writes`]).
//!
//! Opening reads the index from disk: do it on a worker, not the UI thread.
//! [`Cache::contains`] never touches the disk, nor waits for a thread that
//! does: the pack and what is known of it in memory have a lock each.

use crate::{bc7, Image, Pixels, Request, Thumb};
use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::SystemTime;

/// The sizes kept (longest side). Others (the preview pane's) are not cached.
pub const SIZES: [u32; 3] = [32, 96, 256];
/// Each size's share of the budget, in twentieths: details rows (32), large
/// icons (96), extra large and the preview (256).
const SHARES: [u64; 3] = [1, 4, 15];
/// The default budget for all packs together.
pub const DEFAULT_BYTES: u64 = 1 << 30;
/// The index is saved after this many new thumbnails.
pub const SAVE_EVERY: u32 = 1024;

const PACK_MAGIC: [u8; 4] = *b"CBT1";
const INDEX_MAGIC: [u8; 4] = *b"CBTI";
const INDEX_VERSION: u32 = 1;
const HEADER: usize = 36;
const INDEX_HEADER: usize = 32;
const INDEX_RECORD: usize = 44;
/// Less than this many bytes of replaced records are not worth a compaction.
const MIN_DEAD: u64 = 16 << 20;
/// No thumbnail payload is larger (256 x 256 RGBA is 256 KB).
const MAX_PAYLOAD: u32 = 1 << 20;

/// Which cached thumbnail: a hash of the file's path (case-folded), size and
/// modified time, for one of [`SIZES`]. A file that changed has a new key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    pub edge: u32,
    pub hash: u128,
}

impl Key {
    /// The key for `request`, or `None` when its size is not cached, or the
    /// file has no modified time: a changed one could not be told apart.
    pub fn of(request: &Request) -> Option<Self> {
        if !SIZES.contains(&request.edge) {
            return None;
        }
        let modified = request.modified?;
        let mut h = Fnv::new();
        hash_path(&mut h, &request.path);
        h.bytes(&[0xff]);
        h.bytes(&request.size.to_le_bytes());
        let nanos = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        h.bytes(&nanos.to_le_bytes());
        h.bytes(&request.edge.to_le_bytes());
        Some(Self {
            edge: request.edge,
            hash: h.0,
        })
    }
}

/// FNV-1a, 128 bits: a defined hash, so keys stay the same across builds.
struct Fnv(u128);

impl Fnv {
    fn new() -> Self {
        Self(0x6c62_272e_07bb_0142_62b8_2175_6295_c58d)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        const PRIME: u128 = (1 << 88) + (1 << 8) + 0x3b;
        for &b in bytes {
            self.0 ^= b as u128;
            self.0 = self.0.wrapping_mul(PRIME);
        }
    }
}

/// Windows paths ignore case: `C:\Photos\A.jpg` and `c:\photos\a.JPG` are
/// one file, so they hash the same.
#[cfg(windows)]
fn hash_path(h: &mut Fnv, path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    for c in char::decode_utf16(path.as_os_str().encode_wide()) {
        match c {
            Ok(c) => {
                for l in c.to_lowercase() {
                    h.bytes(&(l as u32).to_le_bytes());
                }
            }
            Err(e) => h.bytes(&(e.unpaired_surrogate() as u32).to_le_bytes()),
        }
    }
}

#[cfg(not(windows))]
fn hash_path(h: &mut Fnv, path: &Path) {
    h.bytes(path.as_os_str().as_encoded_bytes());
}

/// CRC-32 (IEEE), for pack payloads and the index.
fn crc32(bytes: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        t
    });
    !bytes.iter().fold(!0u32, |c, &b| {
        table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8)
    })
}

#[cfg(windows)]
fn read_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset)? {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            n => {
                buf = &buf[n..];
                offset += n as u64;
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

/// Where one thumbnail is in its pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    /// Start of the record (its header).
    offset: u64,
    len: u32,
    width: u16,
    height: u16,
    format: u8,
    /// Use counter value when last read or written: higher is more recent.
    used: u64,
}

impl Slot {
    fn record_len(&self) -> u64 {
        HEADER as u64 + self.len as u64
    }
}

const FORMAT_RGBA: u8 = 0;
const FORMAT_BC7: u8 = 1;

/// A record header, as written in the pack.
struct Header {
    hash: u128,
    width: u16,
    height: u16,
    format: u8,
    len: u32,
    crc: u32,
}

impl Header {
    fn to_bytes(&self) -> [u8; HEADER] {
        let mut b = [0u8; HEADER];
        b[0..4].copy_from_slice(&PACK_MAGIC);
        b[4..20].copy_from_slice(&self.hash.to_le_bytes());
        b[20..22].copy_from_slice(&self.width.to_le_bytes());
        b[22..24].copy_from_slice(&self.height.to_le_bytes());
        b[24] = self.format;
        b[28..32].copy_from_slice(&self.len.to_le_bytes());
        b[32..36].copy_from_slice(&self.crc.to_le_bytes());
        b
    }

    /// `None` for anything that is not a plausible record header.
    fn parse(b: &[u8; HEADER]) -> Option<Self> {
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let h = Self {
            hash: u128::from_le_bytes(b[4..20].try_into().ok()?),
            width: u16_at(20),
            height: u16_at(22),
            format: b[24],
            len: u32_at(28),
            crc: u32_at(32),
        };
        let ok = b[0..4] == PACK_MAGIC
            && h.width > 0
            && h.height > 0
            && h.format <= FORMAT_BC7
            && h.len > 0
            && h.len <= MAX_PAYLOAD
            && h.len as usize == payload_len(h.format, h.width as u32, h.height as u32);
        ok.then_some(h)
    }
}

fn payload_len(format: u8, width: u32, height: u32) -> usize {
    if format == FORMAT_BC7 {
        crate::bc7::blocks_len(width, height)
    } else {
        width as usize * height as usize * 4
    }
}

/// What is known of a pack in memory.
struct Inner {
    entries: HashMap<u128, Slot>,
    /// End of the pack: where the next record goes.
    len: u64,
    /// Bytes of it that are records replaced by newer ones.
    dead: u64,
    /// Use counter, saved with the index.
    tick: u64,
    /// New records since the index was saved.
    unsaved: u32,
    /// Compact once the pack is past this (raised after a failed attempt).
    compact_at: u64,
}

/// How much of a pack of `len` bytes is not in `entries`.
fn dead(entries: &HashMap<u128, Slot>, len: u64) -> u64 {
    len.saturating_sub(entries.values().map(Slot::record_len).sum())
}

/// One size's pack and index.
struct Pack {
    edge: u32,
    pack: PathBuf,
    index: PathBuf,
    cap: u64,
    /// The pack, open. Held while it is read, or written or replaced, so
    /// that what [`Inner`] says of it stays true meanwhile. Taken before
    /// `inner`.
    file: RwLock<File>,
    /// Never held while the disk is read or written: the UI thread takes it.
    inner: Mutex<Inner>,
    /// Held across taking an index snapshot and writing it, so snapshots
    /// reach the disk in the order they were taken. Taken before `inner`,
    /// never with `file` held.
    saving: Mutex<()>,
    compacting: AtomicBool,
}

impl Pack {
    /// `writes`: this process is the one that writes the cache.
    fn open(dir: &Path, edge: u32, cap: u64, writes: bool) -> io::Result<Self> {
        let pack = dir.join(format!("thumbs-{edge}.pack"));
        let index = dir.join(format!("thumbs-{edge}.index"));
        let (file, inner) = Self::read(&pack, &index, cap, writes)?;
        Ok(Self {
            edge,
            pack,
            index,
            cap,
            file: RwLock::new(file),
            inner: Mutex::new(inner),
            saving: Mutex::new(()),
            compacting: AtomicBool::new(false),
        })
    }

    /// Reads it again: this process writes it from now on, and another one
    /// did until now.
    fn take_over(&self) -> io::Result<()> {
        let (new, inner) = Self::read(&self.pack, &self.index, self.cap, true)?;
        let mut file = self.file.write().unwrap_or_else(PoisonError::into_inner);
        *file = new;
        let old = std::mem::replace(&mut *self.lock(), inner);
        drop(file);
        drop(old);
        Ok(())
    }

    /// The pack file, and what is in it.
    fn read(pack: &Path, index: &Path, cap: u64, writes: bool) -> io::Result<(File, Inner)> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(pack)?;
        let len = file.metadata()?.len();
        let (mut entries, saved_len, tick) = match load_index(index) {
            Some((entries, saved_len, tick)) if saved_len <= len => (entries, saved_len, tick),
            _ => (HashMap::new(), 0, 0),
        };
        let mut tick = tick;
        // Records the index does not know (it is missing, or older than a crash).
        let end = scan(&file, saved_len, len, &mut entries, &mut tick)?;
        // The bytes after that may be a record another window is writing.
        if end < len && writes {
            file.set_len(end)?;
        }
        let unsaved = if end != saved_len { 1 } else { 0 };
        let inner = Inner {
            dead: dead(&entries, end),
            entries,
            len: end,
            tick,
            unsaved,
            compact_at: cap,
        };
        Ok((file, inner))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What is in the pack, copied to be worked on without the lock.
    fn entries(inner: &Inner) -> Vec<(u128, Slot)> {
        inner.entries.iter().map(|(&h, &s)| (h, s)).collect()
    }

    fn get(&self, hash: u128) -> Option<Thumb> {
        let file = self.file.read().unwrap_or_else(PoisonError::into_inner);
        let slot = *self.lock().entries.get(&hash)?;
        let mut payload = vec![0u8; slot.len as usize];
        let mut header = [0u8; HEADER];
        let read = read_at(&file, &mut header, slot.offset)
            .and_then(|()| read_at(&file, &mut payload, slot.offset + HEADER as u64));
        let good = read.is_ok()
            && Header::parse(&header).is_some_and(|h| h.hash == hash && h.crc == crc32(&payload));
        let mut inner = self.lock();
        if !good {
            inner.entries.remove(&hash);
            inner.unsaved += 1;
            return None;
        }
        inner.tick += 1;
        let tick = inner.tick;
        if let Some(s) = inner.entries.get_mut(&hash) {
            s.used = tick;
        }
        let pixels = if slot.format == FORMAT_BC7 {
            Pixels::Bc7(payload)
        } else {
            Pixels::Rgba(payload)
        };
        Some(Thumb {
            width: slot.width as u32,
            height: slot.height as u32,
            pixels,
        })
    }

    /// Appends `thumb`; returns whether the pack is now due for compaction.
    fn put(&self, hash: u128, thumb: &Thumb) -> io::Result<bool> {
        let (format, payload) = match &thumb.pixels {
            Pixels::Rgba(p) => (FORMAT_RGBA, p),
            Pixels::Bc7(p) => (FORMAT_BC7, p),
        };
        let (width, height) = (
            u16::try_from(thumb.width).map_err(io::Error::other)?,
            u16::try_from(thumb.height).map_err(io::Error::other)?,
        );
        if payload.len() != payload_len(format, thumb.width, thumb.height)
            || width == 0
            || height == 0
        {
            return Err(io::Error::other(
                "thumbnail payload does not match its size",
            ));
        }
        let header = Header {
            hash,
            width,
            height,
            format,
            len: payload.len() as u32,
            crc: crc32(payload),
        };
        let mut record = Vec::with_capacity(HEADER + payload.len());
        record.extend_from_slice(&header.to_bytes());
        record.extend_from_slice(payload);
        let file = self.file.write().unwrap_or_else(PoisonError::into_inner);
        let offset = self.lock().len;
        write_at(&file, &record, offset)?;
        let mut inner = self.lock();
        inner.len += record.len() as u64;
        inner.tick += 1;
        let used = inner.tick;
        let old = inner.entries.insert(
            hash,
            Slot {
                offset,
                len: header.len,
                width,
                height,
                format,
                used,
            },
        );
        inner.dead += old.map_or(0, |s| s.record_len());
        inner.unsaved += 1;
        let save = inner.unsaved >= SAVE_EVERY;
        let due = inner.len > inner.compact_at || inner.dead > MIN_DEAD.max(inner.len / 2);
        drop(inner);
        drop(file);
        if save {
            self.save()?;
        }
        Ok(due)
    }

    /// Writes the index if anything changed since the last save.
    fn save(&self) -> io::Result<()> {
        let _order = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        let mut inner = self.lock();
        if inner.unsaved == 0 {
            return Ok(());
        }
        let (entries, len, tick) = (Self::entries(&inner), inner.len, inner.tick);
        inner.unsaved = 0;
        drop(inner);
        write_file(&self.index, &index_bytes(&entries, len, tick))
    }

    /// Starts compaction on a background thread, unless one is running.
    fn compact_later(self: &Arc<Self>) {
        if self.compacting.swap(true, Ordering::AcqRel) {
            return;
        }
        let pack = Arc::clone(self);
        let started = std::thread::Builder::new()
            .name(format!("thumbs-compact-{}", self.edge))
            .spawn(move || {
                let _ = pack.compact();
                pack.compacting.store(false, Ordering::Release);
            });
        if started.is_err() {
            self.compacting.store(false, Ordering::Release);
        }
    }

    /// Keeps the most recently used thumbnails, up to three quarters of the
    /// cap, in a new pack file that replaces the old one.
    fn compact(&self) -> io::Result<()> {
        let target = self.cap / 4 * 3;
        let try_later = || {
            let mut inner = self.lock();
            inner.compact_at = inner.len + self.cap / 8;
            inner.dead = 0;
        };
        // 1. What to keep, and where the pack ended.
        let (keep, snapshot_end) = {
            let inner = self.lock();
            let (mut all, end) = (Self::entries(&inner), inner.len);
            drop(inner);
            all.sort_by_key(|(_, s)| std::cmp::Reverse(s.used));
            let mut total = 0u64;
            let keep: Vec<(u128, Slot)> = all
                .into_iter()
                .take_while(|(_, s)| {
                    total += s.record_len();
                    total <= target
                })
                .collect();
            (keep, end)
        };
        // 2. Without a lock: copy them to a new file, oldest offset first.
        let mut tmp = self.pack.as_os_str().to_owned();
        tmp.push(".compact");
        let tmp = PathBuf::from(tmp);
        let copied = (|| {
            let source = File::open(&self.pack)?;
            let mut out = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
            let mut sorted = keep;
            sorted.sort_by_key(|(_, s)| s.offset);
            let mut moved = HashMap::with_capacity(sorted.len());
            let mut at = 0u64;
            let mut buf = Vec::new();
            for (hash, slot) in sorted {
                buf.resize(slot.record_len() as usize, 0);
                read_at(&source, &mut buf, slot.offset)?;
                out.write_all(&buf)?;
                moved.insert(hash, Slot { offset: at, ..slot });
                at += slot.record_len();
            }
            out.flush()?;
            let file = out.into_inner().map_err(|e| e.into_error())?;
            file.sync_all()?;
            Ok::<_, io::Error>((moved, at))
        })();
        let (mut moved, mut at) = match copied {
            Ok(x) => x,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                try_later();
                return Err(e);
            }
        };
        // 3. With the pack locked: records written meanwhile, then the swap.
        // Nothing changes `inner` meanwhile: that is done with the pack held.
        let mut file = self.file.write().unwrap_or_else(PoisonError::into_inner);
        let (entries, end, tick) = {
            let inner = self.lock();
            (inner.entries.clone(), inner.len, inner.tick)
        };
        let tail = (|| {
            let new = OpenOptions::new().read(true).write(true).open(&tmp)?;
            let mut offset = snapshot_end;
            let mut buf = Vec::new();
            while offset < end {
                let mut header = [0u8; HEADER];
                read_at(&file, &mut header, offset)?;
                let h = Header::parse(&header).ok_or_else(|| io::Error::other("bad record"))?;
                buf.resize(HEADER + h.len as usize, 0);
                read_at(&file, &mut buf, offset)?;
                write_at(&new, &buf, at)?;
                let used = entries.get(&h.hash).map_or(tick, |s| s.used);
                moved.insert(
                    h.hash,
                    Slot {
                        offset: at,
                        len: h.len,
                        width: h.width,
                        height: h.height,
                        format: h.format,
                        used,
                    },
                );
                at += buf.len() as u64;
                offset += buf.len() as u64;
            }
            new.sync_all()?;
            Ok::<_, io::Error>(new)
        })();
        let new = match tail {
            Ok(new) => new,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                try_later();
                return Err(e);
            }
        };
        // Keep the latest use counts for what was kept, and forget what a
        // failed read dropped meanwhile.
        moved.retain(|hash, slot| match entries.get(hash) {
            Some(s) => {
                slot.used = slot.used.max(s.used);
                true
            }
            None => false,
        });
        // Close the old pack before replacing it; the new handle follows its
        // file through the rename.
        drop(std::mem::replace(&mut *file, new));
        if let Err(e) = std::fs::rename(&tmp, &self.pack) {
            // Back to the old pack, as if nothing happened.
            if let Ok(old) = OpenOptions::new().read(true).write(true).open(&self.pack) {
                *file = old;
                let _ = std::fs::remove_file(&tmp);
                try_later();
                return Err(e);
            }
            // The old pack cannot be opened either: carry on with the new one
            // under its temporary name for this session.
        }
        let mut inner = self.lock();
        let old = std::mem::replace(&mut inner.entries, moved);
        inner.len = at;
        inner.dead = dead(&inner.entries, at);
        inner.compact_at = self.cap;
        inner.unsaved += 1;
        drop(inner);
        drop(file);
        drop(old);
        self.save()
    }
}

/// Reads records from `from` to `to`, adding them to `entries`. Returns where
/// the good records end: at the first bad one, or `to`.
fn scan(
    file: &File,
    from: u64,
    to: u64,
    entries: &mut HashMap<u128, Slot>,
    tick: &mut u64,
) -> io::Result<u64> {
    let mut offset = from;
    let mut payload = Vec::new();
    while offset + HEADER as u64 <= to {
        let mut header = [0u8; HEADER];
        read_at(file, &mut header, offset)?;
        let Some(h) = Header::parse(&header) else {
            break;
        };
        let end = offset + HEADER as u64 + h.len as u64;
        if end > to {
            break;
        }
        payload.resize(h.len as usize, 0);
        read_at(file, &mut payload, offset + HEADER as u64)?;
        if crc32(&payload) != h.crc {
            break;
        }
        *tick += 1;
        entries.insert(
            h.hash,
            Slot {
                offset,
                len: h.len,
                width: h.width,
                height: h.height,
                format: h.format,
                used: *tick,
            },
        );
        offset = end;
    }
    Ok(offset)
}

fn index_bytes(entries: &[(u128, Slot)], len: u64, tick: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(INDEX_HEADER + entries.len() * INDEX_RECORD + 4);
    b.extend_from_slice(&INDEX_MAGIC);
    b.extend_from_slice(&INDEX_VERSION.to_le_bytes());
    b.extend_from_slice(&len.to_le_bytes());
    b.extend_from_slice(&tick.to_le_bytes());
    b.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for (hash, s) in entries {
        b.extend_from_slice(&hash.to_le_bytes());
        b.extend_from_slice(&s.offset.to_le_bytes());
        b.extend_from_slice(&s.len.to_le_bytes());
        b.extend_from_slice(&s.width.to_le_bytes());
        b.extend_from_slice(&s.height.to_le_bytes());
        b.extend_from_slice(&[s.format, 0, 0, 0]);
        b.extend_from_slice(&s.used.to_le_bytes());
    }
    let crc = crc32(&b);
    b.extend_from_slice(&crc.to_le_bytes());
    b
}

/// The index: entries, the pack length it covers, and the use counter.
/// `None` when missing or damaged in any way.
fn load_index(path: &Path) -> Option<(HashMap<u128, Slot>, u64, u64)> {
    let mut b = Vec::new();
    File::open(path).ok()?.read_to_end(&mut b).ok()?;
    if b.len() < INDEX_HEADER + 4 {
        return None;
    }
    let (body, crc) = b.split_at(b.len() - 4);
    if crc32(body) != u32::from_le_bytes(crc.try_into().ok()?) || body[0..4] != INDEX_MAGIC {
        return None;
    }
    let u64_at = |i: usize| {
        body.get(i..i + 8)
            .map(|s| u64::from_le_bytes(s.try_into().unwrap_or_default()))
    };
    if u32::from_le_bytes(body[4..8].try_into().ok()?) != INDEX_VERSION {
        return None;
    }
    let (len, tick, count) = (u64_at(8)?, u64_at(16)?, u64_at(24)? as usize);
    if body.len() != INDEX_HEADER + count.checked_mul(INDEX_RECORD)? {
        return None;
    }
    let mut entries = HashMap::with_capacity(count);
    for r in body[INDEX_HEADER..].as_chunks::<INDEX_RECORD>().0 {
        let hash = u128::from_le_bytes(r[0..16].try_into().ok()?);
        let slot = Slot {
            offset: u64::from_le_bytes(r[16..24].try_into().ok()?),
            len: u32::from_le_bytes(r[24..28].try_into().ok()?),
            width: u16::from_le_bytes(r[28..30].try_into().ok()?),
            height: u16::from_le_bytes(r[30..32].try_into().ok()?),
            format: r[32],
            used: u64::from_le_bytes(r[36..44].try_into().ok()?),
        };
        if slot.offset + slot.record_len() > len {
            return None;
        }
        entries.insert(hash, slot);
    }
    Some((entries, len, tick))
}

/// Writes `bytes` to a temporary file and renames it over `path`, so a crash
/// never leaves half a file.
fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// The cache: a pack per size in [`SIZES`].
pub struct Cache {
    packs: Vec<Arc<Pack>>,
    /// Locked while this process writes the cache; the system lets go of it
    /// however the process ends.
    lock: File,
    /// Whether it is. Never held by [`Cache::contains`].
    writes: Mutex<bool>,
    /// See [`Cache::rgba_only`].
    rgba: bool,
}

/// Locks `lock` unless another process has. Where files cannot be locked,
/// this one writes too: what two then do to each other's records shows as
/// damage, never as a wrong picture.
fn try_lock(lock: &File) -> bool {
    !matches!(lock.try_lock(), Err(TryLockError::WouldBlock))
}

impl Cache {
    /// Opens (or creates) the cache in `dir`, with `max_bytes` for all packs,
    /// shared as [`SHARES`] says.
    pub fn open(dir: &Path, max_bytes: u64) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("thumbs.lock"))?;
        let writes = try_lock(&lock);
        let packs = SIZES
            .iter()
            .zip(SHARES)
            .map(|(&edge, share)| {
                Pack::open(dir, edge, max_bytes * share / 20, writes).map(Arc::new)
            })
            .collect::<io::Result<_>>()?;
        Ok(Self {
            packs,
            lock,
            writes: Mutex::new(writes),
            rgba: false,
        })
    }

    /// Takes and gives RGBA only, if `yes`: for a GPU without BC7 textures,
    /// where encoding would cost time and quality for nothing. What an
    /// earlier session stored as BC7 is decoded by [`Cache::get`].
    pub fn rgba_only(mut self, yes: bool) -> Self {
        self.rgba = yes;
        self
    }

    /// Whether this cache keeps BC7.
    pub(crate) fn keeps_bc7(&self) -> bool {
        bc7::ENCODES && !self.rgba
    }

    /// `image` as this cache keeps it.
    pub(crate) fn encoded(&self, image: Image) -> Thumb {
        match self.keeps_bc7().then(|| bc7::encode(&image)).flatten() {
            Some(blocks) => Thumb {
                width: image.width,
                height: image.height,
                pixels: Pixels::Bc7(blocks),
            },
            None => image.into(),
        }
    }

    /// Stores the RGBA thumbnail at `key` again as BC7, if it still is RGBA.
    pub(crate) fn encode_again(&self, key: &Key) -> io::Result<()> {
        match self.get(key) {
            Some(Thumb {
                width,
                height,
                pixels: Pixels::Rgba(rgba),
            }) if self.keeps_bc7() => {
                let image = Image {
                    width,
                    height,
                    rgba,
                };
                self.put(key, &self.encoded(image))
            }
            _ => Ok(()),
        }
    }

    /// Whether this process writes the cache, taking over if the one that did
    /// has ended: then first reads what that one added. Reads the disk.
    pub(crate) fn writes(&self) -> bool {
        let mut writes = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        if !*writes && try_lock(&self.lock) {
            *writes = self.packs.iter().all(|p| p.take_over().is_ok());
            if !*writes {
                let _ = self.lock.unlock();
            }
        }
        *writes
    }

    /// `%LOCALAPPDATA%\Crowbar Explorer\thumbs` on Windows; elsewhere the
    /// user's cache folder.
    pub fn default_dir() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let base = std::env::var_os("LOCALAPPDATA")?;
            Some(PathBuf::from(base).join("Crowbar Explorer").join("thumbs"))
        }
        // `$XDG_CACHE_HOME/crowbar-explorer/thumbs`, or under `~/.cache`.
        #[cfg(not(windows))]
        {
            let cache = std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
            Some(cache.join("crowbar-explorer").join("thumbs"))
        }
    }

    fn pack(&self, edge: u32) -> Option<&Arc<Pack>> {
        self.packs.iter().find(|p| p.edge == edge)
    }

    /// Whether `key` is cached. Memory only: safe on the UI thread.
    pub fn contains(&self, key: &Key) -> bool {
        self.pack(key.edge)
            .is_some_and(|p| p.lock().entries.contains_key(&key.hash))
    }

    /// The cached thumbnail, read from disk; `None` when missing or damaged.
    pub fn get(&self, key: &Key) -> Option<Thumb> {
        let mut thumb = self.pack(key.edge)?.get(key.hash)?;
        if self.rgba && matches!(thumb.pixels, Pixels::Bc7(_)) {
            thumb.pixels = Pixels::Rgba(thumb.to_rgba());
        }
        Some(thumb)
    }

    /// Stores `thumb`, and starts compaction in the background when the
    /// pack has grown past its share. Does nothing while another process
    /// writes the cache.
    pub fn put(&self, key: &Key, thumb: &Thumb) -> io::Result<()> {
        let pack = self
            .pack(key.edge)
            .ok_or_else(|| io::Error::other("size not cached"))?;
        if !self.writes() {
            return Ok(());
        }
        if pack.put(key.hash, thumb)? {
            pack.compact_later();
        }
        Ok(())
    }

    /// Saves every index that has changed, if this process writes the cache.
    pub fn save(&self) -> io::Result<()> {
        if !*self.writes.lock().unwrap_or_else(PoisonError::into_inner) {
            return Ok(());
        }
        for p in &self.packs {
            p.save()?;
        }
        Ok(())
    }

    /// Bytes on disk in the packs.
    pub fn bytes(&self) -> u64 {
        self.packs.iter().map(|p| p.lock().len).sum()
    }

    /// Thumbnails cached.
    pub fn len(&self) -> usize {
        self.packs.iter().map(|p| p.lock().entries.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Compacts every pack now, on this thread (tests and benchmarks).
    pub fn compact_now(&self) -> io::Result<()> {
        if !self.writes() {
            return Ok(());
        }
        for p in &self.packs {
            while p.compacting.swap(true, Ordering::AcqRel) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let done = p.compact();
            p.compacting.store(false, Ordering::Release);
            done?;
        }
        Ok(())
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        for p in &self.packs {
            while p.compacting.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let _ = self.save();
        // Closing the file is not enough: a program being started has it open
        // too, until it runs.
        if *self.writes.lock().unwrap_or_else(PoisonError::into_inner) {
            let _ = self.lock.unlock();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("crowbar-cache-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn req(name: &str, edge: u32) -> Request {
        Request {
            path: PathBuf::from(format!("C:\\pics\\{name}")),
            edge,
            size: 100,
            modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
            cloud: false,
        }
    }

    fn key(name: &str) -> Key {
        Key::of(&req(name, 256)).unwrap()
    }

    /// A small RGBA thumbnail whose pixels all equal `n`.
    fn thumb(n: u8, w: u32, h: u32) -> Thumb {
        Thumb {
            width: w,
            height: h,
            pixels: Pixels::Rgba(vec![n; (w * h * 4) as usize]),
        }
    }

    fn pack_path(dir: &Path) -> PathBuf {
        dir.join("thumbs-256.pack")
    }

    #[test]
    fn keys_change_when_the_file_does() {
        let base = req("a.jpg", 256);
        let k = Key::of(&base).unwrap();
        assert_eq!(Key::of(&base.clone()), Some(k));
        let mut bigger = base.clone();
        bigger.size += 1;
        let mut newer = base.clone();
        newer.modified = newer
            .modified
            .map(|m| m + std::time::Duration::from_secs(1));
        let mut other = base.clone();
        other.path = PathBuf::from("C:\\pics\\b.jpg");
        for changed in [bigger, newer, other] {
            assert_ne!(Key::of(&changed), Some(k));
        }
        assert_ne!(Key::of(&req("a.jpg", 96)).unwrap().hash, k.hash);
        let mut undated = base.clone();
        undated.modified = None;
        assert_eq!(Key::of(&undated), None);
        // Sizes outside SIZES are never cached.
        assert_eq!(Key::of(&req("a.jpg", 600)), None);
    }

    #[cfg(windows)]
    #[test]
    fn keys_ignore_case_on_windows() {
        let mut upper = req("A.JPG", 256);
        upper.path = PathBuf::from("C:\\PICS\\A.JPG");
        assert_eq!(Key::of(&upper), Key::of(&req("a.jpg", 256)));
    }

    #[test]
    fn crc_matches_the_standard() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn round_trip_and_reopen() {
        let dir = Scratch::new("round");
        {
            let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
            assert!(c.is_empty());
            c.put(&key("a"), &thumb(1, 8, 6)).unwrap();
            let bc7 = Thumb {
                width: 5,
                height: 3,
                pixels: Pixels::Bc7(vec![7; crate::bc7::blocks_len(5, 3)]),
            };
            c.put(&key("b"), &bc7).unwrap();
            assert!(c.contains(&key("a")));
            assert!(!c.contains(&key("zzz")));
            assert_eq!(c.get(&key("a")), Some(thumb(1, 8, 6)));
            assert_eq!(c.get(&key("b")), Some(bc7));
            assert_eq!(c.get(&key("zzz")), None);
        }
        // Reopened: from the index saved on drop.
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c.get(&key("a")), Some(thumb(1, 8, 6)));
    }

    #[test]
    fn a_lost_or_damaged_index_is_rebuilt_from_the_pack() {
        let dir = Scratch::new("index");
        {
            let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
            for i in 0..5 {
                c.put(&key(&i.to_string()), &thumb(i, 4, 4)).unwrap();
            }
        }
        let index = dir.0.join("thumbs-256.index");
        // Damaged: one byte flipped.
        let mut b = std::fs::read(&index).unwrap();
        b[40] ^= 0xff;
        std::fs::write(&index, &b).unwrap();
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(c.len(), 5);
        assert_eq!(c.get(&key("3")), Some(thumb(3, 4, 4)));
        drop(c);
        // Gone altogether.
        std::fs::remove_file(&index).unwrap();
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(c.len(), 5);
    }

    #[test]
    fn records_after_a_crash_are_found() {
        let dir = Scratch::new("crash");
        {
            let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
            c.put(&key("a"), &thumb(1, 4, 4)).unwrap();
        }
        // A crash after writing "b": the index on disk is the one from before.
        let index = dir.0.join("thumbs-256.index");
        let before = std::fs::read(&index).unwrap();
        {
            let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
            c.put(&key("b"), &thumb(2, 4, 4)).unwrap();
        }
        std::fs::write(&index, before).unwrap();
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(c.get(&key("a")), Some(thumb(1, 4, 4)));
        assert_eq!(c.get(&key("b")), Some(thumb(2, 4, 4)));
    }

    #[test]
    fn a_damaged_pack_is_cut_at_the_damage() {
        let dir = Scratch::new("pack");
        {
            let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
            for i in 0..3 {
                c.put(&key(&i.to_string()), &thumb(i, 4, 4)).unwrap();
            }
        }
        let record = (HEADER + 64) as u64;
        let pack = pack_path(&dir.0);
        let mut b = std::fs::read(&pack).unwrap();
        // The second record's payload is damaged; and a torn write at the end.
        b[record as usize + HEADER + 10] ^= 0xff;
        b.extend_from_slice(&PACK_MAGIC);
        std::fs::write(&pack, &b).unwrap();

        // With the index: the damaged one is a miss, the others are fine.
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(c.get(&key("1")), None);
        assert!(!c.contains(&key("1")));
        assert_eq!(c.get(&key("2")), Some(thumb(2, 4, 4)));
        drop(c);

        // Without it: the scan stops at the damage and cuts the pack there.
        std::fs::remove_file(dir.0.join("thumbs-256.index")).unwrap();
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(c.get(&key("0")), Some(thumb(0, 4, 4)));
        assert!(!c.contains(&key("1")));
        assert!(!c.contains(&key("2")));
        assert_eq!(std::fs::metadata(&pack).unwrap().len(), record);
    }

    #[test]
    fn two_windows_never_undo_each_others_records() {
        let dir = Scratch::new("two");
        let first = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        first.put(&key("a"), &thumb(1, 4, 4)).unwrap();
        let second = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(second.get(&key("a")), Some(thumb(1, 4, 4)));
        // Both add: only the first one's stays, whole.
        for i in 0..20u8 {
            first.put(&key(&format!("1-{i}")), &thumb(i, 8, 8)).unwrap();
            second
                .put(&key(&format!("2-{i}")), &thumb(i, 4, 4))
                .unwrap();
        }
        let all_there =
            |c: &Cache| (0..20u8).all(|i| c.get(&key(&format!("1-{i}"))) == Some(thumb(i, 8, 8)));
        assert!(all_there(&first));
        assert!(!second.contains(&key("2-1")));
        // Compacted under the second: it still reads what it knows.
        first.compact_now().unwrap();
        assert_eq!(second.get(&key("a")), Some(thumb(1, 4, 4)));
        assert_eq!(first.get(&key("a")), Some(thumb(1, 4, 4)));

        // The first is closed: the second finds all of it, and goes on.
        drop(first);
        second.put(&key("b"), &thumb(2, 4, 4)).unwrap();
        assert!(all_there(&second));
        let third = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        third.put(&key("c"), &thumb(3, 4, 4)).unwrap();
        drop(second);
        // It saved last, and changed nothing.
        drop(third);
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(c.len(), 22);
        assert!(all_there(&c));
        assert_eq!(c.get(&key("b")), Some(thumb(2, 4, 4)));
    }

    /// A program started at that moment has the lock file open too, until it
    /// runs: here as long as `copy` lives.
    #[test]
    fn a_closed_window_lets_go_of_the_cache_at_once() {
        let dir = Scratch::new("let-go");
        let first = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        let copy = first.lock.try_clone().unwrap();
        let second = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert!(!second.writes());
        drop(first);
        assert!(second.writes());
        drop(copy);
    }

    #[test]
    fn a_record_being_written_is_not_cut_off_by_another_window() {
        let dir = Scratch::new("half");
        let first = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        first.put(&key("a"), &thumb(1, 4, 4)).unwrap();
        // Half of the next record is in the file when the second opens it.
        let pack = pack_path(&dir.0);
        let mut b = std::fs::read(&pack).unwrap();
        b.extend_from_slice(&PACK_MAGIC);
        std::fs::write(&pack, &b).unwrap();
        let second = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert_eq!(second.get(&key("a")), Some(thumb(1, 4, 4)));
        drop(second);
        assert_eq!(std::fs::read(&pack).unwrap(), b);
    }

    /// The whole budget that gives the 256 px pack `cap` bytes.
    fn large(cap: u64) -> u64 {
        (cap * 20).div_ceil(SHARES[2])
    }

    #[test]
    fn compaction_keeps_the_most_recently_used() {
        let dir = Scratch::new("compact");
        let record = (HEADER + 16 * 16 * 4) as u64;
        // Room for 20 records in the large pack; compaction keeps 15.
        let cap = record * 20;
        let c = Cache::open(&dir.0, large(cap)).unwrap();
        for i in 0..18u8 {
            c.put(&key(&i.to_string()), &thumb(i, 16, 16)).unwrap();
        }
        // The oldest five are looked at again: now they are the newest.
        for i in 0..5u8 {
            assert!(c.get(&key(&i.to_string())).is_some());
        }
        c.compact_now().unwrap();
        let kept: Vec<u8> = (0..18u8)
            .filter(|i| c.contains(&key(&i.to_string())))
            .collect();
        // 15 fit in three quarters of the cap: the 5 looked at, and 10 newest.
        assert_eq!(kept, [0, 1, 2, 3, 4, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17]);
        assert_eq!(
            std::fs::metadata(pack_path(&dir.0)).unwrap().len(),
            record * 15
        );
        for i in kept {
            assert_eq!(c.get(&key(&i.to_string())), Some(thumb(i, 16, 16)));
        }
        // And it all survives a reopen.
        drop(c);
        let c = Cache::open(&dir.0, large(cap)).unwrap();
        assert_eq!(c.len(), 15);
        assert_eq!(c.get(&key("17")), Some(thumb(17, 16, 16)));
    }

    #[test]
    fn writes_during_compaction_are_kept() {
        let dir = Scratch::new("busy");
        let record = (HEADER + 16 * 16 * 4) as u64;
        let cap = record * 40;
        let c = Arc::new(Cache::open(&dir.0, large(cap)).unwrap());
        // Many rounds of writers racing background compactions.
        let writers: Vec<_> = (0..4u8)
            .map(|w| {
                let c = Arc::clone(&c);
                std::thread::spawn(move || {
                    for i in 0..60u8 {
                        let name = format!("{w}-{i}");
                        c.put(&key(&name), &thumb(i, 16, 16)).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        c.put(&key("last"), &thumb(9, 16, 16)).unwrap();
        c.compact_now().unwrap();
        // The newest write survives compaction.
        assert_eq!(c.get(&key("last")), Some(thumb(9, 16, 16)));
        assert!(c.len() >= 20, "{}", c.len());
        // Everything still listed reads back whole.
        for w in 0..4u8 {
            for i in 0..60u8 {
                let k = key(&format!("{w}-{i}"));
                if c.contains(&k) {
                    assert_eq!(c.get(&k), Some(thumb(i, 16, 16)));
                }
            }
        }
        assert!(c.bytes() <= cap);
    }

    /// While a worker reads or writes the pack, or it is replaced, the UI
    /// thread still gets its answers.
    #[test]
    fn asking_what_is_cached_does_not_wait_for_the_disk() {
        let dir = Scratch::new("nowait");
        let c = Arc::new(Cache::open(&dir.0, DEFAULT_BYTES).unwrap());
        c.put(&key("a"), &thumb(1, 8, 8)).unwrap();
        // Held as during any use of the disk.
        let pack = Arc::clone(c.pack(256).unwrap());
        let disk = pack.file.write().unwrap();
        let (done, answer) = crossbeam_channel::bounded(1);
        let asked = Arc::clone(&c);
        std::thread::spawn(move || {
            let has = |name| asked.contains(&key(name));
            let _ = done.send((has("a"), has("b"), asked.len()));
        });
        let got = answer.recv_timeout(std::time::Duration::from_secs(10));
        drop(disk);
        assert_eq!(got, Ok((true, false, 1)));
    }

    /// The longest the UI thread waits for the cache while workers read and
    /// write it and it is compacted again and again. Set `TMPDIR` to a real
    /// disk: `cargo test -p crowbar-thumbs --release -- --ignored ui_waits
    /// --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn ui_waits() {
        let dir = Scratch::new("uiwaits");
        // 64 KB each, as at 256 px in BC7; about 800 fit.
        let c = Arc::new(Cache::open(&dir.0, large(50 << 20)).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let workers: Vec<_> = (0..5u32)
            .map(|w| {
                let (c, stop) = (Arc::clone(&c), Arc::clone(&stop));
                std::thread::spawn(move || {
                    let picture = thumb(w as u8, 128, 128);
                    let mut n = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        if w < 3 {
                            c.put(&key(&format!("{w}-{n}")), &picture).unwrap();
                        } else {
                            let _ = c.get(&key(&format!("{}-{}", w - 3, n)));
                        }
                        n += 1;
                    }
                    n
                })
            })
            .collect();
        let keys: Vec<Key> = (0..200).map(|i| key(&format!("0-{i}"))).collect();
        let (mut waits, start) = (Vec::new(), std::time::Instant::now());
        while start.elapsed().as_secs() < 10 {
            // A screen of them, then the rest of a frame.
            let t = std::time::Instant::now();
            for k in &keys {
                std::hint::black_box(c.contains(k));
            }
            waits.push(t.elapsed());
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        stop.store(true, Ordering::Relaxed);
        let done: Vec<u32> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        waits.sort();
        let at = |part: usize| waits[(waits.len() - 1) * part / 1000];
        println!(
            "200 lookups: median {:?}, 99% {:?}, longest {:?}; written and read: {done:?}",
            at(500),
            at(990),
            at(1000)
        );
    }

    #[test]
    fn a_gpu_without_bc7_gets_and_stores_rgba() {
        let dir = Scratch::new("rgba-only");
        let image = Image {
            width: 10,
            height: 6,
            rgba: vec![200; 10 * 6 * 4],
        };
        let rgba: Thumb = image.clone().into();
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        c.put(&key("a"), &rgba).unwrap();
        c.encode_again(&key("a")).unwrap();
        let stored = c.get(&key("a")).unwrap();
        assert_eq!(matches!(stored.pixels, Pixels::Bc7(_)), bc7::ENCODES);
        assert_eq!(c.encoded(image.clone()), stored);
        // Nothing to do the second time.
        let bytes = c.bytes();
        c.encode_again(&key("a")).unwrap();
        assert!(c.bytes() == bytes);
        drop(c);
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap().rgba_only(true);
        let shown = c.get(&key("a")).unwrap();
        assert!(shown.pixels == Pixels::Rgba(stored.to_rgba()));
        assert_eq!(c.encoded(image), rgba);
        // What is BC7 stays so on the disk: another GPU may take it.
        let bytes = c.bytes();
        c.encode_again(&key("a")).unwrap();
        assert_eq!(c.bytes(), bytes);
    }

    #[test]
    fn replaced_records_are_given_back_to_the_disk() {
        let dir = Scratch::new("replaced");
        let large_record = (HEADER + 512 * 512 * 4) as u64;
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        for i in 0..20u8 {
            c.put(&key(&i.to_string()), &thumb(i, 512, 512)).unwrap();
        }
        assert_eq!(c.bytes(), 20 * large_record);
        // Known again after a reopen.
        for i in 0..10u8 {
            c.put(&key(&i.to_string()), &thumb(i, 8, 8)).unwrap();
        }
        drop(c);
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        for i in 10..20u8 {
            c.put(&key(&i.to_string()), &thumb(i, 8, 8)).unwrap();
        }
        // Waits for the compaction.
        drop(c);
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        assert!(c.bytes() < 5 * large_record, "{}", c.bytes());
        for i in 0..20u8 {
            assert_eq!(c.get(&key(&i.to_string())), Some(thumb(i, 8, 8)));
        }
    }

    #[test]
    fn mismatched_payloads_are_refused() {
        let dir = Scratch::new("refuse");
        let c = Cache::open(&dir.0, DEFAULT_BYTES).unwrap();
        let bad = Thumb {
            width: 4,
            height: 4,
            pixels: Pixels::Rgba(vec![0; 10]),
        };
        assert!(c.put(&key("x"), &bad).is_err());
        assert!(c.put(&Key { edge: 600, hash: 1 }, &thumb(1, 4, 4)).is_err());
    }
}
