//! Multi-selection in the details table, Explorer style.
//!
//! What is selected is stored as flat entry indices (arrival order), which
//! never change, so a selection survives re-sorts and streaming. Ranges are
//! taken in display order at the moment they are made, through [`Rows`].

use std::ffi::OsStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Maps between display rows and flat entry indices.
pub trait Rows {
    /// Number of display rows.
    fn len(&self) -> usize;
    /// Number of flat indices: more than `len()` while some are hidden.
    fn count(&self) -> usize {
        self.len()
    }
    /// Whether flat index `flat` (`flat < count()`) has a display row.
    fn shows(&self, flat: usize) -> bool {
        flat < self.count()
    }
    /// The flat index shown at display row `row` (`row < len()`).
    fn flat(&self, row: usize) -> usize;
    /// The display row of flat index `flat` (`flat < count()`); for a hidden
    /// one, the row it would be at.
    fn row_of(&self, flat: usize) -> usize;
    /// The name shown at display row `row`, for type-to-select.
    fn name(&self, row: usize) -> Option<&OsStr>;
    /// The name of flat index `flat`, to find the same item in a new listing.
    fn flat_name(&self, flat: usize) -> Option<&OsStr>;
}

/// Modifier keys that change what a click or a move does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    /// Ctrl (toggle on click; move focus only on arrows).
    pub ctrl: bool,
    /// Shift (extend from the anchor).
    pub shift: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Selection {
    /// One bit per flat index; grows on demand.
    bits: Vec<u64>,
    count: usize,
    /// Flat index of the focused item (the keyboard cursor).
    focus: Option<usize>,
    /// Flat index where Shift ranges start.
    anchor: Option<usize>,
    /// The user's last change of it; `Stamp(0)`: none since the list opened.
    stamp: Stamp,
}

/// When the user last changed a selection: no two changes, of any pane, have
/// the same one. Kept through refreshes, which renumber the items.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stamp(u64);

