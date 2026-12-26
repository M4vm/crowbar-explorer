//! When to re-list the open folder after the watcher reported a change.

use std::time::{Duration, Instant};

/// Changes are gathered for this long before the folder is re-listed.
pub const DEBOUNCE: Duration = Duration::from_millis(150);

/// After a refresh the folder rests for this many times what it took: a
/// folder that never stops changing costs about a tenth of a core.
const REST: u32 = 10;

/// The longest rest, however slow the folder is to list.
const MAX_REST: Duration = Duration::from_secs(5);

/// Decides when the next background refresh starts.
///
/// The delay counts from the *first* change of a burst, not the last, so a
/// folder that never stops changing (a log file being written) still
/// refreshes instead of never: every [`DEBOUNCE`], or less often when
/// refreshing it takes long (see [`REST`]). What the user does is not held
/// back by the rest.
///
/// A hidden folder only keeps that it changed, and refreshes at once when it
/// is shown again.
#[derive(Debug, Default)]
pub struct RefreshTimer {
    due: Option<Instant>,
    /// When the last refresh started, and until when the folder rests.
    started: Option<Instant>,
    rest: Option<Instant>,
    /// The next refresh does not wait for the rest to end.
    skip_rest: bool,
    hidden: bool,
}

impl RefreshTimer {
    /// The folder changed, at `at` or a little later.
    pub fn changed(&mut self, at: Instant) {
        self.due.get_or_insert(at + DEBOUNCE);
    }

    /// The user changed the folder: gathered as ever, but no rest.
    pub fn changed_by_user(&mut self, now: Instant) {
        self.changed(now);
        self.skip_rest = true;
    }

    /// The next change shows without a rest: one the user made may be on its
    /// way, or the window is looked at again.
    pub fn skip_rest(&mut self) {
        self.skip_rest = true;
    }

    /// Refresh as soon as possible (F5, or a change that may have been missed).
    pub fn now(&mut self, now: Instant) {
        self.due = Some(self.due.map_or(now, |due| due.min(now)));
        self.skip_rest = true;
    }

    /// Whether the folder is on screen from now on. True if it just came
    /// back and had changed: it refreshes at once.
    pub fn set_shown(&mut self, shown: bool, now: Instant) -> bool {
        let was_hidden = std::mem::replace(&mut self.hidden, !shown);
        let changed = was_hidden && shown && self.due.is_some();
        if changed {
            self.now(now);
        }
        changed
    }

    /// A change waits for the folder to be shown again.
    pub fn is_held(&self) -> bool {
        self.hidden && self.due.is_some()
    }

    /// When the next refresh starts, if one is wanted.
    fn next(&self) -> Option<Instant> {
        let due = self.due.filter(|_| !self.hidden)?;
        let rest = self.rest.filter(|_| !self.skip_rest);
        Some(rest.map_or(due, |rest| due.max(rest)))
    }

    /// True if a refresh should start now. Never while one is still `busy`:
    /// it stays due and starts once that one has been swapped in.
    pub fn take_due(&mut self, now: Instant, busy: bool) -> bool {
        if busy || self.next().is_none_or(|next| next > now) {
            return false;
        }
        self.due = None;
        self.skip_rest = false;
        self.started = Some(now);
        self.rest = Some(now + DEBOUNCE);
        true
    }

    /// The refresh is over: its list was swapped in at `now`.
    pub fn done(&mut self, now: Instant) {
        if let Some(started) = self.started.take() {
            let took = now.saturating_duration_since(started);
            let rest = now + took.saturating_mul(REST).min(MAX_REST);
            self.rest = self.rest.max(Some(rest));
        }
    }

