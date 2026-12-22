//! Dates in the user's time zone, written the way their language does
//! (`LC_TIME`), for Linux.

use std::ffi::{CStr, CString};
use std::sync::OnceLock;
use std::time::SystemTime;

/// `t` in the computer's time zone, as it was on that day (summer or winter
/// time): year, month, day, hour, minute. The first call reads the zone's
/// file; later ones only compute.
pub fn local_time(t: SystemTime) -> Option<[i32; 5]> {
    let tm = local(t)?;
    Some([
        tm.tm_year.checked_add(1900)?,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
    ])
}

fn local(t: SystemTime) -> Option<libc::tm> {
    // Whole seconds, rounded down also before 1970.
    let secs = match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok()?,
        Err(e) => {
            let d = e.duration();
            -i64::try_from(d.as_secs()).ok()? - i64::from(d.subsec_nanos() > 0)
        }
    };
    let secs = libc::time_t::try_from(secs).ok()?;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: a live time, and room for the one struct it fills; the call
    // is thread-safe.
    if unsafe { libc::localtime_r(&secs, tm.as_mut_ptr()) }.is_null() {
        return None; // a year that does not fit
    }
    // SAFETY: filled in, as the call succeeded.
    Some(unsafe { tm.assume_init() })
}

/// `t` as the user's desktop writes it: "21/12/2026 07:58" in Britain,
/// "12/21/2026 07:58 AM" in the United States, `2026-12-21 07:58` where no
/// language is set.
pub fn local_date_time(t: SystemTime) -> Option<String> {
    let f = users();
    f.write(&f.pattern, &local(t)?)
}

/// `t`'s day in full: "Tuesday, 22 December 2026", or "Tuesday, December 22,
/// 2026" where the month comes first.
pub fn long_date(t: SystemTime) -> Option<String> {
    let f = users();
    f.write(
        if f.month_first {
            c"%A, %B %-d, %Y"
        } else {
            c"%A, %-d %B %Y"
        },
        &local(t)?,
    )
}

/// `t`'s time of day: "15:47", "03:47 PM", with the seconds if asked.
pub fn time_of_day(t: SystemTime, seconds: bool) -> Option<String> {
    let f = users();
    let pattern = match (f.twelve, seconds) {
        (true, true) => c"%I:%M:%S %p",
        (true, false) => c"%I:%M %p",
        (false, true) => c"%H:%M:%S",
        (false, false) => c"%H:%M",
    };
    f.write(pattern, &local(t)?)
}

/// The user's language's.
fn users() -> &'static Format {
    static USERS: OnceLock<Format> = OnceLock::new();
    USERS.get_or_init(|| Format::of(c""))
}

/// How a language writes a date and a time.
struct Format {
    /// Null: plain ISO dates.
    locale: libc::locale_t,
    pattern: CString,
    /// December 22, not 22 December.
    month_first: bool,
    /// A 12-hour clock.
    twelve: bool,
}

// SAFETY: the locale is never changed or freed once made, and libc's `_l`
// functions only read it.
unsafe impl Send for Format {}
// SAFETY: as above.
unsafe impl Sync for Format {}

impl Format {
    /// Of the locale called `name`; "" is the one the environment names.
    fn of(name: &CStr) -> Format {
        let iso = || Format {
            locale: std::ptr::null_mut(),
            pattern: c"%Y-%m-%d %H:%M".to_owned(),
            month_first: false,
            twelve: false,
        };
        // SAFETY: a NUL-terminated name and no base; null when unknown.
        let locale =
            unsafe { libc::newlocale(libc::LC_ALL_MASK, name.as_ptr(), std::ptr::null_mut()) };
        if locale.is_null() {
            return iso();
        }
        let ask = |item| {
            // SAFETY: a valid locale; the string it returns lives as long.
            let text = unsafe { CStr::from_ptr(nl_langinfo_l(item, locale)) };
            text.to_str().unwrap_or_default().to_owned()
        };
        let (date, time) = (ask(libc::D_FMT), ask(libc::T_FMT));
        match CString::new(pattern(&date, &time)) {
            // Month first with a short year is what "no language" (C) says.
            Ok(pattern) if !date.is_empty() && !is_plain(name) => Format {
                locale,
                pattern,
                month_first: month_first(&date),
                twelve: is_twelve(&time),
            },
            _ => {
                // SAFETY: made above and not used after this.
                unsafe { libc::freelocale(locale) };
                iso()
            }
        }
    }

