//! When to re-list the open folder after the watcher reported a change.

use std::time::{Duration, Instant};

/// Changes are gathered for this long before the folder is re-listed.
pub const DEBOUNCE: Duration = Duration::from_millis(150);

/// Decides when the next background refresh starts.
///
/// The delay counts from the *first* change of a burst, not the last, so a
/// folder that never stops changing (a log file being written) still
/// refreshes every [`DEBOUNCE`] instead of never.
#[derive(Debug, Default)]
pub struct RefreshTimer {
    due: Option<Instant>,
}

impl RefreshTimer {
    /// The folder changed at `now`.
    pub fn changed(&mut self, now: Instant) {
        self.due.get_or_insert(now + DEBOUNCE);
    }

    /// Refresh as soon as possible (F5, or a change that may have been missed).
    pub fn now(&mut self, now: Instant) {
        self.due = Some(self.due.map_or(now, |due| due.min(now)));
    }

    /// True if a refresh should start now. Never while one is still `busy`:
    /// it stays due and starts once that one has been swapped in.
    pub fn take_due(&mut self, now: Instant, busy: bool) -> bool {
        match self.due {
            Some(due) if !busy && due <= now => {
                self.due = None;
                true
            }
            _ => false,
        }
    }

    /// How long until a refresh is due, so the UI can wake up for it.
    pub fn due_in(&self, now: Instant) -> Option<Duration> {
        self.due.map(|due| due.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
