//! Windows' Recycle Bin as folders: each drive keeps every user's deleted
//! items in `X:\$Recycle.Bin\<the user's SID>`. An item is there as
//! `$R` and six characters (its extension kept), beside a small record with
//! the same characters after `$I`: where it was, its size and when it went.
//!
//! [`WithBin`] lists such a folder as the bin shows it: the items only, each
//! with the name it had ([`Entry::shown`]). Paths stay the real ones, so
//! nothing else has to know. Putting back and emptying are left to the shell
//! (`ops.rs`), which keeps its own books.

// Elsewhere only the tests use the parsing.
#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::OsStr;
use std::io;
use std::path::Path;

/// The longest record read: a path of 32,767 characters and its header.
const RECORD_MAX: u64 = 1 << 17;

/// The path in a record (`$I…`), in UTF-16. Two kinds: until Windows 8.1 the
/// path fills 260 characters; since 10 its length comes before it.
fn origin_in(record: &[u8]) -> Option<Vec<u16>> {
    let number = |at: usize| Some(u64::from_le_bytes(record.get(at..at + 8)?.try_into().ok()?));
    // The version, the size, the time; then the path.
    let path = match number(0)? {
        1 => record.get(24..)?,
        2 => {
            let len = u32::from_le_bytes(record.get(24..28)?.try_into().ok()?) as usize;
            record.get(28..28usize.checked_add(len.checked_mul(2)?)?)?
        }
        _ => return None,
    };
    let units = path
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c));
    let path: Vec<u16> = units.take_while(|&c| c != 0).collect();
    (!path.is_empty()).then_some(path)
}

/// The name of the record of the item called `name` in a bin; none for what
/// is no item there (a record, `desktop.ini`).
fn record_name(name: &OsStr) -> Option<String> {
    let name = name.to_str()?;
    let rest = name
        .strip_prefix("$R")
        .or_else(|| name.strip_prefix("$r"))?;
    Some(format!("$I{rest}"))
}

