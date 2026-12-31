//! Display strings for the details view. Pure functions: no disk access.

use crowbar_fs_engine::Entry;
use std::path::Path;
use std::time::SystemTime;

/// A folder's total, short: KB up to a megabyte (like files), then MB, GB
/// and TB with three significant digits ("8.42 GB", "227 GB").
pub fn total(bytes: u64) -> String {
    const UNITS: [&str; 3] = ["MB", "GB", "TB"];
    if bytes < 1 << 20 {
        return format!("{} KB", thousands(bytes.div_ceil(1024)));
    }
    let mut value = bytes as f64 / (1u64 << 20) as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let digits = if value >= 100.0 {
        0
    } else if value >= 10.0 {
        1
    } else {
        2
    };
    format!("{value:.digits$} {}", UNITS[unit])
}

/// The longest name in a line that says something else too.
const LONG_NAME: usize = 40;

/// `name`, its middle cut out if it is long: how it starts and its extension
/// are what tells it from others. For a line with more to say after it.
pub fn short_name(name: &str) -> String {
    const END: usize = 12;
    let count = name.chars().count();
    if count <= LONG_NAME {
        return name.to_owned();
    }
    let start: String = name.chars().take(LONG_NAME - END - 1).collect();
    let end: String = name.chars().skip(count - END).collect();
    format!("{}\u{2026}{}", start.trim_end(), end.trim_start())
}

/// `1234567` -> `"1,234,567"`.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Type column: "File folder", "PNG File", or "File" when there is no extension.
/// Explorer calls links to folders "File folder" too; Linux has many of them.
/// (Explorer's own type names come from the registry through the shell: Phase 3.)
pub fn type_name(entry: &Entry) -> String {
    if entry.is_dir {
        let link = entry.link && cfg!(not(windows));
        return if link {
            "Link to folder"
        } else {
            "File folder"
        }
        .into();
    }
    match Path::new(crate::search::shown(entry)).extension() {
        Some(ext) if !ext.is_empty() => {
            format!("{} File", ext.to_string_lossy().to_uppercase())
        }
        _ => "File".into(),
    }
}

/// A time as the details view shows it.
#[cfg_attr(windows, allow(dead_code))] // Only Linux's Properties use it.
pub fn date_time(t: SystemTime) -> String {
    local_date_time(t)
}

/// Date modified in local time, in the user's short date and time format.
pub fn modified(entry: &Entry) -> String {
    entry.modified.map(local_date_time).unwrap_or_default()
}

/// How far the user's clocks are ahead of UTC at a time, both in seconds
/// (since 1970); 0 if that cannot be told.
pub fn local_offset(at: i64) -> i64 {
    let far = std::time::Duration::from_secs(at.unsigned_abs());
    let t = if at < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(far)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(far)
    };
    let Some([year, month, day, hour, minute]) = t.and_then(local_time) else {
        return 0;
    };
    let days = crowbar_index::filter::days_to(year.into(), month.into(), day.into());
    let local = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60;
    local - at.div_euclid(60) * 60
}

/// Year, month, day, hour, minute in the user's time zone.
#[cfg(windows)]
fn local_time(t: SystemTime) -> Option<[i32; 5]> {
    let t = win::local_time(t)?;
    Some([t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute].map(i32::from))
}