impl Selection {
    pub fn contains(&self, flat: usize) -> bool {
        self.bits
            .get(flat / 64)
            .is_some_and(|word| word & (1 << (flat % 64)) != 0)
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn focus(&self) -> Option<usize> {
        self.focus
    }

    /// Selects nothing. The focus stays.
    pub fn clear(&mut self) {
        if self.count > 0 {
            self.touch();
        }
        self.empty();
    }

    fn empty(&mut self) {
        self.bits.clear();
        self.count = 0;
    }

    /// For [`Self::untouched_since`], when something long starts.
    pub fn stamp(&self) -> Stamp {
        self.stamp
    }

    /// Whether the user has left the selection alone since `then`, or since
    /// the list was opened: if not, nothing may replace it unasked, as the
    /// next key may be Del.
    pub fn untouched_since(&self, then: Stamp) -> bool {
        self.stamp == then || self.stamp == Stamp::default()
    }

    /// The user changes the selection or the focus.
    fn touch(&mut self) {
        static LAST: AtomicU64 = AtomicU64::new(0);
        self.stamp = Stamp(LAST.fetch_add(1, Ordering::Relaxed) + 1);
    }

    /// Selects every row shown.
    pub fn select_rows(&mut self, rows: &dyn Rows) {
        self.touch();
        if rows.len() == rows.count() {
            return self.select_all(rows.len());
        }
        self.empty();
        for row in 0..rows.len() {
            self.set(rows.flat(row), true);
        }
    }

    /// Lets go of what `rows` no longer shows, the focus too: a command must
    /// never act on items out of sight.
    pub fn keep_shown(&mut self, rows: &dyn Rows) {
        let hidden: Vec<usize> = self.flats().filter(|&f| !rows.shows(f)).collect();
        for flat in hidden {
            self.set(flat, false);
        }
        self.focus = self.focus.filter(|&f| rows.shows(f));
        self.anchor = self.anchor.filter(|&f| rows.shows(f));
    }

    /// Selects every entry that has arrived so far.
    fn select_all(&mut self, len: usize) {
        self.bits = vec![u64::MAX; len.div_ceil(64)];
        if !len.is_multiple_of(64) {
            if let Some(last) = self.bits.last_mut() {
                *last = (1 << (len % 64)) - 1;
            }
        }
        self.count = len;
    }

    /// A click on display row `row`.
    pub fn click(&mut self, rows: &dyn Rows, row: usize, mods: Mods) {
        if row >= rows.len() {
            return;
        }
        self.touch();
        let flat = rows.flat(row);
        match (mods.ctrl, mods.shift) {
            (_, true) => self.extend(rows, row, mods.ctrl),
            (true, false) => {
                self.set(flat, !self.contains(flat));
                self.anchor = Some(flat);
            }
            (false, false) => self.only(flat),
        }
        self.focus = Some(flat);
    }

    /// A keyboard move of the focus to display row `row` (clamped).
    /// Plain: select only it. Shift: range from the anchor. Ctrl: focus only.
    pub fn move_to(&mut self, rows: &dyn Rows, row: usize, mods: Mods) {
        let Some(last) = rows.len().checked_sub(1) else {
            return;
        };
        self.touch();
        let row = row.min(last);
        let flat = rows.flat(row);
        if mods.shift {
            self.extend(rows, row, mods.ctrl);
        } else if !mods.ctrl {
            self.only(flat);
        }
        self.focus = Some(flat);
    }

    /// The display row of the focus, if there is one and it has arrived.
    pub fn focus_row(&self, rows: &dyn Rows) -> Option<usize> {
        self.focus
            .filter(|&flat| rows.shows(flat))
            .map(|flat| rows.row_of(flat))
    }

    /// The same selection in a re-listed copy of the folder (`old` -> `new`),
    /// matching items by name since flat indices differ between listings.
    /// Selected items that are gone are dropped. If the focused item is gone,
    /// the focus stays on the same display row (clamped), without selecting it.
    /// If the item Shift ranges start from is gone, they start from the focus.
    ///
    /// Runs on the UI thread, so it avoids hashing every name: a re-listing
    /// returns the surviving entries in the same relative order (NTFS lists in
    /// name order; other file systems keep their order too), shifted by what
    /// was added or removed. Each item is looked for near its old index plus
    /// the shift seen so far; only items not found there get a full search.
    pub fn carry_over(&self, old: &dyn Rows, new: &dyn Rows) -> Selection {
        let mut wanted: Vec<usize> = self.flats().collect();
        wanted.extend(self.focus);
        wanted.extend(self.anchor);
        wanted.sort_unstable();
        wanted.dedup();
        let mut found: Vec<(usize, usize)> = Vec::with_capacity(wanted.len());
        let mut missing: Vec<(usize, &OsStr)> = Vec::new();
        let mut shift = 0isize;
        for &flat in &wanted {
            let Some(name) = old.flat_name(flat) else {
                continue;
            };
            match find_near(new, name, flat as isize + shift) {
                Some(at) => {
                    shift = at as isize - flat as isize;
                    found.push((flat, at));
                }
                None => missing.push((flat, name)),
            }
        }
        found.extend(find_everywhere(new, &missing));

        let mut out = Selection {
            stamp: self.stamp,
            ..Selection::default()
        };
        for &(flat, at) in &found {
            if self.contains(flat) {
                out.set(at, true);
            }
            if self.focus == Some(flat) {
                out.focus = Some(at);
            }
            if self.anchor == Some(flat) {
                out.anchor = Some(at);
            }
        }
        if out.focus.is_none() {
            let row = self.focus_row(old);
            if let (Some(row), Some(last)) = (row, new.len().checked_sub(1)) {
                out.focus = Some(new.flat(row.min(last)));
            }
        }
        if self.anchor.is_some() && out.anchor.is_none() {
            out.anchor = out.focus;
        }
        out
    }

    /// The selected flat indices, in increasing order.
    pub fn flats(&self) -> impl Iterator<Item = usize> + '_ {
        self.bits.iter().enumerate().flat_map(|(w, &word)| {
            (0..64)
                .filter(move |bit| word & (1 << bit) != 0)
                .map(move |bit| w * 64 + bit)
        })
    }

    /// Selects exactly `flats`, with the focus and anchor on `focus` (items
    /// an operation just created). Not a change by the user: the stamp stays.
    pub fn select_only(&mut self, flats: impl IntoIterator<Item = usize>, focus: usize) {
        self.empty();
        for flat in flats {
            self.set(flat, true);
        }
        self.focus = Some(focus);
        self.anchor = Some(focus);
    }

    /// [`Self::select_only`], for items the user asked to be shown.
    pub fn choose(&mut self, flats: impl IntoIterator<Item = usize>, focus: usize) {
        self.touch();
        self.select_only(flats, focus);
    }