/// Reads a small file, never more than a record can be.
fn read_record(path: &Path) -> io::Result<Vec<u8>> {
    use io::Read;
    let mut out = Vec::new();
    crate::open_regular(path)?
        .take(RECORD_MAX)
        .read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::{ControlFlow, Entry, Lister, Sink};
    use std::collections::HashMap;
    use std::ffi::{c_void, OsString};
    use std::fs;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Component, PathBuf};
    use std::sync::{Mutex, OnceLock, PoisonError};
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// The bin of this user that `path` is in, or is. From the path alone:
    /// nothing is read, so the UI may ask.
    pub fn bin_of(path: &Path) -> Option<&Path> {
        path.ancestors().find(|dir| is_bin(dir, own_sid()))
    }

    /// Whether `dir` is `X:\$Recycle.Bin\<sid>`.
    fn is_bin(dir: &Path, sid: Option<&str>) -> bool {
        let mut parts = dir.components();
        let named = |part: Option<Component<'_>>, name: &str| matches!(part, Some(Component::Normal(n)) if n.eq_ignore_ascii_case(name));
        matches!(parts.next(), Some(Component::Prefix(_)))
            && parts.next() == Some(Component::RootDir)
            && named(parts.next(), "$Recycle.Bin")
            && sid.is_some_and(|sid| named(parts.next(), sid))
            && parts.next().is_none()
    }

    /// This user's bin on the drive `root` (`C:\`). It is made by Windows,
    /// with the first item: it may not be there.
    pub fn bin_on(root: &Path) -> Option<PathBuf> {
        Some(root.join("$Recycle.Bin").join(own_sid()?))
    }

    /// Whether anything is in `bin`. Reads the disk.
    pub fn has_items(bin: &Path) -> bool {
        fs::read_dir(bin).is_ok_and(|items| {
            items
                .flatten()
                .any(|item| record_name(&item.file_name()).is_some())
        })
    }

    /// Where `item`, directly in a bin, was before it was deleted.
    pub fn origin(item: &Path) -> io::Result<PathBuf> {
        let unknown = |why: &str| {
            let name = item.file_name().unwrap_or_default().display();
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("the Recycle Bin does not say where {name} was ({why})"),
            )
        };
        let record = record_of(item).ok_or_else(|| unknown("it is not in the bin itself"))?;
        let record = read_record(&record).map_err(|e| unknown(&e.to_string()))?;
        let path = origin_in(&record).ok_or_else(|| unknown("its record is not valid"))?;
        Ok(PathBuf::from(OsString::from_wide(&path)))
    }

    /// The record of `item`, if it is directly in a bin.
    fn record_of(item: &Path) -> Option<PathBuf> {
        let bin = item.parent().filter(|dir| bin_of(item) == Some(dir))?;
        Some(bin.join(record_name(item.file_name()?)?))
    }

    /// Deletes `item`, which is in a bin, for good, with its record. A link is
    /// deleted, not what it points to; an item already gone is no error.
    pub(crate) fn erase(item: &Path) -> io::Result<()> {
        if bin_of(item).is_none_or(|bin| bin == item) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not in the Recycle Bin", item.display()),
            ));
        }
        let gone = |r: io::Result<()>| match r {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        };
        match fs::symlink_metadata(item) {
            // A link to a folder is a folder here; what it leads to stays.
            Ok(meta) if is_dir(&meta) => match meta.file_type().is_symlink() {
                true => gone(fs::remove_dir(item))?,
                false => gone(fs::remove_dir_all(item))?,
            },
            Ok(_) => gone(fs::remove_file(item))?,
            Err(e) => gone(Err(e))?,
        }
        origins()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(item);
        if let Some(record) = record_of(item) {
            gone(fs::remove_file(record))?;
        }
        Ok(())
    }

    fn is_dir(meta: &fs::Metadata) -> bool {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    /// Where deleted items were, by path, as last listed: for what tells of an
    /// item by its path (a question, the tab of a folder that is opened).
    fn origins() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
        static ORIGINS: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
        ORIGINS.get_or_init(Mutex::default)
    }

    /// Where the item `path`, directly in a bin, was when it was deleted, if
    /// the bin was listed. Memory only, unlike [`origin`].
    pub fn listed_origin(path: &Path) -> Option<PathBuf> {
        let origins = origins().lock().unwrap_or_else(PoisonError::into_inner);
        origins.get(path).cloned()
    }

    /// A lister that lists a bin as Windows shows it.
    pub struct WithBin(pub Box<dyn Lister>);

    impl Lister for WithBin {
        fn name(&self) -> &str {
            self.0.name()
        }

        fn list(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
            if bin_of(dir) != Some(dir) {
                return self.0.list(dir, sink);
            }
            let listed = self.0.list(dir, &mut |batch| {
                let items: Vec<Entry> = batch.into_iter().filter_map(|e| item(dir, e)).collect();
                if items.is_empty() {
                    ControlFlow::Continue(())
                } else {
                    sink(items)
                }
            });
            match listed {
                // Nothing was deleted on this drive yet.
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                listed => listed,
            }
        }

        /// Sizes are those of the files there are.
        fn list_in_walk(&self, dir: &Path, sink: &mut Sink<'_>) -> io::Result<()> {
            self.0.list_in_walk(dir, sink)
        }
    }

    /// `entry` of the bin `dir` with the name it had; none for what Windows
    /// does not show either: records, and items without one.
    fn item(dir: &Path, mut entry: Entry) -> Option<Entry> {
        let record = read_record(&dir.join(record_name(&entry.name)?)).ok()?;
        let origin = PathBuf::from(OsString::from_wide(&origin_in(&record)?));
        let name = origin.file_name().unwrap_or(origin.as_os_str()).to_owned();
        let mut origins = origins().lock().unwrap_or_else(PoisonError::into_inner);
        origins.insert(dir.join(&entry.name), origin);
        drop(origins);
        entry.shown = Some(Box::new(name));
        Some(entry)
    }

    /// The SID of the user this runs as, asked for once.
    fn own_sid() -> Option<&'static str> {
        static SID: OnceLock<Option<String>> = OnceLock::new();
        SID.get_or_init(|| ask_sid().ok()).as_deref()
    }

    struct Token(HANDLE);

    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: opened by OpenProcessToken in `ask_sid`; closed once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    fn ask_sid() -> windows::core::Result<String> {
        let mut token = Token(HANDLE::default());
        // SAFETY: the pseudo handle of this process, and a place for the token.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token.0) }?;
        let mut len = 0u32;
        // SAFETY: a size query, without a buffer: it "fails" and fills `len`.
        let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut len) };
        // u64s keep the buffer aligned for TOKEN_USER.
        let mut user = vec![0u64; (len as usize).div_ceil(8).max(4)];
        let place = user.as_mut_ptr().cast::<c_void>();
        // SAFETY: the buffer holds at least `len` bytes, and lives on.
        unsafe { GetTokenInformation(token.0, TokenUser, Some(place), len, &mut len) }?;
        let mut text = PWSTR::null();
        // SAFETY: the buffer starts with a TOKEN_USER whose SID is in it too.
        unsafe {
            let user = &*user.as_ptr().cast::<TOKEN_USER>();
            ConvertSidToStringSidW(user.User.Sid, &mut text)?;
        }
        // SAFETY: a NUL-terminated string, allocated for us to free once.
        let sid = unsafe { String::from_utf16_lossy(text.as_wide()) };
        // SAFETY: as above; not used after this.
        unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
        Ok(sid)
    }

    #[cfg(test)]
    #[allow(clippy::disallowed_methods)] // Test setup and checks.
    mod tests {
        use super::super::tests::record;
        use super::*;
        use windows::core::HSTRING;
        use windows::Win32::Storage::FileSystem::{
            DefineDosDeviceW, DDD_EXACT_MATCH_ON_REMOVE, DDD_REMOVE_DEFINITION,
            DEFINE_DOS_DEVICE_FLAGS,
        };

        #[test]
        fn a_bin_is_known_by_its_path() {
            let sid = own_sid().expect("a user");
            assert!(sid.starts_with("S-1-"), "{sid}");
            let bin = bin_on(Path::new(r"C:\")).unwrap();
            assert_eq!(bin_of(&bin), Some(bin.as_path()));
            assert_eq!(bin_of(&bin.join("$RABCDEF").join("x")), Some(bin.as_path()));
            let verbatim = PathBuf::from(format!(r"\\?\D:\$RECYCLE.BIN\{sid}"));
            assert_eq!(bin_of(&verbatim), Some(verbatim.as_path()));
            for no in [
                r"C:\".to_owned(),
                r"C:\$Recycle.Bin".to_owned(),
                r"C:\$Recycle.Bin\S-1-5-18".to_owned(),
                format!(r"C:\x\$Recycle.Bin\{sid}"),
                format!(r"$Recycle.Bin\{sid}"),
            ] {
                assert_eq!(bin_of(Path::new(&no)), None, "{no}");
            }
        }

        /// A bin on a drive letter of its own, which stands for a folder (as
        /// `subst` does it): not the user's.
        struct Drive(PathBuf, PathBuf);

        impl Drive {
            fn new() -> Drive {
                let root = std::env::temp_dir().join(format!("crowbar-r-{}", std::process::id()));
                fs::create_dir_all(&root).unwrap();
                let letter = ('G'..='Y')
                    .find(|l| !Path::new(&format!(r"{l}:\")).exists())
                    .expect("a free drive letter");
                let drive = Drive(PathBuf::from(format!(r"{letter}:\")), root);
                drive.define(DEFINE_DOS_DEVICE_FLAGS(0)).unwrap();
                assert!(drive.0.exists());
                drive
            }

            fn define(&self, flags: DEFINE_DOS_DEVICE_FLAGS) -> windows::core::Result<()> {
                let letter = self.0.display().to_string();
                let letter = HSTRING::from(letter.trim_end_matches('\\'));
                let root = HSTRING::from(self.1.as_os_str());
                // SAFETY: both strings are NUL-terminated and outlive the call.
                unsafe { DefineDosDeviceW(flags, &letter, &root) }
            }
        }

        impl Drop for Drive {
            fn drop(&mut self) {
                let _ = self.define(DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE);
                let _ = fs::remove_dir_all(&self.1);
            }
        }

        #[test]
        fn items_have_the_names_they_had_and_go_with_their_records() {
            let drive = Drive::new();
            let bin = bin_on(&drive.0).unwrap();
            let lister = WithBin(crate::default_lister());
            assert_eq!(lister.list_all(&bin).unwrap(), [], "not made yet");
            assert!(!has_items(&bin));
            fs::create_dir_all(bin.join("$RFOLDER").join("in")).unwrap();
            fs::write(bin.join("$IFOLDER"), record(2, r"C:\a\Holiday photos")).unwrap();
            fs::write(bin.join("$RAAAAAA.txt"), b"abc").unwrap();
            fs::write(bin.join("$IAAAAAA.txt"), record(1, r"C:\a\notes.txt")).unwrap();
            fs::write(bin.join("$RBBBBBB.txt"), b"no record").unwrap();
            fs::write(bin.join("$ICCCCCC.txt"), record(2, r"C:\a\gone.txt")).unwrap();
            fs::write(bin.join("desktop.ini"), b"").unwrap();
            let mut items = lister.list_all(&bin).unwrap();
            items.sort_by(|a, b| a.name.cmp(&b.name));
            let shown: Vec<_> = items
                .iter()
                .map(|e| (e.name.to_str().unwrap(), e.shown.as_deref().unwrap()))
                .collect();
            assert_eq!(
                shown,
                [
                    ("$RAAAAAA.txt", &OsString::from("notes.txt")),
                    ("$RFOLDER", &OsString::from("Holiday photos"))
                ]
            );
            assert_eq!(items[0].size, 3);
            let folder = bin.join("$RFOLDER");
            assert_eq!(
                listed_origin(&folder).unwrap(),
                Path::new(r"C:\a\Holiday photos")
            );
            let inside = lister.list_all(&folder).unwrap();
            assert_eq!(
                (inside[0].name.to_str(), &inside[0].shown),
                (Some("in"), &None)
            );
            let file = bin.join("$RAAAAAA.txt");
            assert_eq!(origin(&file).unwrap(), Path::new(r"C:\a\notes.txt"));
            assert!(origin(&folder.join("in")).is_err());

            // Read-only ones go too, each with its record.
            let mut locked = fs::metadata(&file).unwrap().permissions();
            locked.set_readonly(true);
            fs::set_permissions(&file, locked).unwrap();
            for item in [&file, &folder] {
                erase(item).unwrap();
                assert!(!item.exists());
                erase(item).unwrap();
            }
            assert!(!bin.join("$IAAAAAA.txt").exists() && !bin.join("$IFOLDER").exists());
            assert_eq!(lister.list_all(&bin).unwrap(), []);
            // Nothing else is ever deleted by it.
            fs::write(drive.0.join("mine.txt"), b"").unwrap();
            for no in [drive.0.join("mine.txt"), bin.clone(), drive.0.clone()] {
                assert!(erase(&no).is_err() && no.exists(), "{}", no.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record as Windows writes it.
    pub fn record(version: u64, path: &str) -> Vec<u8> {
        let mut units: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let mut out = version.to_le_bytes().to_vec();
        out.extend(1234u64.to_le_bytes());
        out.extend(133_000_000_000_000_000u64.to_le_bytes());
        if version == 1 {
            units.resize(260, 0);
        } else {
            out.extend((units.len() as u32).to_le_bytes());
        }
        out.extend(units.iter().flat_map(|c| c.to_le_bytes()));
        out
    }

    #[test]
    fn records_say_where_an_item_was() {
        let path = r"C:\Users\Zoë\Документы\a b.txt";
        for version in [1, 2] {
            let origin = origin_in(&record(version, path)).unwrap();
            assert_eq!(String::from_utf16(&origin).unwrap(), path);
        }
    }

    #[test]
    fn broken_records_are_no_records() {
        let whole = record(2, r"C:\a.txt");
        for cut in 0..whole.len() {
            assert_eq!(origin_in(&whole[..cut]), None, "{cut}");
        }
        assert_eq!(origin_in(&record(3, r"C:\a.txt")), None);
        assert_eq!(origin_in(&record(2, "")), None);
        let mut long = whole;
        long[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(origin_in(&long), None);
    }

    #[test]
    fn items_and_their_records_go_by_name() {
        let of = |name: &str| record_name(OsStr::new(name));
        assert_eq!(of("$RAB12CD.txt").as_deref(), Some("$IAB12CD.txt"));
        assert_eq!(of("$RAB12CD").as_deref(), Some("$IAB12CD"));
        for no in ["$IAB12CD.txt", "desktop.ini", "R", ""] {
            assert_eq!(of(no), None, "{no}");
        }
    }
}