#[cfg(target_os = "linux")]
fn local_time(t: SystemTime) -> Option<[i32; 5]> {
    crowbar_fs_engine::local_time(t)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn local_time(_: SystemTime) -> Option<[i32; 5]> {
    None
}

#[cfg(windows)]
fn local_date_time(t: SystemTime) -> String {
    win::local_date_time(t).unwrap_or_else(|| utc_date_time(t))
}

#[cfg(target_os = "linux")]
fn local_date_time(t: SystemTime) -> String {
    crowbar_fs_engine::local_date_time(t).unwrap_or_else(|| utc_date_time(t))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn local_date_time(t: SystemTime) -> String {
    utc_date_time(t)
}

/// Fallback: `2026-12-11 14:03 UTC`.
fn utc_date_time(t: SystemTime) -> String {
    let secs = match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(windows)]
mod win {
    use std::time::SystemTime;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::Globalization::{
        GetDateFormatEx, GetTimeFormatEx, DATE_SHORTDATE, TIME_NOSECONDS,
    };
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    /// Ticks from 1601-01-01 to 1970-01-01, in 100 ns units.
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;

    pub fn local_time(t: SystemTime) -> Option<SYSTEMTIME> {
        let nanos = match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        let ticks = u64::try_from(UNIX_EPOCH_TICKS + nanos / 100).ok()?;
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        // SAFETY: both pointers refer to live, properly typed locals for the
        // duration of the calls. A null time zone means the active one.
        unsafe {
            FileTimeToSystemTime(&ft, &mut utc).ok()?;
            SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
        }
        Some(local)
    }

    pub fn local_date_time(t: SystemTime) -> Option<String> {
        let local = local_time(t)?;
        let mut date = [0u16; 64];
        let mut time = [0u16; 64];
        // SAFETY: `local` is a valid SYSTEMTIME; the output slices are writable
        // and their lengths are passed with them. Null locale = user default.
        let (date_len, time_len) = unsafe {
            (
                GetDateFormatEx(
                    PCWSTR::null(),
                    DATE_SHORTDATE,
                    Some(&local),
                    PCWSTR::null(),
                    Some(&mut date),
                    PCWSTR::null(),
                ),
                GetTimeFormatEx(
                    PCWSTR::null(),
                    TIME_NOSECONDS,
                    Some(&local),
                    PCWSTR::null(),
                    Some(&mut time),
                ),
            )
        };
        // The returned lengths include the terminating NUL; 0 means failure.
        let text = |buf: &[u16], len: i32| {
            let len = usize::try_from(len).ok()?.checked_sub(1)?;
            Some(String::from_utf16_lossy(buf.get(..len)?))
        };
        Some(format!(
            "{} {}",
            text(&date, date_len)?,
            text(&time, time_len)?
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn long_names_keep_their_start_and_extension() {
        assert_eq!(short_name("photos.zip"), "photos.zip");
        let forty = "\u{17e}".repeat(40);
        assert_eq!(short_name(&forty), forty);
        let long = format!("{}-final.tar.gz", "\u{17e}".repeat(100));
        let short = short_name(&long);
        assert_eq!(short.chars().count(), 40);
        assert!(short.starts_with("\u{17e}\u{17e}") && short.ends_with("\u{2026}final.tar.gz"));
    }

    #[test]
    fn local_offsets_are_whole_quarters_of_an_hour() {
        for at in [0, 59, 1_781_100_000, 1_796_998_981, -86_401] {
            let offset = local_offset(at);
            assert!(offset % 900 == 0 && offset.abs() <= 14 * 3600, "{offset}");
        }
        assert_eq!(local_offset(i64::MIN), 0);
        assert_eq!(local_offset(i64::MAX), 0);
    }

    fn file(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            is_dir: false,
            size,
            modified: None,
            hidden: false,
            link: false,
            cloud: false,
            shown: None,
        }
    }

    #[test]
    fn folder_totals_are_short() {
        assert_eq!(total(0), "0 KB");
        assert_eq!(total(1), "1 KB");
        assert_eq!(total(1_048_575), "1,024 KB");
        assert_eq!(total(1 << 20), "1.00 MB");
        assert_eq!(total(15 << 20), "15.0 MB");
        assert_eq!(total(999 << 20), "999 MB");
        // Past 999 MB the next unit takes over: no four-digit MB.
        assert_eq!(total(1000 << 20), "0.98 GB");
        assert_eq!(total(227 << 30), "227 GB");
        assert_eq!(total(5 << 40), "5.00 TB");
        assert_eq!(total(u64::MAX), "16777216 TB");
    }

    #[test]
    fn thousands_separators() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn types_from_extension() {
        assert_eq!(type_name(&file("photo.png", 1)), "PNG File");
        assert_eq!(type_name(&file("archive.tar.gz", 1)), "GZ File");
        assert_eq!(type_name(&file("Makefile", 1)), "File");
        assert_eq!(type_name(&file(".gitignore", 1)), "File");
        let dir = Entry {
            is_dir: true,
            ..file("src.d", 0)
        };
        assert_eq!(type_name(&dir), "File folder");
        #[cfg(not(windows))]
        assert_eq!(type_name(&Entry { link: true, ..dir }), "Link to folder");
    }

    #[test]
    fn utc_fallback_dates() {
        assert_eq!(
            utc_date_time(SystemTime::UNIX_EPOCH),
            "1970-01-01 00:00 UTC"
        );
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_998_980); // 2026-12-11 14:23
        assert_eq!(utc_date_time(t), "2026-12-11 14:23 UTC");
        let before = SystemTime::UNIX_EPOCH - Duration::from_secs(86_400);
        assert_eq!(utc_date_time(before), "1969-12-31 00:00 UTC");
    }

    #[cfg(windows)]
    #[test]
    fn local_dates_format_on_windows() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_998_980);
        let s = win::local_date_time(t).unwrap();
        // Locale-dependent, but it always contains the year and a time.
        assert!(s.contains("2026"), "{s}");
        assert!(s.contains(':') || s.contains('.'), "{s}");
    }
}