    /// The flat index of each of `names` that `rows` has (any order), in one
    /// pass: for selecting what an operation created once it shows up.
    pub fn find_names(rows: &dyn Rows, names: &[std::ffi::OsString]) -> Vec<usize> {
        let wanted: std::collections::HashSet<&OsStr> =
            names.iter().map(|n| n.as_os_str()).collect();
        (0..rows.count())
            .filter(|&i| rows.flat_name(i).is_some_and(|name| wanted.contains(name)))
            .collect()
    }

    /// A selection box over display rows `inside` (in display order),
    /// from `base`, the selection when the box started: plain, only those
    /// rows; Shift, added to `base`; Ctrl, each one toggled from `base`.
    /// The focus and anchor go to the first row in the box.
    pub fn boxed(
        base: &Selection,
        rows: &dyn Rows,
        inside: impl IntoIterator<Item = usize>,
        mods: Mods,
    ) -> Selection {
        let mut out = if mods.ctrl || mods.shift {
            base.clone()
        } else {
            Selection {
                focus: base.focus,
                anchor: base.anchor,
                ..Selection::default()
            }
        };
        let mut first = None;
        for row in inside {
            if row >= rows.len() {
                break;
            }
            let flat = rows.flat(row);
            first.get_or_insert(flat);
            out.set(flat, !(mods.ctrl && base.contains(flat)));
        }
        if let Some(flat) = first {
            out.focus = Some(flat);
            out.anchor = Some(flat);
        }
        out.touch();
        out
    }

    /// Ctrl+Space: toggles the focused item.
    pub fn toggle_focus(&mut self) {
        if let Some(flat) = self.focus {
            self.touch();
            self.set(flat, !self.contains(flat));
            self.anchor = Some(flat);
        }
    }

    fn only(&mut self, flat: usize) {
        self.empty();
        self.set(flat, true);
        self.anchor = Some(flat);
    }

    /// Selects the display rows between the anchor and `row`. With no anchor
    /// in sight the range starts at the focus (else at the top). Without
    /// `add` the range replaces the selection.
    fn extend(&mut self, rows: &dyn Rows, row: usize, add: bool) {
        let anchor_row = self
            .anchor
            .filter(|&flat| rows.shows(flat))
            .map(|flat| rows.row_of(flat))
            .or_else(|| self.focus_row(rows))
            .unwrap_or(0);
        if !add {
            self.empty();
        }
        for r in anchor_row.min(row)..=anchor_row.max(row) {
            self.set(rows.flat(r), true);
        }
        self.anchor = Some(rows.flat(anchor_row));
    }

    fn set(&mut self, flat: usize, on: bool) {
        let (word, bit) = (flat / 64, 1u64 << (flat % 64));
        if word >= self.bits.len() {
            if !on {
                return;
            }
            self.bits.resize(word + 1, 0);
        }
        let was = self.bits[word] & bit != 0;
        if on && !was {
            self.bits[word] |= bit;
            self.count += 1;
        } else if !on && was {
            self.bits[word] &= !bit;
            self.count -= 1;
        }
    }
}

/// How far from its predicted index an item is looked for before a full search.
const NEAR: isize = 32;

/// The flat index of `name` in `rows` within [`NEAR`] of `guess`, closest first.
fn find_near(rows: &dyn Rows, name: &OsStr, guess: isize) -> Option<usize> {
    let len = rows.count() as isize;
    (0..=NEAR)
        .flat_map(|d| [guess + d, guess - d])
        .filter(|&i| (0..len).contains(&i))
        .map(|i| i as usize)
        .find(|&i| rows.flat_name(i) == Some(name))
}

/// The flat index of `name` in `rows`, looked for near `guess` first.
pub fn find_flat(rows: &dyn Rows, name: &OsStr, guess: usize) -> Option<usize> {
    find_near(rows, name, guess as isize)
        .or_else(|| (0..rows.count()).find(|&i| rows.flat_name(i) == Some(name)))
}

/// Finds each `(old flat, name)` anywhere in `rows`: a scan per name when there
/// are few, one hashed pass when there are many. Names not found are gone.
fn find_everywhere(rows: &dyn Rows, missing: &[(usize, &OsStr)]) -> Vec<(usize, usize)> {
    if missing.len() <= 8 {
        return missing
            .iter()
            .filter_map(|&(flat, name)| {
                (0..rows.count())
                    .find(|&i| rows.flat_name(i) == Some(name))
                    .map(|at| (flat, at))
            })
            .collect();
    }
    let by_name: std::collections::HashMap<&OsStr, usize> =
        missing.iter().map(|&(flat, name)| (name, flat)).collect();
    (0..rows.count())
        .filter_map(|i| {
            let flat = *by_name.get(rows.flat_name(i)?)?;
            Some((flat, i))
        })
        .collect()
}

