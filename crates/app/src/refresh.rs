//! When to re-list the open folder after the watcher reported a change.

use std::time::{Duration, Instant};

/// Changes are gathered for this long before the folder is re-listed.
pub const DEBOUNCE: Duration = Duration::from_millis(150);

/// Decides when the next background refresh starts.
///
/// The delay counts from the *first* change of a burst, not the last, so a
/// folder that never stops changing (a log file being written) still
/// refreshes every [`DEBOUNCE`] instead of never.
///
/// A hidden folder only keeps that it changed, and refreshes at once when it
/// is shown again.
#[derive(Debug, Default)]
pub struct RefreshTimer {
    due: Option<Instant>,
    hidden: bool,
}

impl RefreshTimer {
    /// The folder changed, at `at` or a little later.
    pub fn changed(&mut self, at: Instant) {
        self.due.get_or_insert(at + DEBOUNCE);
    }

    /// Refresh as soon as possible (F5, or a change that may have been missed).
    pub fn now(&mut self, now: Instant) {
        self.due = Some(self.due.map_or(now, |due| due.min(now)));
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
        self.due.filter(|_| !self.hidden)
    }

    /// True if a refresh should start now. Never while one is still `busy`:
    /// it stays due and starts once that one has been swapped in.
    pub fn take_due(&mut self, now: Instant, busy: bool) -> bool {
        if busy || self.next().is_none_or(|next| next > now) {
            return false;
        }
        self.due = None;
        true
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
    fn a_hidden_folder_refreshes_when_it_is_shown() {
        let t0 = Instant::now();
        let mut r = RefreshTimer::default();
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

        // Even while its changes are still gathered.
        let mut r = RefreshTimer::default();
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
