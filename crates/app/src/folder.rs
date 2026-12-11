//! One open folder: its entries as they stream in, and its load state.
//!
//! Entries are kept as append-only chunks (one per batch from the engine), so a
//! snapshot for the sort worker (step 2b) is a few `Arc` clones, and an entry's
//! flat index never changes once it has arrived.

use crowbar_fs_engine::{list_in_background, Entry, ListEvent, Lister, Listing};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    Done,
    /// The listing stopped with this error. Entries that arrived before it stay.
    Failed(String),
}

pub struct FolderModel {
    path: PathBuf,
    chunks: Vec<Arc<[Entry]>>,
    /// Flat index of the first entry of each chunk, for lookups by flat index.
    starts: Vec<usize>,
    len: usize,
    state: LoadState,
    /// Dropping it cancels the listing, so it lives exactly as long as the model.
    listing: Option<Listing>,
    started: Instant,
    first_rows_after: Option<Duration>,
    done_after: Option<Duration>,
}

impl FolderModel {
    /// Starts listing `path` in the background. `notify` wakes the UI after
    /// every batch. Returns at once: nothing here touches the disk.
    pub fn open(
        path: PathBuf,
        lister: Arc<dyn Lister>,
        notify: impl Fn() + Send + 'static,
    ) -> Self {
        let mut model = Self {
            path: path.clone(),
            chunks: Vec::new(),
            starts: Vec::new(),
            len: 0,
            state: LoadState::Loading,
            listing: None,
            started: Instant::now(),
            first_rows_after: None,
            done_after: None,
        };
        match list_in_background(lister, path, notify) {
            Ok(listing) => model.listing = Some(listing),
            Err(e) => model.state = LoadState::Failed(format!("cannot start listing: {e}")),
        }
        model
    }

    /// Takes everything the listing thread has sent so far. Never blocks.
    /// Returns true if anything changed.
    pub fn poll(&mut self) -> bool {
        let Some(listing) = &self.listing else {
            return false;
        };
        let mut events = Vec::new();
        while let Ok(event) = listing.events().try_recv() {
            events.push(event);
        }
        let changed = !events.is_empty();
        for event in events {
            self.apply(event);
        }
        changed
    }

    fn apply(&mut self, event: ListEvent) {
        match event {
            ListEvent::Batch(batch) if batch.is_empty() => {}
            ListEvent::Batch(batch) => {
                self.first_rows_after
                    .get_or_insert_with(|| self.started.elapsed());
                self.starts.push(self.len);
                self.len += batch.len();
                self.chunks.push(batch.into());
            }
            ListEvent::Done(result) => {
                self.done_after = Some(self.started.elapsed());
                self.state = match result {
                    Ok(()) => LoadState::Done,
                    Err(e) => LoadState::Failed(e.to_string()),
                };
                // The thread has exited; dropping the handle is free now.
                self.listing = None;
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn state(&self) -> &LoadState {
        &self.state
    }

    pub fn first_rows_after(&self) -> Option<Duration> {
        self.first_rows_after
    }

    pub fn done_after(&self) -> Option<Duration> {
        self.done_after
    }

    /// The entry at flat index `i` (arrival order), if it has arrived.
    pub fn get(&self, i: usize) -> Option<&Entry> {
        let chunk = self
            .starts
            .partition_point(|&start| start <= i)
            .checked_sub(1)?;
        self.chunks[chunk].get(i - self.starts[chunk])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry {
            name: name.into(),
            is_dir: false,
            size: 0,
            modified: None,
            hidden: false,
            link: false,
        }
    }

    fn model() -> FolderModel {
        FolderModel {
            path: PathBuf::from("x"),
            chunks: Vec::new(),
            starts: Vec::new(),
            len: 0,
            state: LoadState::Loading,
            listing: None,
            started: Instant::now(),
            first_rows_after: None,
            done_after: None,
        }
    }

    #[test]
    fn flat_indices_span_chunks() {
        let mut m = model();
        m.apply(ListEvent::Batch(vec![entry("a"), entry("b")]));
        m.apply(ListEvent::Batch(vec![]));
        m.apply(ListEvent::Batch(vec![entry("c")]));
        m.apply(ListEvent::Batch(vec![entry("d"), entry("e"), entry("f")]));
        assert_eq!(m.len(), 6);
        let names: Vec<_> = (0..6).map(|i| m.get(i).unwrap().name.clone()).collect();
        assert_eq!(names, ["a", "b", "c", "d", "e", "f"]);
        assert!(m.get(6).is_none());
        assert!(m.first_rows_after().is_some());
    }

    #[test]
    fn done_and_failed_states() {
        let mut m = model();
        m.apply(ListEvent::Batch(vec![entry("a")]));
        m.apply(ListEvent::Done(Err(std::io::Error::other("boom"))));
        assert_eq!(m.state(), &LoadState::Failed("boom".into()));
        assert_eq!(m.len(), 1, "entries before the error stay");

        let mut m = model();
        m.apply(ListEvent::Done(Ok(())));
        assert_eq!(m.state(), &LoadState::Done);
        assert!(m.done_after().is_some());
    }
}