/// Typing a name's first letters jumps to it, like Explorer. Keys typed more
/// than [`TypeAhead::RESET_AFTER`] apart start a new search.
#[derive(Debug, Default)]
pub struct TypeAhead {
    query: String,
    last: Option<Instant>,
}

impl TypeAhead {
    pub const RESET_AFTER: Duration = Duration::from_millis(1000);

    pub fn reset(&mut self) {
        self.query.clear();
        self.last = None;
    }

    /// Adds typed text and returns the row to jump to, if any name matches.
    /// Searching starts at the focus, so a longer prefix that still matches
    /// stays put; repeating one letter ("sss") cycles through the names that
    /// start with it.
    pub fn type_text(
        &mut self,
        text: &str,
        now: Instant,
        rows: &dyn Rows,
        focus_row: Option<usize>,
    ) -> Option<usize> {
        if self
            .last
            .is_none_or(|t| now.duration_since(t) > Self::RESET_AFTER)
        {
            self.query.clear();
        }
        self.last = Some(now);
        self.query.push_str(text);
        let mut chars = self.query.chars();
        let first = chars.next()?;
        if chars.all(|c| c == first) {
            let start = focus_row.map_or(0, |r| r + 1);
            find_prefix(rows, start, first.encode_utf8(&mut [0; 4]))
        } else {
            find_prefix(rows, focus_row.unwrap_or(0), &self.query)
        }
    }
}

/// The first display row at or after `start` (wrapping) whose name starts with
/// `prefix`, ignoring case.
fn find_prefix(rows: &dyn Rows, start: usize, prefix: &str) -> Option<usize> {
    let n = rows.len();
    (0..n).map(|i| (start + i) % n).find(|&row| {
        rows.name(row)
            .is_some_and(|name| starts_with_ignore_case(name, prefix))
    })
}

