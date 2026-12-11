//! Filesystem engine: fast directory listing.
//!
//! Every backend implements [`Lister`] and returns the same [`Entry`] type, so the
//! benchmark can compare them fairly and the UI never cares which one is in use.
//!
//! Backends:
//! - [`StdLister`]: portable baseline using `std::fs::read_dir`. Done.
//! - `FindFirstLister`: `FindFirstFileExW` + `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`. Phase 1 TODO.
//! - `NtQueryLister`: `NtQueryDirectoryFile` with a 64 KB+ buffer. Phase 1 TODO.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::SystemTime;

/// One directory entry, with all the metadata the details view needs.
///
/// Backends must fill everything from the listing call itself: no extra
/// per-file metadata syscalls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    pub is_dir: bool,
    /// Size in bytes. Zero for directories (folder sizes come from the index later).
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
}

/// A directory listing backend.
pub trait Lister {
    /// Short name used in benchmark output.
    fn name(&self) -> &'static str;

    /// List `dir`, calling `sink` with batches of entries as they arrive.
    ///
    /// Streaming in batches lets the UI show the first rows within milliseconds.
    fn list(&self, dir: &Path, sink: &mut dyn FnMut(&[Entry])) -> io::Result<()>;

    /// Convenience: collect the whole listing.
    fn list_all(&self, dir: &Path) -> io::Result<Vec<Entry>> {
        let mut out = Vec::new();
        self.list(dir, &mut |batch| out.extend_from_slice(batch))?;
        Ok(out)
    }
}

/// How many entries a backend should hand over per batch.
pub const BATCH_SIZE: usize = 512;

/// Portable baseline. Note: `DirEntry::metadata()` costs an extra syscall per file
/// on some platforms, which is exactly what the Windows backends avoid.
pub struct StdLister;

impl Lister for StdLister {
    fn name(&self) -> &'static str {
        "std::fs::read_dir"
    }

    fn list(&self, dir: &Path, sink: &mut dyn FnMut(&[Entry])) -> io::Result<()> {
        let mut batch = Vec::with_capacity(BATCH_SIZE);
        for item in std::fs::read_dir(dir)? {
            let item = item?;
            let meta = item.metadata()?;
            batch.push(Entry {
                name: item.file_name(),
                is_dir: meta.is_dir(),
                size: if meta.is_dir() { 0 } else { meta.len() },
                modified: meta.modified().ok(),
                hidden: is_hidden(&item.file_name(), &meta),
            });
            if batch.len() == BATCH_SIZE {
                sink(&batch);
                batch.clear();
            }
        }
        if !batch.is_empty() {
            sink(&batch);
        }
        Ok(())
    }
}

#[cfg(windows)]
fn is_hidden(_name: &std::ffi::OsStr, meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(windows))]
fn is_hidden(name: &std::ffi::OsStr, _meta: &std::fs::Metadata) -> bool {
    name.to_string_lossy().starts_with('.')
}

/// All backends available on this platform, fastest-first once Phase 1 is done.
pub fn listers() -> Vec<Box<dyn Lister>> {
    // Phase 1: push FindFirstLister and NtQueryLister here under #[cfg(windows)].
    vec![Box::new(StdLister)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn every_backend_sees_the_same_entries() {
        let dir = temp_dir("same");
        fs::write(dir.join("a.txt"), b"hello").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        for i in 0..1500 {
            fs::write(dir.join(format!("f{i}.bin")), b"").unwrap();
        }

        let mut reference: Option<Vec<Entry>> = None;
        for lister in listers() {
            let mut got = lister.list_all(&dir).unwrap();
            got.sort_by(|a, b| a.name.cmp(&b.name));
            assert_eq!(got.len(), 1502, "{}", lister.name());
            let a = got.iter().find(|e| e.name == "a.txt").unwrap();
            assert_eq!(a.size, 5);
            assert!(got.iter().find(|e| e.name == "sub").unwrap().is_dir);
            match &reference {
                None => reference = Some(got),
                Some(r) => {
                    let names = |v: &[Entry]| v.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
                    assert_eq!(names(r), names(&got), "{} differs", lister.name());
                }
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn batches_are_bounded() {
        let dir = temp_dir("batch");
        for i in 0..(BATCH_SIZE * 2 + 3) {
            fs::write(dir.join(format!("f{i}")), b"").unwrap();
        }
        for lister in listers() {
            let mut sizes = Vec::new();
            lister.list(&dir, &mut |b| sizes.push(b.len())).unwrap();
            assert!(
                sizes.iter().all(|&s| s > 0 && s <= BATCH_SIZE),
                "{}",
                lister.name()
            );
            assert_eq!(sizes.iter().sum::<usize>(), BATCH_SIZE * 2 + 3);
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
