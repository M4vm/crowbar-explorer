//! Reading a whole volume's names from the MFT with `FSCTL_ENUM_USN_DATA`.

use crate::record::enum_buffer;
use crate::store::{Builder, JournalPos, VolumeIndex};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

/// Output buffer for each `FSCTL_ENUM_USN_DATA` call. Larger buffers are no
/// faster: 64 KB, 256 KB and 1 MB read C: (2.37M records) in 5.1 s each, 88%
/// of it inside the call (docs/BENCHMARKS.md).
pub const DEFAULT_BUFFER: usize = 64 << 10;

/// Reads every file and folder of the NTFS volume at `root` (`C:\`), with
/// `buffer` bytes per call. Needs administrator rights: without them it fails
/// with `PermissionDenied`.
///
/// The index records where the change journal stood before, so changes made
/// while it was read can be applied afterwards.
pub fn read_volume(root: &str, buffer: usize) -> io::Result<VolumeIndex> {
    read_volume_until(root, buffer, &AtomicBool::new(false))
}

/// [`read_volume`], given up with [`stopped`] once `stop` is set.
pub(crate) fn read_volume_until(
    root: &str,
    buffer: usize,
    stop: &AtomicBool,
) -> io::Result<VolumeIndex> {
    #[cfg(windows)]
    {
        imp::read_volume(root, buffer, stop)
    }
    #[cfg(not(windows))]
    {
        let _ = (root, buffer, stop);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "reading the MFT needs Windows",
        ))
    }
}

/// [`read_volume`] with every file's size filled in (see [`crate::sizes`]).
/// If sizes cannot be read the index is still returned, without them.
pub fn read_volume_sized(root: &str) -> io::Result<VolumeIndex> {
    read_volume_sized_until(root, &AtomicBool::new(false))
}

/// [`read_volume_sized`], given up with [`stopped`] once `stop` is set: what
/// was read by then is not returned as if it were all.
pub(crate) fn read_volume_sized_until(root: &str, stop: &AtomicBool) -> io::Result<VolumeIndex> {
    let mut ix = read_volume_until(root, DEFAULT_BUFFER, stop)?;
    let _ = crate::sizes::fill_until(&mut ix, stop);
    if stop.load(Ordering::Relaxed) {
        return Err(stopped());
    }
    Ok(ix)
}

/// The error of reading that was told to stop.
pub(crate) fn stopped() -> io::Error {
    io::ErrorKind::Interrupted.into()
}

/// Where [`read_names`] gets the records from: the volume, or a test's own.
trait Names {
    /// What `FSCTL_ENUM_USN_DATA` answers: the records from reference number
    /// `start` on whose last change has a USN of at most `high`, or `None`
    /// past the last one.
    fn batch(&mut self, start: u64, high: i64) -> io::Result<Option<&[u8]>>;
}

/// Reads every record of `names`; `journal` is where the journal stood before.
/// Gives up with [`stopped`] between batches once `stop` is set.
///
/// All of them are wanted, whatever their USN. Asked only up to where the
/// journal stood, NTFS leaves out what changed since: the journal brings a
/// folder back later, but not the links to it from the files in it, which did
/// not change. So the index can be newer than `journal`, and applying the
/// changes from there on goes over some of them again (see
/// [`VolumeIndex::apply`]).
#[cfg_attr(not(windows), allow(dead_code))]
fn read_names(
    root: &str,
    journal: JournalPos,
    names: &mut impl Names,
    stop: &AtomicBool,
) -> io::Result<VolumeIndex> {
    let mut builder = Builder::new(root);
    let mut start = 0;
    while let Some(bytes) = names.batch(start, i64::MAX)? {
        if stop.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        let (next, records) = enum_buffer(bytes)?;
        for record in records {
            let r = record?;
            builder.add(r.frn, r.parent, r.attributes, r.name_units())?;
        }
        if next == start {
            break; // No progress: stop rather than loop forever.
        }
        start = next;
    }
    Ok(builder.finish(journal))
}

#[cfg(windows)]
pub(crate) mod imp {
    use super::{read_names, Names};
    use crate::store::{JournalPos, VolumeIndex};
    use crate::win::{as_bytes, open_volume, query_journal, win_err, Owned};
    use std::ffi::c_void;
    use std::io;
    use std::sync::atomic::AtomicBool;
    use windows::Win32::System::Ioctl::{FSCTL_ENUM_USN_DATA, MFT_ENUM_DATA_V1};
    use windows::Win32::System::IO::DeviceIoControl;

