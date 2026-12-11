//! Filesystem engine: fast directory listing.
//!
//! Every backend implements [`Lister`] and returns the same [`Entry`] type, so the
//! benchmark can compare them fairly and the UI never cares which one is in use.
//!
//! Backends:
//! - [`StdLister`]: portable baseline using `std::fs::read_dir`. Done.
//! - [`FindFirstLister`] (Windows): `FindFirstFileExW` + `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`.
//! - [`NtQueryLister`] (Windows): `NtQueryDirectoryFile` + `FileDirectoryInformation`
//!   into a buffer of a chosen size.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::SystemTime;

#[cfg(windows)]
mod find_first;
#[cfg(windows)]
mod ntquery;
#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use find_first::FindFirstLister;
#[cfg(windows)]
pub use ntquery::NtQueryLister;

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
    fn name(&self) -> &str;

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
    fn name(&self) -> &str {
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

/// All backends available on this platform. The first one is the default.
///
/// Order, from docs/BENCHMARKS.md: `NtQueryDirectoryFile` 64 KB (fastest overall with
/// early first rows), `FindFirstFileExW` (documented Win32 fallback), the larger
/// `NtQueryDirectoryFile` buffers (kept for benchmarking), then `std` (portable baseline).
pub fn listers() -> Vec<Box<dyn Lister>> {
    vec![
        #[cfg(windows)]
        Box::new(NtQueryLister::new(64 * 1024)),
        #[cfg(windows)]
        Box::new(FindFirstLister),
        #[cfg(windows)]
        Box::new(NtQueryLister::new(256 * 1024)),
        #[cfg(windows)]
        Box::new(NtQueryLister::new(1024 * 1024)),
        Box::new(StdLister),
    ]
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
        fs::write(dir.join("ünïcødé ✓ 日本.txt"), b"x").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        for i in 0..1500 {
            fs::write(dir.join(format!("f{i}.bin")), b"").unwrap();
        }

        let mut reference: Option<Vec<Entry>> = None;
        for lister in listers() {
            let mut got = lister.list_all(&dir).unwrap();
            got.sort_by(|a, b| a.name.cmp(&b.name));
            assert_eq!(got.len(), 1503, "{}", lister.name());
            let a = got.iter().find(|e| e.name == "a.txt").unwrap();
            assert_eq!(a.size, 5);
            assert!(got.iter().find(|e| e.name == "sub").unwrap().is_dir);
            match &reference {
                None => reference = Some(got),
                // Every field must match, not just the names.
                Some(r) => assert_eq!(r, &got, "{} differs from the reference", lister.name()),
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_backend_is_the_benchmark_winner() {
        let expected = if cfg!(windows) {
            "NtQueryDirectoryFile 64 KB"
        } else {
            "std::fs::read_dir"
        };
        assert_eq!(listers()[0].name(), expected);
    }

    #[test]
    fn missing_folder_is_an_error() {
        let dir = temp_dir("missing").join("does-not-exist");
        for lister in listers() {
            assert!(lister.list_all(&dir).is_err(), "{}", lister.name());
        }
    }

    #[test]
    fn long_paths_work() {
        // Well past the 260-character MAX_PATH limit.
        let mut dir = temp_dir("long");
        let root = dir.clone();
        for i in 0..6 {
            dir.push(format!("{i}-{}", "x".repeat(60)));
        }
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("deep.txt"), b"abc").unwrap();
        assert!(dir.as_os_str().len() > 300);
        for lister in listers() {
            let got = lister.list_all(&dir).unwrap();
            assert_eq!(got.len(), 1, "{}", lister.name());
            assert_eq!(got[0].name, "deep.txt");
            assert_eq!(got[0].size, 3);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// The smallest buffer forces many syscalls per listing, with records split
    /// across them; the result must still match the reference exactly.
    #[cfg(windows)]
    #[test]
    fn small_ntquery_buffer_matches_std() {
        let dir = temp_dir("smallbuf");
        for i in 0..800 {
            fs::write(dir.join(format!("{i:04}-{}", "n".repeat(i % 200))), b"ab").unwrap();
        }
        let sorted = |l: &dyn Lister| {
            let mut v = l.list_all(&dir).unwrap();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };
        let small = NtQueryLister::new(NtQueryLister::MIN_BUFFER);
        assert_eq!(sorted(&small), sorted(&StdLister));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn hidden_flag_comes_from_attributes() {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};

        let dir = temp_dir("hidden");
        let file = dir.join("secret.txt");
        fs::write(&file, b"").unwrap();
        fs::write(dir.join("plain.txt"), b"").unwrap();
        let wide: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is a NUL-terminated path that outlives the call.
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN) }.unwrap();
        for lister in listers() {
            let got = lister.list_all(&dir).unwrap();
            let hidden = |n: &str| got.iter().find(|e| e.name == n).unwrap().hidden;
            assert!(hidden("secret.txt"), "{}", lister.name());
            assert!(!hidden("plain.txt"), "{}", lister.name());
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
