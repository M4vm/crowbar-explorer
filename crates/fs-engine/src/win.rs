//! Small helpers shared by the Windows backends.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

const BACKSLASH: u16 = b'\\' as u16;

/// `dir` as an absolute, verbatim (`\\?\`) UTF-16 path without a trailing NUL.
///
/// The verbatim prefix lifts the 260-character `MAX_PATH` limit. Paths that are
/// already verbatim (`\\?\`) or device paths (`\\.\`) are kept as they are;
/// UNC paths become `\\?\UNC\server\share\...`.
pub(crate) fn verbatim_path(dir: &Path) -> io::Result<Vec<u16>> {
    // `absolute` also turns `/` into `\` and resolves `.` and `..`, which a
    // verbatim path would otherwise pass to the filesystem untouched.
    let abs = std::path::absolute(dir)?;
    let wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
    let prefix = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let out = if wide.starts_with(&prefix(r"\\?\")) || wide.starts_with(&prefix(r"\\.\")) {
        wide
    } else if wide.starts_with(&prefix(r"\\")) {
        let mut v = prefix(r"\\?\UNC\");
        v.extend_from_slice(&wide[2..]);
        v
    } else {
        let mut v = prefix(r"\\?\");
        v.extend_from_slice(&wide);
        v
    };
    Ok(out)
}

/// `dir\*` as a NUL-terminated verbatim UTF-16 path, the pattern that matches
/// every entry of `dir` in `FindFirstFileExW`.
pub(crate) fn search_pattern(dir: &Path) -> io::Result<Vec<u16>> {
    let mut v = verbatim_path(dir)?;
    if v.last() != Some(&BACKSLASH) {
        v.push(BACKSLASH);
    }
    v.extend_from_slice(&[b'*' as u16, 0]);
    Ok(v)
}

/// True for a reparse point that links to another name (symlink, junction, WSL
/// symlink...): `IsReparseTagNameSurrogate`. Cloud placeholders (OneDrive) are
/// reparse points too, but not name surrogates, so they are not links.
pub(crate) fn is_link(attributes: u32, reparse_tag: u32) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const NAME_SURROGATE_BIT: u32 = 0x2000_0000;
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && reparse_tag & NAME_SURROGATE_BIT != 0
}

/// Converts a `FILETIME` value (100 ns ticks since 1601-01-01 UTC) to `SystemTime`.
/// Zero means "not set" and gives `None`.
pub(crate) fn filetime_to_system_time(ticks: u64) -> Option<SystemTime> {
    const TICKS_PER_SEC: u64 = 10_000_000;
    /// Ticks from 1601-01-01 to 1970-01-01.
    const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    if ticks == 0 {
        return None;
    }
    let to_duration = |t: u64| Duration::new(t / TICKS_PER_SEC, (t % TICKS_PER_SEC) as u32 * 100);
    if ticks >= UNIX_EPOCH_TICKS {
        SystemTime::UNIX_EPOCH.checked_add(to_duration(ticks - UNIX_EPOCH_TICKS))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(to_duration(UNIX_EPOCH_TICKS - ticks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn verbatim_prefixes() {
        assert_eq!(
            verbatim_path(Path::new(r"C:\a\b")).unwrap(),
            wide(r"\\?\C:\a\b")
        );
        assert_eq!(
            verbatim_path(Path::new("C:/a/./b/../c")).unwrap(),
            wide(r"\\?\C:\a\c")
        );
        assert_eq!(
            verbatim_path(Path::new(r"\\server\share\x")).unwrap(),
            wide(r"\\?\UNC\server\share\x")
        );
        assert_eq!(
            verbatim_path(Path::new(r"\\?\D:\x")).unwrap(),
            wide(r"\\?\D:\x")
        );
        assert!(verbatim_path(Path::new("relative"))
            .unwrap()
            .starts_with(&wide(r"\\?\")));
    }

    #[test]
    fn search_pattern_has_one_separator_and_nul() {
        assert_eq!(
            search_pattern(Path::new(r"C:\")).unwrap(),
            wide("\\\\?\\C:\\*\0")
        );
        assert_eq!(
            search_pattern(Path::new(r"C:\a")).unwrap(),
            wide("\\\\?\\C:\\a\\*\0")
        );
    }

    #[test]
    fn link_tags() {
        const REPARSE: u32 = 0x400;
        const SYMLINK: u32 = 0xA000_000C;
        const MOUNT_POINT: u32 = 0xA000_0003;
        const CLOUD: u32 = 0x9000_001A;
        assert!(is_link(REPARSE, SYMLINK));
        assert!(is_link(REPARSE | 0x10, MOUNT_POINT));
        assert!(!is_link(REPARSE, CLOUD));
        // The tag only counts when the reparse attribute is set.
        assert!(!is_link(0x10, MOUNT_POINT));
    }

    #[test]
    fn filetime_conversion() {
        assert_eq!(filetime_to_system_time(0), None);
        assert_eq!(
            filetime_to_system_time(116_444_736_000_000_000),
            Some(SystemTime::UNIX_EPOCH)
        );
        // 2001-09-09 01:46:40.0000001 UTC = 1_000_000_000 s + 100 ns after the Unix epoch.
        assert_eq!(
            filetime_to_system_time(116_444_736_000_000_000 + 10_000_000_000_000_001),
            Some(SystemTime::UNIX_EPOCH + Duration::new(1_000_000_000, 100))
        );
        // Before 1970 still works.
        assert_eq!(
            filetime_to_system_time(116_444_736_000_000_000 - 10_000_000),
            Some(SystemTime::UNIX_EPOCH - Duration::from_secs(1))
        );
    }
}