    const ERROR_HANDLE_EOF: i32 = 38;
    const ERROR_JOURNAL_NOT_ACTIVE: i32 = 1179;

    pub fn read_volume(root: &str, buffer: usize, stop: &AtomicBool) -> io::Result<VolumeIndex> {
        let volume = open_volume(root, false)?;
        let journal = query_journal(&volume).map_err(|e| {
            if e.raw_os_error() == Some(ERROR_JOURNAL_NOT_ACTIVE) {
                io::Error::new(e.kind(), format!("the change journal is off on {root}"))
            } else {
                e
            }
        })?;
        let mut names = Volume {
            volume,
            // u64 elements keep the buffer 8-byte aligned, as USN records are.
            buf: vec![0u64; buffer.max(4096) / 8],
        };
        let pos = JournalPos {
            id: journal.UsnJournalID,
            next_usn: journal.NextUsn,
        };
        read_names(root, pos, &mut names, stop)
    }

    struct Volume {
        volume: Owned,
        buf: Vec<u64>,
    }

    impl Names for Volume {
        fn batch(&mut self, start: u64, high: i64) -> io::Result<Option<&[u8]>> {
            enum_usn_data(&self.volume, start, high, &mut self.buf)
        }
    }

    /// The records from file `frn` on, a few of them: the first is its own if
    /// it still exists. The handle must not be overlapped.
    pub fn record_from(volume: &Owned, frn: u64) -> Option<Vec<u8>> {
        // 1 KB: a record with the longest name takes 600 bytes.
        let mut buf = [0u64; 128];
        let answer = enum_usn_data(volume, frn & 0x0000_FFFF_FFFF_FFFF, i64::MAX, &mut buf);
        answer.ok()?.map(<[u8]>::to_vec)
    }