fn starts_with_ignore_case(name: &OsStr, prefix: &str) -> bool {
    // Names that are not valid Unicode are rare; compare what can be shown.
    let name = name.to_string_lossy();
    let mut name_chars = name.chars().flat_map(char::to_lowercase);
    prefix
        .chars()
        .flat_map(char::to_lowercase)
        .all(|p| name_chars.next() == Some(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn created_items_are_found_and_selected_alone() {
        let t = Table::new(&["a", "b", "c", "d"], &[3, 2, 1, 0]);
        let mut s = Selection::default();
        s.click(&t, 0, Mods::default());
        let names = [
            OsString::from("b"),
            OsString::from("d"),
            OsString::from("gone"),
        ];
        let found = Selection::find_names(&t, &names);
        assert_eq!(found, [1, 3]);
        s.select_only(found, 3);
        assert_eq!(s.flats().collect::<Vec<_>>(), [1, 3]);
        assert_eq!((s.count(), s.focus()), (2, Some(3)));
        // Shift ranges now start from the new focus.
        s.click(
            &t,
            2,
            Mods {
                ctrl: false,
                shift: true,
            },
        );
        assert_eq!(s.flats().collect::<Vec<_>>(), [1, 2, 3]);
    }

    /// A long copy ends: what it made is selected only if the user left the
    /// selection alone, however often the folder was listed again meanwhile.
    #[test]
    fn a_change_by_the_user_is_noticed_across_refreshes() {
        let old = Table::new(&["a", "b", "c"], &[0, 1, 2]);
        let new = Table::new(&["b", "c", "d"], &[0, 1, 2]);
        let mut s = Selection::default();
        s.click(&old, 1, PLAIN);
        let then = s.stamp();
        let mut s = s.carry_over(&old, &new);
        assert_eq!(s.flats().collect::<Vec<_>>(), [0], "renumbered");
        assert!(s.untouched_since(then));
        s.keep_shown(&new);
        s.select_only([1], 1);
        assert!(s.untouched_since(then), "not the user's change");
        // Any change counts, also back to the same item, or the focus alone.
        for mods in [PLAIN, CTRL, SHIFT] {
            let mut moved = s.clone();
            moved.move_to(&new, 1, mods);
            assert!(!moved.untouched_since(then), "{mods:?}");
            assert!(moved.untouched_since(moved.stamp()));
        }
        let mut cleared = s.clone();
        cleared.clear();
        assert!(!cleared.untouched_since(then));
        let mut chosen = s.clone();
        chosen.choose([1], 1);
        assert!(!chosen.untouched_since(then));
        let boxed = Selection::boxed(&s, &new, [0], PLAIN);
        assert!(!boxed.untouched_since(then));
        // A list opened since (or another pane's) that nobody touched.
        assert!(Selection::default().untouched_since(then));
        // Clearing nothing changes nothing.
        let mut nothing = Selection::default();
        nothing.clear();
        assert!(nothing.untouched_since(then));
    }

    /// The folder is listed again under a Ctrl or Shift selection box: the
    /// selection it started from is renumbered with it.
    #[test]
    fn a_box_goes_on_over_a_new_listing() {
        let old = Table::new(&["gone", "keep", "x", "y"], &[0, 1, 2, 3]);
        let new = Table::new(&["keep", "x", "y"], &[0, 1, 2]);
        let mut base = Selection::default();
        base.click(&old, 1, PLAIN);
        let base = base.carry_over(&old, &new);
        let s = Selection::boxed(&base, &new, [2], CTRL);
        assert_eq!(s.flats().collect::<Vec<_>>(), [0, 2], "keep and y, not x");
    }

    /// Del, then Shift+Down: from where the deleted item was, not from the
    /// top of the list.
    #[test]
    fn ranges_start_at_the_focus_once_the_anchor_is_gone() {
        let old = Table::new(&["a", "b", "c", "d", "e", "f"], &[0, 1, 2, 3, 4, 5]);
        let new = Table::new(&["a", "b", "c", "e", "f"], &[0, 1, 2, 3, 4]);
        let mut s = Selection::default();
        s.click(&old, 3, Mods::default());
        let mut s = s.carry_over(&old, &new);
        assert_eq!((s.count(), s.focus()), (0, Some(3)));
        s.move_to(&new, 4, SHIFT);
        assert_eq!(s.flats().collect::<Vec<_>>(), [3, 4]);
        // The start stays: one more up takes "f" out and "c" in.
        s.move_to(&new, 2, SHIFT);
        assert_eq!(s.flats().collect::<Vec<_>>(), [2, 3]);

        // The start of a range is gone, its end is not.
        let mut s = Selection::default();
        s.click(&old, 3, Mods::default());
        s.click(&old, 5, SHIFT);
        let mut s = s.carry_over(&old, &new);
        assert_eq!((s.count(), s.focus()), (2, Some(4)));
        s.click(&new, 3, SHIFT);
        assert_eq!(s.flats().collect::<Vec<_>>(), [3, 4]);
    }

    /// No item was ever clicked: Ctrl+A, then Ctrl+Down, then Shift+Down.
    #[test]
    fn ranges_without_an_anchor_start_at_the_focus() {
        let t = Table::new(&["a", "b", "c", "d"], &[0, 1, 2, 3]);
        let mut s = Selection::default();
        s.select_rows(&t);
        s.move_to(&t, 2, CTRL);
        s.move_to(&t, 3, SHIFT);
        assert_eq!(s.flats().collect::<Vec<_>>(), [2, 3]);
        // Nothing to start from at all: the top, as in Explorer.
        let mut s = Selection::default();
        s.click(&t, 1, SHIFT);
        assert_eq!(s.flats().collect::<Vec<_>>(), [0, 1]);
    }

    /// Display order given as flat indices; names indexed by flat index.
    struct Table {
        order: Vec<usize>,
        names: Vec<OsString>,
    }

    impl Table {
        fn new(names: &[&str], order: &[usize]) -> Self {
            Self {
                order: order.to_vec(),
                names: names.iter().map(OsString::from).collect(),
            }
        }
    }

    impl Rows for Table {
        fn len(&self) -> usize {
            self.order.len()
        }
        fn flat(&self, row: usize) -> usize {
            self.order[row]
        }
        fn row_of(&self, flat: usize) -> usize {
            self.order.iter().position(|&f| f == flat).unwrap()
        }
        fn name(&self, row: usize) -> Option<&OsStr> {
            Some(&self.names[self.order[row]])
        }
        fn flat_name(&self, flat: usize) -> Option<&OsStr> {
            self.names.get(flat).map(OsString::as_os_str)
        }
    }

    #[test]
    fn selection_carries_over_to_a_new_listing_by_name() {
        // Old listing: a b c d e, shown in that order.
        let old = Table::new(&["a", "b", "c", "d", "e"], &[0, 1, 2, 3, 4]);
        let mut s = Selection::default();
        s.click(&old, 1, PLAIN); // b
        s.click(&old, 3, CTRL); // d (focus and anchor)
                                // New listing: c is gone, x arrived, and the arrival order changed;
                                // shown sorted by name: a b d e x.
        let new = Table::new(&["x", "e", "d", "b", "a"], &[4, 3, 2, 1, 0]);
        let c = s.carry_over(&old, &new);
        assert_eq!(
            selected(&c, 5),
            [2, 3],
            "d and b, by their new flat indices"
        );
        assert_eq!(c.count(), 2);
        assert_eq!(c.focus(), Some(2), "focus follows d");
        // Shift-click then ranges from the carried anchor (d, row 2).
        let mut c2 = c.clone();
        c2.click(&new, 4, SHIFT);
        assert_eq!(selected(&c2, 5), [0, 1, 2], "rows 2..=4: d e x");
    }

    /// Far more insertions than the near search covers, and more misses than
    /// the per-name scan handles: the full search still finds every survivor.
    #[test]
    fn carry_over_survives_big_shifts_and_many_deletions() {
        let names: Vec<String> = (0..200).map(|i| format!("f{i:03}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let order: Vec<usize> = (0..200).collect();
        let old = Table::new(&refs, &order);
        let mut s = Selection::default();
        s.select_all(200);
        // 100 new names before everything, and every odd name deleted.
        let fresh: Vec<String> = (0..100).map(|i| format!("a{i:03}")).collect();
        let mut new_names: Vec<&str> = fresh.iter().map(String::as_str).collect();
        new_names.extend(refs.iter().step_by(2));
        let new_order: Vec<usize> = (0..new_names.len()).collect();
        let new = Table::new(&new_names, &new_order);
        let c = s.carry_over(&old, &new);
        assert_eq!(c.count(), 100, "the 100 even names survive");
        assert!(
            (0..100).all(|i| !c.contains(i)),
            "new names are not selected"
        );
        assert!((100..200).all(|i| c.contains(i)));
    }

    #[test]
    fn a_vanished_focus_stays_on_its_row() {
        let old = Table::new(&["a", "b", "c"], &[0, 1, 2]);
        let mut s = Selection::default();
        s.click(&old, 2, PLAIN); // c, the last row
        let new = Table::new(&["a", "b"], &[0, 1]);
        let c = s.carry_over(&old, &new);
        assert_eq!(c.count(), 0, "c is gone");
        assert_eq!(c.focus(), Some(1), "focus clamps to the new last row");
        let empty = Table::new(&[], &[]);
        assert_eq!(s.carry_over(&old, &empty).focus(), None);
    }

    const PLAIN: Mods = Mods {
        ctrl: false,
        shift: false,
    };
    const CTRL: Mods = Mods {
        ctrl: true,
        shift: false,
    };
    const SHIFT: Mods = Mods {
        ctrl: false,
        shift: true,
    };
    const CTRL_SHIFT: Mods = Mods {
        ctrl: true,
        shift: true,
    };

    fn selected(s: &Selection, n: usize) -> Vec<usize> {
        (0..n).filter(|&f| s.contains(f)).collect()
    }

    #[test]
    fn click_ctrl_click_and_shift_ranges_follow_display_order() {
        // Display order is reversed: row 0 shows flat 4.
        let t = Table::new(&["a", "b", "c", "d", "e"], &[4, 3, 2, 1, 0]);
        let mut s = Selection::default();
        s.click(&t, 1, PLAIN);
        assert_eq!(selected(&s, 5), [3]);
        s.click(&t, 3, SHIFT);
        assert_eq!(selected(&s, 5), [1, 2, 3], "rows 1..=3");
        s.click(&t, 4, CTRL);
        assert_eq!(selected(&s, 5), [0, 1, 2, 3]);
        s.click(&t, 4, CTRL);
        assert_eq!(selected(&s, 5), [1, 2, 3], "ctrl-click toggles off");
        assert_eq!(s.count(), 3);
        // Shift now ranges from the last ctrl-click (row 4), replacing.
        s.click(&t, 3, SHIFT);
        assert_eq!(selected(&s, 5), [0, 1]);
        // Ctrl+Shift adds a range.
        s.click(&t, 0, PLAIN);
        s.click(&t, 1, CTRL_SHIFT);
        s.click(&t, 4, CTRL);
        s.click(&t, 3, CTRL_SHIFT);
        assert_eq!(selected(&s, 5), [0, 1, 3, 4]);
        assert_eq!(s.focus(), Some(1));
    }

    #[test]
    fn a_box_selects_replaces_adds_or_toggles() {
        // Display order is reversed: row 0 shows flat 4.
        let t = Table::new(&["a", "b", "c", "d", "e"], &[4, 3, 2, 1, 0]);
        let mut base = Selection::default();
        base.click(&t, 0, PLAIN); // flat 4
        base.click(&t, 2, CTRL); // flat 2
                                 // Plain: only the rows in the box (rows 1..=2: flats 3, 2).
        let s = Selection::boxed(&base, &t, [1, 2], PLAIN);
        assert_eq!(selected(&s, 5), [2, 3]);
        assert_eq!(s.count(), 2);
        assert_eq!(s.focus(), Some(3), "the first row in the box");
        // Shift: added to what was selected.
        let s = Selection::boxed(&base, &t, [1, 2], SHIFT);
        assert_eq!(selected(&s, 5), [2, 3, 4]);
        // Ctrl: each toggled from what was selected (flat 2 goes off).
        let s = Selection::boxed(&base, &t, [1, 2], CTRL);
        assert_eq!(selected(&s, 5), [3, 4]);
        // An empty box: nothing, the focus where it was.
        let s = Selection::boxed(&base, &t, [], PLAIN);
        assert_eq!(s.count(), 0);
        assert_eq!(s.focus(), base.focus());
        // Rows past the end are ignored.
        let s = Selection::boxed(&base, &t, [4, 5, 6], PLAIN);
        assert_eq!(selected(&s, 5), [0]);
    }

    #[test]
    fn keyboard_moves() {
        let t = Table::new(&["a", "b", "c", "d"], &[0, 1, 2, 3]);
        let mut s = Selection::default();
        s.move_to(&t, 1, PLAIN);
        s.move_to(&t, 99, SHIFT);
        assert_eq!(selected(&s, 4), [1, 2, 3], "clamped to the last row");
        s.move_to(&t, 0, CTRL);
        assert_eq!(selected(&s, 4), [1, 2, 3], "ctrl moves focus only");
        assert_eq!(s.focus_row(&t), Some(0));
        s.toggle_focus();
        assert_eq!(selected(&s, 4), [0, 1, 2, 3]);
        s.move_to(&Table::new(&[], &[]), 0, PLAIN);
        assert_eq!(s.count(), 4, "empty table: no change");
    }

    #[test]
    fn select_all_and_clear() {
        let mut s = Selection::default();
        for n in [0, 1, 63, 64, 65, 100_000] {
            s.select_all(n);
            assert_eq!(s.count(), n);
            assert!(n == 0 || s.contains(n - 1));
            assert!(!s.contains(n), "only what has arrived");
        }
        s.clear();
        assert_eq!(s.count(), 0);
        assert!(!s.contains(5));
    }

    #[test]
    fn type_to_select() {
        let t = Table::new(
            &["Apple", "banana", "Blueberry", "bloom", "Cherry", "Ärger"],
            &[0, 1, 2, 3, 4, 5],
        );
        let mut ta = TypeAhead::default();
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        assert_eq!(ta.type_text("b", ms(0), &t, None), Some(1));
        assert_eq!(ta.type_text("l", ms(100), &t, Some(1)), Some(2), "bl");
        assert_eq!(ta.type_text("o", ms(200), &t, Some(2)), Some(3), "blo");
        // A pause starts over; repeating a letter cycles and wraps.
        assert_eq!(ta.type_text("b", ms(2000), &t, Some(3)), Some(1));
        assert_eq!(ta.type_text("b", ms(2100), &t, Some(1)), Some(2));
        assert_eq!(ta.type_text("b", ms(2200), &t, Some(2)), Some(3));
        assert_eq!(ta.type_text("b", ms(2300), &t, Some(3)), Some(1));
        ta.reset();
        assert_eq!(
            ta.type_text("ä", ms(2400), &t, None),
            Some(5),
            "case-insensitive beyond ASCII"
        );
        ta.reset();
        assert_eq!(ta.type_text("z", ms(2500), &t, Some(0)), None);
    }
}
