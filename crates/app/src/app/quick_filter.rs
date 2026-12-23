//! The quick filter (`/`): narrows the shown pane's list while typing. It
//! belongs to the folder shown: a refresh keeps it, going elsewhere or
//! showing search results ends it.

use super::CrowbarApp;
use crate::selection::Rows;
use crate::ui::quick_filter::FilterAsk;
use crate::ui::table::Scroll;

impl CrowbarApp {
    /// Opens the bar over the list, or goes back into it.
    pub(super) fn open_filter(&mut self) {
        self.leave_map();
        self.pane.suggest.close();
        self.pane.filter.open();
    }

    /// Every item is shown again, the focused one kept in sight.
    pub(super) fn close_filter(&mut self) {
        self.pane.filter.close();
        self.pane.folder.set_narrow("");
        self.pane.scroll = match self.pane.selection.focus_row(&self.pane.folder) {
            Some(row) => Scroll::Row(row),
            None => Scroll::Top,
        };
    }

    /// Items about to be selected must be in sight: a filter hiding one of
    /// them ends.
    pub(super) fn uncover(&mut self, flats: &[usize]) {
        if self.pane.filter.is_open() && flats.iter().any(|&f| !self.pane.folder.shows(f)) {
            self.close_filter();
        }
    }

    /// Brings the narrowed rows up to date; what they hide is not selected
    /// any more.
    pub(super) fn renew_rows(&mut self) {
        if self.pane.folder.renew_rows() {
            self.pane.selection.keep_shown(&self.pane.folder);
        }
    }

    /// The bar, while it is open, at the top of the list.
    pub(super) fn filter_bar(&mut self, ui: &mut egui::Ui) {
        if !self.pane.filter.is_open() {
            return;
        }
        let (shown, total) = (self.pane.folder.len(), self.pane.folder.count());
        match self.pane.filter.show(ui, shown, total) {
            Some(FilterAsk::Changed) => {
                self.pane.folder.set_narrow(self.pane.filter.text());
                self.renew_rows();
                self.pane.scroll = Scroll::Top;
                self.pane.type_ahead.reset();
            }
            Some(FilterAsk::ToList) => {
                self.focus_results();
            }
            Some(FilterAsk::Close) => self.close_filter(),
            None => {}
        }
    }
}