    fn write(&self, pattern: &CStr, tm: &libc::tm) -> Option<String> {
        let mut out = [0u8; 128];
        let (at, max) = (out.as_mut_ptr().cast(), out.len());
        // SAFETY: room for `max` bytes, a NUL-terminated pattern, a filled
        // time, and a locale that lives as long as `self`.
        let n = unsafe {
            if self.locale.is_null() {
                libc::strftime(at, max, pattern.as_ptr(), tm)
            } else {
                libc::strftime_l(at, max, pattern.as_ptr(), tm, self.locale)
            }
        };
        let text = std::str::from_utf8(out.get(..n)?).ok()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}

extern "C" {
    // In glibc and musl, but not in the libc crate for Linux.
    fn nl_langinfo_l(item: libc::nl_item, locale: libc::locale_t) -> *mut libc::c_char;
}

/// The date with a whole year, then hours and minutes, on a 12-hour clock
/// where the language uses one.
fn pattern(date: &str, time: &str) -> String {
    let date = date.replace("%y", "%Y").replace("%D", "%m/%d/%Y");
    let time = if is_twelve(time) { "%I:%M %p" } else { "%H:%M" };
    format!("{date} {time}")
}

/// Whether a language's time is on a 12-hour clock.
fn is_twelve(time: &str) -> bool {
    ["%p", "%P", "%r", "%I", "%l"]
        .iter()
        .any(|c| time.contains(c))
}

/// Whether a language's date has the month, then the day, then the year.
fn month_first(date: &str) -> bool {
    let date = date.replace("%D", "%m/%d/%y").replace("%-", "%");
    let at = |codes: [&str; 2]| codes.iter().find_map(|c| date.find(c));
    matches!((at(["%m", "%b"]), at(["%d", "%e"]), at(["%y", "%Y"])),
        (Some(m), Some(d), Some(y)) if m < d && d < y)
}

/// Whether `name` ("" for the environment's) is no language at all.
fn is_plain(name: &CStr) -> bool {
    let name = if name.is_empty() {
        ["LC_ALL", "LC_TIME", "LANG"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find(|v| !v.is_empty())
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        name.to_string_lossy().into_owned()
    };
    matches!(name.split('.').next(), Some("" | "C" | "POSIX"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn written(name: &CStr, t: SystemTime) -> Option<String> {
        let f = Format::of(name);
        f.write(&f.pattern, &local(t).unwrap())
    }

    #[test]
    fn long_dates_put_the_month_where_the_language_does() {
        assert!(month_first("%m/%d/%Y") && month_first("%D"));
        assert!(!month_first("%d/%m/%y") && !month_first("%Y-%m-%d"));
        assert!(is_twelve("%r") && !is_twelve("%T"));
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_998_980);
        assert!(long_date(t).unwrap().contains("2026"));
        let time = |seconds| time_of_day(t, seconds).unwrap();
        assert_eq!(time(true).matches(':').count(), 2);
        assert_eq!(time(false).matches(':').count(), 1);
    }

    #[test]
    fn dates_have_whole_years_and_no_seconds() {
        assert_eq!(pattern("%d/%m/%y", "%T"), "%d/%m/%Y %H:%M");
        assert_eq!(pattern("%m/%d/%Y", "%r"), "%m/%d/%Y %I:%M %p");
        assert_eq!(pattern("%D", "%I:%M:%S %p"), "%m/%d/%Y %I:%M %p");
    }

    #[test]
    fn a_missing_language_gives_iso_dates() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_998_980);
        let [y, m, d, hour, minute] = local_time(t).unwrap();
        let iso = format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}");
        for name in [c"C", c"POSIX", c"C.UTF-8", c"xx_NOWHERE.UTF-8"] {
            let written = written(name, t);
            assert_eq!(written.as_deref(), Some(iso.as_str()), "{name:?}");
        }
        // The languages this computer has.
        for name in [c"en_GB.UTF-8", c"en_US.UTF-8", c"de_DE.UTF-8"] {
            let written = written(name, t).unwrap();
            assert!(written.contains("2026"), "{name:?}: {written}");
        }
    }

    /// The same as `date` says, in winter, in summer and before 1970.
    #[test]
    fn local_times_are_the_ones_date_gives() {
        for secs in [1_796_998_980i64, 1_781_100_000, 0, -86_400] {
            let out = std::process::Command::new("date")
                .args(["-d", &format!("@{secs}"), "+%Y-%-m-%-d %-H:%-M"])
                .output()
                .unwrap();
            let far = Duration::from_secs(secs.unsigned_abs());
            let t = if secs < 0 {
                SystemTime::UNIX_EPOCH - far
            } else {
                SystemTime::UNIX_EPOCH + far
            };
            let [y, m, d, hour, minute] = local_time(t).unwrap();
            let want = String::from_utf8(out.stdout).unwrap();
            assert_eq!(
                format!("{y}-{m}-{d} {hour}:{minute}"),
                want.trim(),
                "{secs}"
            );
        }
    }
}