    /// One `FSCTL_ENUM_USN_DATA` call: the bytes it returned, or `None` at the
    /// end of the MFT.
    fn enum_usn_data<'a>(
        volume: &Owned,
        start: u64,
        high: i64,
        buf: &'a mut [u64],
    ) -> io::Result<Option<&'a [u8]>> {
        let input = MFT_ENUM_DATA_V1 {
            StartFileReferenceNumber: start,
            LowUsn: 0,
            HighUsn: high,
            MinMajorVersion: 2,
            MaxMajorVersion: 3,
        };
        let mut returned = 0u32;
        let size = u32::try_from(size_of_val(buf)).unwrap_or(!7);
        // SAFETY: input and output pointers and sizes describe `input` and
        // `buf`, both alive across the synchronous call.
        let result = unsafe {
            DeviceIoControl(
                volume.0,
                FSCTL_ENUM_USN_DATA,
                Some(&input as *const _ as *const c_void),
                size_of::<MFT_ENUM_DATA_V1>() as u32,
                Some(buf.as_mut_ptr() as *mut c_void),
                size,
                Some(&mut returned),
                None,
            )
        };
        match result.map_err(win_err) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF) => return Ok(None),
            Err(e) => return Err(e),
        }
        let bytes = as_bytes(buf);
        Ok(Some(&bytes[..(returned as usize).min(bytes.len())]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{apply_batch, settle, Shared};
    use crate::record::build::v2;
    use std::collections::BTreeMap;
    use std::sync::{Arc, RwLock};

    const CREATE: u32 = 0x100;
    const EXTEND: u32 = 0x2;
    const DELETE: u32 = 0x200;
    const OLD_NAME: u32 = 0x1000;
    const NEW_NAME: u32 = 0x2000;
    const INFO: u32 = 0x8000;
    const CLOSE: u32 = 0x8000_0000;
    const ROOT: u64 = 5 | 5 << 48;

    #[derive(Clone)]
    struct File {
        frn: u64,
        parent: u64,
        dir: bool,
        name: String,
        size: u64,
        usn: i64,
    }

    /// A made-up NTFS volume that random changes happen to, more of them
    /// while it is read.
    struct Disk {
        /// By record number.
        files: BTreeMap<u64, File>,
        /// How often each record number was used.
        used: BTreeMap<u64, u64>,
        journal: Vec<u8>,
        next_usn: i64,
        seed: u64,
        out: Vec<u8>,
        /// Changes after each batch.
        busy: u64,
    }

    impl Disk {
        fn new(seed: u64) -> Self {
            let root = File {
                frn: ROOT,
                parent: ROOT,
                dir: true,
                name: ".".into(),
                size: 0,
                usn: 0,
            };
            Self {
                files: BTreeMap::from([(5, root)]),
                used: BTreeMap::new(),
                journal: Vec::new(),
                next_usn: 1,
                seed: seed << 32 | 0x9E37_79B9,
                out: Vec::new(),
                busy: 0,
            }
        }

        fn random(&mut self, below: u64) -> u64 {
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 7;
            self.seed ^= self.seed << 17;
            (self.seed >> 20) % below
        }

        fn any(&mut self, wanted: impl Fn(&File) -> bool) -> Option<File> {
            let all: Vec<File> = self.files.values().filter(|f| wanted(f)).cloned().collect();
            let at = self.random(all.len().max(1) as u64) as usize;
            all.get(at).cloned()
        }

        fn log(&mut self, f: &File, reason: u32) -> i64 {
            let attributes = if f.dir { 0x10 } else { 0x20 };
            let usn = self.next_usn;
            self.next_usn += 1;
            let record = v2(f.frn, f.parent, usn, reason, attributes, &f.name);
            self.journal.extend(record);
            usn
        }

        /// Whether `frn` is `folder` or somewhere below it.
        fn below(&self, mut frn: u64, folder: u64) -> bool {
            while frn != folder && frn != ROOT {
                frn = self.files[&(frn & 0xFFFF)].parent;
            }
            frn == folder
        }

        fn change(&mut self) {
            let name = format!("n{}", self.next_usn);
            match self.random(8) {
                0..=2 => {
                    let Some(parent) = self.any(|f| f.dir) else {
                        return;
                    };
                    // Often one that was used before.
                    let record = 20 + self.random(40);
                    if self.files.contains_key(&record) {
                        return;
                    }
                    let used = self.used.entry(record).or_default();
                    *used += 1;
                    let mut f = File {
                        frn: *used << 48 | record,
                        parent: parent.frn,
                        dir: false,
                        name,
                        size: 0,
                        usn: 0,
                    };
                    f.dir = self.random(2) == 0;
                    self.log(&f, CREATE);
                    f.usn = self.log(&f, CREATE | CLOSE);
                    self.files.insert(record, f);
                }
                3 => {
                    let Some(mut f) = self.any(|f| !f.dir) else {
                        return;
                    };
                    f.size = self.random(1000);
                    f.usn = self.log(&f, EXTEND | CLOSE);
                    self.files.insert(f.frn & 0xFFFF, f);
                }
                4 => {
                    // Its date or attributes: also a folder's.
                    let Some(mut f) = self.any(|f| f.frn != ROOT) else {
                        return;
                    };
                    f.usn = self.log(&f, INFO | CLOSE);
                    self.files.insert(f.frn & 0xFFFF, f);
                }
                5 | 6 => {
                    let Some(mut f) = self.any(|f| f.frn != ROOT) else {
                        return;
                    };
                    let Some(to) = self.any(|t| t.dir) else {
                        return;
                    };
                    if self.below(to.frn, f.frn) {
                        return;
                    }
                    self.log(&f, OLD_NAME);
                    (f.parent, f.name) = (to.frn, name);
                    self.log(&f, NEW_NAME);
                    f.usn = self.log(&f, NEW_NAME | CLOSE);
                    self.files.insert(f.frn & 0xFFFF, f);
                }
                _ => {
                    let Some(f) = self.any(|f| f.frn != ROOT) else {
                        return;
                    };
                    if self.files.values().any(|c| c.parent == f.frn) {
                        return;
                    }
                    self.log(&f, DELETE | CLOSE);
                    self.files.remove(&(f.frn & 0xFFFF));
                }
            }
        }

        fn changes(&mut self, n: u64) {
            for _ in 0..n {
                self.change();
            }
        }

        fn facts(&self, frn: u64) -> Option<(u64, i64)> {
            let f = self.files.get(&(frn & 0xFFFF))?;
            (f.frn == frn && !f.dir).then_some((f.size, 0))
        }

        /// Every path with its size, a folder's being the total below it.
        fn truth(&self) -> Vec<(String, u64)> {
            let mut all: Vec<_> = self
                .files
                .values()
                .filter(|f| f.frn != ROOT)
                .map(|f| {
                    let mut path = f.name.clone();
                    let mut at = f.parent;
                    while at != ROOT {
                        let folder = &self.files[&(at & 0xFFFF)];
                        path = format!(r"{}\{path}", folder.name);
                        at = folder.parent;
                    }
                    let inside = self.files.values().filter(|c| self.below(c.frn, f.frn));
                    (format!(r"C:\{path}"), inside.map(|c| c.size).sum())
                })
                .collect();
            all.sort();
            all
        }
    }

    impl Names for Disk {
        fn batch(&mut self, start: u64, high: i64) -> io::Result<Option<&[u8]>> {
            // Records come in order, a few per call, as they are right now.
            let some: Vec<File> = self
                .files
                .range(start..)
                .filter(|(_, f)| f.usn <= high)
                .take(3)
                .map(|(_, f)| f.clone())
                .collect();
            let Some(last) = some.last() else {
                return Ok(None);
            };
            self.out = ((last.frn & 0xFFFF) + 1).to_le_bytes().to_vec();
            for f in &some {
                let attributes = if f.dir { 0x10 } else { 0x20 };
                let record = v2(f.frn, f.parent, f.usn, 0, attributes, &f.name);
                self.out.extend(record);
            }
            self.changes(self.busy);
            Ok(Some(&self.out))
        }
    }

    /// Reads `disk` while it changes, then applies its journal from where it
    /// stood before.
    fn read_and_follow(disk: &mut Disk) -> VolumeIndex {
        let before = JournalPos {
            id: 1,
            next_usn: disk.next_usn,
        };
        disk.journal.clear();
        let mut ix = read_names(r"C:\", before, disk, &AtomicBool::new(false)).unwrap();
        ix.set_file_facts(|frn| disk.facts(frn));
        disk.changes(disk.busy);
        let index: Shared = Arc::new(RwLock::new(ix));
        let mut buf = disk.next_usn.to_le_bytes().to_vec();
        buf.extend(&disk.journal);
        apply_batch(&index, &buf, |frn| disk.facts(frn), |_| None).unwrap();
        settle(&index);
        Arc::into_inner(index).unwrap().into_inner().unwrap()
    }

    fn found(ix: &VolumeIndex) -> Vec<(String, u64)> {
        let mut all: Vec<_> = ix
            .slots()
            .map(|s| {
                let path = ix.path_wtf8(s).unwrap_or_else(|| b"no path".to_vec());
                (String::from_utf8(path).unwrap(), ix.size(s).unwrap())
            })
            .collect();
        all.sort();
        all
    }

    #[test]
    fn a_drive_that_changes_while_it_is_read_comes_out_right() {
        for seed in 1..=1000 {
            let mut disk = Disk::new(seed);
            disk.changes(100);
            disk.busy = seed % 12;
            let ix = read_and_follow(&mut disk);
            assert_eq!(found(&ix), disk.truth(), "seed {seed}");
        }
    }

    #[test]
    fn reading_stops_between_batches() {
        /// Files without end; told to stop while it gives the third batch.
        struct Endless<'a>(Vec<u8>, u64, &'a AtomicBool);
        impl Names for Endless<'_> {
            fn batch(&mut self, start: u64, _high: i64) -> io::Result<Option<&[u8]>> {
                self.1 += 1;
                assert!(self.1 <= 3, "read on");
                self.2.store(self.1 == 3, Ordering::Relaxed);
                let record = start.max(20);
                self.0 = (record + 1).to_le_bytes().to_vec();
                self.0.extend(v2(1 << 48 | record, ROOT, 0, 0, 0, "a.txt"));
                Ok(Some(&self.0))
            }
        }
        let stop = AtomicBool::new(false);
        let mut names = Endless(Vec::new(), 0, &stop);
        let read = read_names(r"C:\", JournalPos::default(), &mut names, &stop);
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    /// Reads the whole system drive, so it is opt-in:
    /// `cargo test -p crowbar-index -- --ignored` (elevated, or it checks the
    /// error instead).
    #[test]
    #[cfg(windows)]
    #[ignore = "reads the whole system drive"]
    fn reads_the_system_drive() {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let ix = match super::read_volume(&format!(r"{system}\"), super::DEFAULT_BUFFER) {
            Err(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
                return;
            }
            Ok(ix) => ix,
        };
        assert!(ix.len() > 10_000, "{} records", ix.len());
        let windows = std::path::PathBuf::from(format!(r"{system}\Windows"));
        assert!(
            ix.slots()
                .any(|s| ix.path(s).is_some_and(|p| p.eq(&windows))),
            "no {windows:?}"
        );
    }

    #[test]
    fn bad_roots_are_refused() {
        for root in ["", "C", r"\\server\share", r"C:\Windows", "1:"] {
            assert!(super::read_volume(root, 4096).is_err(), "{root:?}");
        }
    }
}
