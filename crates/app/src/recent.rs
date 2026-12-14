//! "Recent changes" for the nav pane: files changed lately on every drive,
//! from the index's change journal. Asked again every few seconds, off the
//! UI thread; nothing without an index.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Receiver;

use crate::search::{Searcher, Source};

/// How often the list is asked for.
const REFRESH: Duration = Duration::from_secs(5);
/// How many the nav pane shows.
pub const SHOWN: u32 = 8;

/// A file changed lately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recent {
    pub path: PathBuf,
    /// 100 ns units since 1601 (a `FILETIME`).
    pub time: i64,
}

/// The index's answer: (path, change time) newest first, or why not.
type Answer = Result<Vec<(PathBuf, i64)>, String>;

#[derive(Default)]
pub struct RecentWatch {
    items: Vec<Recent>,
    asking: Option<Receiver<Answer>>,
    next: Option<Instant>,
}

impl RecentWatch {
    /// Call once per frame: takes an answer, asks again when due.
    pub fn step(&mut self, searcher: &Searcher, ctx: &egui::Context, now: Instant) {
        if let Some(asking) = &self.asking {
            match asking.try_recv() {
                Ok(answer) => {
                    if let Ok(items) = answer {
                        self.items = items
                            .into_iter()
                            .map(|(path, time)| Recent { path, time })
                            .collect();
                    }
                    self.asking = None;
                    self.next = Some(now + REFRESH);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => return,
                Err(crossbeam_channel::TryRecvError::Disconnected) => self.asking = None,
            }
        }
        if !matches!(searcher.source(), Source::Helper | Source::InProcess) {
            return;
        }
        let due = self.next.unwrap_or(now);
        if now < due {
            ctx.request_repaint_after(due - now);
            return;
        }
        let notify = ctx.clone();
        self.asking = Some(searcher.recent_changes(SHOWN, move || notify.request_repaint()));
    }

    pub fn items(&self) -> &[Recent] {
        &self.items
    }
}

/// 100 ns units from 1601 to 1970.
const FILETIME_UNIX: i64 = 116_444_736_000_000_000;

/// How long ago `time` (a `FILETIME`) was, short: "now", "5 min", "3 h",
/// "2 d".
pub fn ago(time: i64, now: SystemTime) -> String {
    let now = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let then = (time - FILETIME_UNIX) / 10_000_000;
    let secs = (now - then).max(0);
    match secs {
        0..60 => "now".into(),
        60..3_600 => format!("{} min", secs / 60),
        3_600..86_400 => format!("{} h", secs / 3_600),
        _ => format!("{} d", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_short() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let at = |secs_ago: i64| FILETIME_UNIX + (1_800_000_000 - secs_ago) * 10_000_000;
        assert_eq!(ago(at(5), now), "now");
        assert_eq!(ago(at(-30), now), "now", "a clock a bit ahead");
        assert_eq!(ago(at(300), now), "5 min");
        assert_eq!(ago(at(3 * 3600 + 5), now), "3 h");
        assert_eq!(ago(at(2 * 86_400), now), "2 d");
    }
}