    /// How long until a refresh is due, so the UI can wake up for it.
    pub fn due_in(&self, now: Instant) -> Option<Duration> {
        self.next().map(|next| next.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A timer whose last refresh started at `t0` and took `took`.
    fn refreshed(t0: Instant, took: Duration) -> RefreshTimer {
        let mut r = RefreshTimer::default();
        r.now(t0);
        assert!(r.take_due(t0, false));
        r.done(t0 + took);
        r
    }

    #[test]
    fn bursts_wait_from_the_first_change() {
        let t0 = Instant::now();
        let mut r = RefreshTimer::default();
        assert!(!r.take_due(t0, false), "nothing changed");
        r.changed(t0);
        r.changed(t0 + Duration::from_millis(100));
        assert_eq!(r.due_in(t0), Some(DEBOUNCE));
        assert!(!r.take_due(t0 + Duration::from_millis(149), false));
        assert!(
            r.take_due(t0 + DEBOUNCE, false),
            "150 ms after the first change"
        );
        assert!(!r.take_due(t0 + DEBOUNCE, false), "taken once");
        assert_eq!(r.due_in(t0), None);
    }

    #[test]
    fn a_busy_refresh_defers_the_next_one() {
        let t0 = Instant::now();
        let mut r = RefreshTimer::default();
        r.changed(t0);
        let later = t0 + Duration::from_secs(1);
        assert!(!r.take_due(later, true), "one refresh at a time");
        assert!(r.take_due(later, false), "starts once the busy one is done");
    }

    #[test]
    fn now_is_immediate_and_never_later() {
        let t0 = Instant::now();
        let mut r = RefreshTimer::default();
        r.changed(t0);
        r.now(t0 + Duration::from_millis(10));
        assert!(r.take_due(t0 + Duration::from_millis(10), false));
        r.now(t0);
        r.changed(t0 + Duration::from_millis(1));
        assert!(r.take_due(t0, false), "a later change does not delay F5");
    }

    #[test]
    fn a_folder_rests_ten_times_what_its_refresh_took() {
        let t0 = Instant::now();
        let mut r = RefreshTimer::default();
        r.changed(t0);
        let start = t0 + DEBOUNCE;
        assert!(r.take_due(start, false));
        // Changed while the list was on its way: not lost, only later.
        r.changed(start + ms(20));
        let end = start + ms(40);
        r.done(end);
        assert_eq!(r.due_in(end), Some(ms(400)));
        assert!(!r.take_due(end + ms(399), false));
        assert!(r.take_due(end + ms(400), false), "the last change shows");
        assert_eq!(r.due_in(end + ms(400)), None);
    }

    #[test]
    fn a_rested_folder_is_as_quick_as_ever() {
        let t0 = Instant::now();
        let mut r = refreshed(t0, ms(40));
        let later = t0 + ms(5_000);
        r.changed(later);
        assert_eq!(r.due_in(later), Some(DEBOUNCE));
    }

    #[test]
    fn rests_are_never_shorter_than_the_gathering_nor_endless() {
        let t0 = Instant::now();
        // Listed in a moment, and told of a change from before that.
        let mut r = refreshed(t0, ms(1));
        r.changed(t0 - ms(100));
        assert_eq!(r.due_in(t0), Some(DEBOUNCE));
        let end = t0 + ms(60_000);
        let mut r = refreshed(t0, ms(60_000));
        r.changed(end);
        assert_eq!(r.due_in(end), Some(MAX_REST));
    }

    #[test]
    fn the_user_does_not_wait_for_the_rest() {
        let t0 = Instant::now();
        let end = t0 + ms(300);
        // F5, also with a change waiting.
        let mut r = refreshed(t0, ms(300));
        r.changed(end);
        r.now(end + ms(10));
        assert!(r.take_due(end + ms(10), false));
        // An operation of the user's.
        let mut r = refreshed(t0, ms(300));
        r.changed_by_user(end);
        assert_eq!(r.due_in(end), Some(DEBOUNCE));
        // One that ends while a refresh runs.
        assert!(r.take_due(end + DEBOUNCE, false));
        r.changed_by_user(end + ms(200));
        r.done(end + ms(450));
        assert!(r.take_due(end + ms(450), false));
        // One in the other pane's folder, whose change is told after it ended.
        let mut r = refreshed(t0, ms(300));
        r.skip_rest();
        assert_eq!(r.due_in(end), None, "nothing changed yet");
        r.changed(end);
        assert_eq!(r.due_in(end), Some(DEBOUNCE));
        // Only once: the next change waits again.
        assert!(r.take_due(end + DEBOUNCE, false));
        r.done(end + DEBOUNCE + ms(300));
        r.changed(end + DEBOUNCE + ms(300));
        assert_eq!(r.due_in(end + DEBOUNCE + ms(300)), Some(ms(3_000)));
    }

    #[test]
    fn a_hidden_folder_refreshes_when_it_is_shown() {
        let t0 = Instant::now();
        let mut r = refreshed(t0, ms(300));
        assert!(!r.set_shown(false, t0 + ms(300)));
        assert!(!r.is_held(), "nothing changed yet");
        r.changed(t0 + ms(310));
        assert!(r.is_held());
        let later = t0 + ms(60_000);
        assert!(!r.take_due(later, false), "not while hidden");
        assert_eq!(r.due_in(later), None, "and nothing to wake up for");
        assert!(!r.set_shown(false, later));
        assert!(r.set_shown(true, later));
        assert!(!r.is_held());
        assert!(r.take_due(later, false), "in the frame that shows it");
        assert!(!r.set_shown(true, later), "only when it comes back");

        // Even during its rest or its gathering.
        let mut r = refreshed(t0, ms(300));
        r.set_shown(false, t0 + ms(300));
        r.changed(t0 + ms(301));
        assert!(r.set_shown(true, t0 + ms(302)));
        assert!(r.take_due(t0 + ms(302), false));

        // Shown again unchanged: nothing to do.
        let mut r = RefreshTimer::default();
        r.set_shown(false, t0);
        assert!(!r.set_shown(true, later));
        assert_eq!(r.due_in(later), None);
    }
}
