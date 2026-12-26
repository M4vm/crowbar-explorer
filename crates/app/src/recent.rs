//! "Recent changes" for the nav pane: files changed lately on every drive,
//! from the index's change journal. Asked again every few seconds while the
//! list is shown in the window being used, off the UI thread (a frame is drawn
//! only when it changed: [`crate::asking`]); nothing without an index.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::asking::{Asking, Round, Said};
use crate::search::{Searcher, Source};

/// How often the list is asked for.
const REFRESH: Duration = Duration::from_secs(5);
/// How often the list is drawn again for its ages ("5 min").
const AGES: Duration = Duration::from_secs(30);
/// How many the nav pane shows.
pub const SHOWN: u32 = 8;

/// A file changed lately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recent {
    pub path: PathBuf,
    /// 100 ns units since 1601 (a `FILETIME`).
    pub time: i64,
}

#[derive(Default)]
pub struct RecentWatch {
    /// None before the first answer.
    items: Option<Vec<Recent>>,
    asking: Option<Asking<Vec<Recent>>>,
    next: Option<Instant>,
}

impl RecentWatch {
    /// Call once per frame: takes an answer, asks again when due. Only while
    /// the list is `shown`; one there already waits until the window is used
    /// again (which draws a frame).
    pub fn step(&mut self, searcher: &Searcher, shown: bool, ctx: &egui::Context, now: Instant) {
        let focused = ctx.input(|i| i.focused);
        if shown && focused && !self.items().is_empty() {
            ctx.request_repaint_after(AGES);
        }
        if self
            .asking
            .as_ref()
            .is_some_and(|a| !shown && a.is_resting())
        {
            self.asking = None;
        }
        if let Some(asking) = &self.asking {
            match asking.take() {
                Some(Said::News(items)) => {
                    self.items = Some(items);
                    self.next = Some(now + REFRESH);
                }
                Some(Said::Paused) => self.next = None,
                None => return,
            }
            self.asking = None;
        }
        if !matches!(searcher.source(), Source::Helper | Source::InProcess) {
            return;
        }
        let needed = self.items.is_none();
        if !shown || (!needed && !focused) {
            return;
        }
        let first = self.next.map(|due| due.saturating_duration_since(now));
        let (asker, before) = (searcher.asker(), self.items.clone());
        self.asking = Asking::start(
            "crowbar-recent-watch",
            ctx,
            first.unwrap_or_default(),
            needed,
            move || match asker.recent_changes(SHOWN) {
                Ok(items) => {
                    let items = items.into_iter();
                    let items: Vec<_> = items.map(|(path, time)| Recent { path, time }).collect();
                    if before.as_ref() == Some(&items) {
                        return Round::Again(REFRESH);
                    }
                    Round::News(items)
                }
                _ => Round::Again(REFRESH),
            },
        );
    }

    pub fn items(&self) -> &[Recent] {
        self.items.as_deref().unwrap_or_default()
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

    /// One frame at `now`, and whether the list is asked for in it.
    fn asks(watch: &mut RecentWatch, shown: bool, focused: bool, now: Instant) -> bool {
        let searcher = Searcher::played(Source::Helper);
        let input = egui::RawInput {
            focused,
            ..Default::default()
        };
        let mut out = egui::Context::default().run_ui(input, |ui| {
            watch.step(&searcher, shown, ui.ctx(), now);
        });
        out.textures_delta.clear();
        watch.asking.is_some()
    }

    /// Lets `watch` find `items` as its answer.
    fn answer(watch: &mut RecentWatch, items: Vec<Recent>) {
        let ctx = egui::Context::default();
        let news = move || Round::News(items.clone());
        watch.asking = Asking::start("test-recent", &ctx, Duration::ZERO, true, news);
        let t = Instant::now();
        while !watch.asking.as_ref().unwrap().is_over() {
            assert!(t.elapsed() < Duration::from_secs(20), "no answer");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn asked_for_only_while_it_is_looked_at() {
        let mut watch = RecentWatch::default();
        let t0 = Instant::now();
        assert!(!asks(&mut watch, false, true, t0), "folded");
        assert!(asks(&mut watch, true, false, t0), "the first list comes");
        let one = Recent {
            path: "/a".into(),
            time: 1,
        };
        answer(&mut watch, vec![one]);
        assert!(asks(&mut watch, true, true, t0), "and is kept current");
        assert_eq!(watch.items().len(), 1);
        // An answer that comes once it is folded is kept, and it ends.
        answer(&mut watch, Vec::new());
        assert!(!asks(&mut watch, false, true, t0));
        assert!(watch.items().is_empty());
        assert!(!asks(&mut watch, true, false, t0), "a window behind");
        assert!(asks(&mut watch, true, true, t0), "used again");
    }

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
