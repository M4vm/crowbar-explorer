//! What eats a disk: the largest files and folders below the folder shown,
//! for the map view (`ui/disk_map.rs`).
//!
//! The index answers from memory, so an open map is asked for again every
//! [`REFRESH`]. Where there is none (a USB stick, a network drive) the folder
//! is walked once, and what the walk found is kept: zooming in needs no disk.

use crate::folder::{is_network, no_answer, NETWORK_PATIENCE};
use crate::search::Searcher;
use crossbeam_channel::{Receiver, TryRecvError};
use crowbar_fs_engine::SizeTree;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The most files and folders on one map: more would be under a few points
/// each.
pub const LIMIT: usize = 6_000;
/// How often an open map is asked of the index again.
const REFRESH: Duration = Duration::from_secs(5);
/// How long to wait after an error (a drive still being read).
const RETRY: Duration = Duration::from_secs(3);

/// What a file is, as the map colours it. Few enough that any two can be
/// told apart side by side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Group {
    Media,
    Programs,
    Archives,
    Pictures,
    Documents,
    Other,
}

impl Group {
    pub const ALL: [Group; 6] = [
        Group::Media,
        Group::Programs,
        Group::Archives,
        Group::Pictures,
        Group::Documents,
        Group::Other,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Group::Media => "Video and music",
            Group::Programs => "Programs and system",
            Group::Archives => "Archives and disk images",
            Group::Pictures => "Pictures",
            Group::Documents => "Documents and code",
            Group::Other => "Everything else",
        }
    }

    /// By the name's extension.
    pub fn of(name: &OsStr) -> Group {
        const PROGRAMS: [&str; 14] = [
            "exe", "dll", "sys", "msi", "msix", "appx", "ocx", "pdb", "so", "dylib", "appimage",
            "deb", "rpm", "apk",
        ];
        const IMAGES: [&str; 9] = [
            "vhd", "vhdx", "vmdk", "vdi", "qcow2", "img", "wim", "esd", "squashfs",
        ];
        let bytes = name.as_encoded_bytes();
        match crowbar_index::filter::kind_of(bytes) {
            Some("video" | "audio") => return Group::Media,
            Some("image") => return Group::Pictures,
            Some("archive") => return Group::Archives,
            Some("document" | "code") => return Group::Documents,
            _ => {}
        }
        let extension = match bytes.iter().rposition(|&b| b == b'.') {
            Some(dot) => &bytes[dot + 1..],
            None => return Group::Other,
        };
        let one_of = |list: &[&str]| {
            list.iter()
                .any(|e| e.as_bytes().eq_ignore_ascii_case(extension))
        };
        if one_of(&PROGRAMS) {
            Group::Programs
        } else if one_of(&IMAGES) {
            Group::Archives
        } else {
            Group::Other
        }
    }
}

/// A file or folder of a [`SizeMap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Its folder's place in the map: always before it.
    pub parent: u32,
    pub is_dir: bool,
    pub size: u64,
    pub name: OsString,
    pub group: Group,
}

/// The largest files and folders below a folder; the first is the folder.
#[derive(Debug, Clone, PartialEq)]
pub struct SizeMap {
    pub folder: PathBuf,
    pub nodes: Vec<Node>,
    /// What is in each, by its place.
    pub inside: Vec<Vec<u32>>,
    /// Folders that could not be read, as far as known.
    pub unread: u64,
}

impl SizeMap {
    /// A map from its items, each after its folder.
    pub fn new(folder: PathBuf, nodes: Vec<Node>, unread: u64) -> SizeMap {
        let mut inside = vec![Vec::new(); nodes.len()];
        for (at, node) in nodes.iter().enumerate().skip(1) {
            if let Some(list) = inside.get_mut(node.parent as usize) {
                list.push(at as u32);
            }
        }
        SizeMap {
            folder,
            nodes,
            inside,
            unread,
        }
    }

    pub fn total(&self) -> u64 {
        self.nodes.first().map_or(0, |n| n.size)
    }

    /// The full path of item `at`.
    pub fn path(&self, at: usize) -> PathBuf {
        let mut names = Vec::new();
        let mut i = at;
        while i != 0 {
            let Some(node) = self.nodes.get(i) else { break };
            names.push(&node.name);
            i = node.parent as usize;
        }
        let mut path = self.folder.clone();
        path.extend(names.into_iter().rev());
        path
    }

    /// Where `path` is in the map.
    pub fn find(&self, path: &Path) -> Option<usize> {
        let mut at = 0;
        for part in path.strip_prefix(&self.folder).ok()?.components() {
            let next = self.inside.get(at)?.iter().map(|&i| i as usize);
            at = next.into_iter().find(|&i| {
                self.nodes
                    .get(i)
                    .is_some_and(|n| n.name == part.as_os_str())
            })?;
        }
        Some(at)
    }

    /// What this map already knows of `folder`, below its own: shown until
    /// the finer one arrives.
    pub fn zoomed(&self, folder: &Path) -> Option<SizeMap> {
        let top = self.find(folder).filter(|&i| self.nodes[i].is_dir)?;
        let mut place = vec![None; self.nodes.len()];
        let mut nodes = Vec::new();
        for (at, node) in self.nodes.iter().enumerate().skip(top) {
            let parent = match at == top {
                true => Some(0),
                false if at == 0 => None,
                false => place[node.parent as usize],
            };
            if let Some(parent) = parent {
                place[at] = Some(nodes.len() as u32);
                nodes.push(Node {
                    parent,
                    ..node.clone()
                });
            }
        }
        Some(SizeMap::new(folder.to_path_buf(), nodes, 0))
    }

    /// The map once `path` was deleted.
    pub fn without(&self, path: &Path) -> Option<SizeMap> {
        let gone = self.find(path).filter(|&i| i != 0)?;
        let mut map = self.clone();
        let size = self.nodes[gone].size;
        let mut at = gone;
        while at != 0 {
            at = map.nodes[at].parent as usize;
            map.nodes[at].size = map.nodes[at].size.saturating_sub(size);
        }
        // What is below it goes too, and the places move up.
        let mut place = vec![None; map.nodes.len()];
        let mut nodes = Vec::new();
        for (at, mut node) in map.nodes.into_iter().enumerate() {
            let parent = if at == 0 {
                Some(0)
            } else {
                place[node.parent as usize]
            };
            if let Some(parent) = parent.filter(|_| at != gone) {
                place[at] = Some(nodes.len() as u32);
                node.parent = parent;
                nodes.push(node);
            }
        }
        Some(SizeMap::new(map.folder, nodes, map.unread))
    }
}

/// What a walk found, kept to draw the folders below from.
#[derive(Debug, Clone)]
pub struct Walked {
    pub root: PathBuf,
    pub tree: Arc<SizeTree>,
    /// Deleted since.
    pub gone: Vec<PathBuf>,
}

impl Walked {
    /// The map of `folder`, below the folder walked. A pass over all that was
    /// found: not for the UI thread.
    pub fn map(&self, folder: &Path) -> Option<SizeMap> {
        let items = &self.tree.items;
        let find = |path: &Path| {
            let mut at = 0u32;
            for part in path.strip_prefix(&self.root).ok()?.components() {
                at = items
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, i)| i.parent == at && i.name == part.as_os_str())?
                    .0 as u32;
            }
            Some(at)
        };
        let top = find(folder)?;
        let gone: Vec<u32> = self.gone.iter().filter_map(|p| find(p)).collect();
        let mut sizes: Vec<u64> = items.iter().map(|i| i.size).collect();
        for &g in &gone {
            let size = sizes[g as usize];
            let mut at = g;
            while at != 0 {
                sizes[at as usize] = sizes[at as usize].saturating_sub(size);
                at = items[at as usize].parent;
            }
            sizes[0] = sizes[0].saturating_sub(size);
        }
        let least = crowbar_index::map::least(sizes[top as usize], LIMIT);
        let candidates: Vec<_> = items
            .iter()
            .enumerate()
            .filter(|(at, _)| sizes[*at] >= least && !gone.contains(&(*at as u32)))
            .map(|(at, i)| (at as u32, i.parent, sizes[at]))
            .collect();
        let nodes = crowbar_index::map::pick(&candidates, top, LIMIT)
            .into_iter()
            .map(|(at, parent)| {
                let item = &items[at as usize];
                Node {
                    parent,
                    is_dir: item.is_dir,
                    size: sizes[at as usize],
                    group: Group::of(&item.name),
                    name: item.name.clone(),
                }
            })
            .collect();
        // Where those are is not kept: said for the whole only.
        let unread = if top == 0 { self.tree.unread } else { 0 };
        Some(SizeMap::new(folder.to_path_buf(), nodes, unread))
    }
}

/// An answer: the map, and the walk it came from if it was walked for.
pub type Answer = Result<(SizeMap, Option<Walked>), String>;

/// One question for a map.
pub struct Ask {
    pub folder: PathBuf,
    /// The last walk, which may hold the answer.
    pub known: Option<Walked>,
    /// Files and folders a walk has met so far.
    pub seen: Arc<AtomicU64>,
    pub stop: Arc<AtomicBool>,
}

struct Waiting {
    answer: Receiver<Answer>,
    seen: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    since: Instant,
    /// For a network folder: how many files and folders its walk had met
    /// when last looked, and when that last grew.
    heard: Option<(u64, Instant)>,
}

impl Waiting {
    /// Whether a network folder has told nothing for [`NETWORK_PATIENCE`].
    fn is_silent(&mut self, now: Instant) -> bool {
        let Some((met, at)) = &mut self.heard else {
            return false;
        };
        let seen = self.seen.load(Ordering::Relaxed);
        if seen != *met {
            (*met, *at) = (seen, now);
        }
        now.saturating_duration_since(*at) >= NETWORK_PATIENCE
    }
}

/// Nobody waits for the answer any more: a walk stops.
impl Drop for Waiting {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Keeps a pane's map current while it is shown.
#[derive(Default)]
pub struct MapWatch {
    folder: PathBuf,
    map: Option<Arc<SizeMap>>,
    walked: Option<Walked>,
    waiting: Option<Waiting>,
    /// When to ask again; none: once is enough.
    due: Option<Instant>,
    error: Option<String>,
}

impl MapWatch {
    pub fn map(&self) -> Option<&Arc<SizeMap>> {
        self.map.as_ref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether it is asked for again by itself after an error.
    pub fn tries_again(&self) -> bool {
        self.due.is_some()
    }

    /// How long the answer on its way has taken, and what a walk has met.
    pub fn waiting(&self, now: Instant) -> Option<(Duration, u64)> {
        let w = self.waiting.as_ref()?;
        Some((now - w.since, w.seen.load(Ordering::Relaxed)))
    }

    /// Reads it all again (F5).
    pub fn again(&mut self, now: Instant) {
        self.walked = None;
        self.waiting = None;
        self.due = Some(now);
    }

    /// No longer shown: what it holds is freed, and a walk stops.
    pub fn close(&mut self) {
        *self = MapWatch::default();
    }

    /// `path` was deleted.
    pub fn forget(&mut self, path: &Path) {
        if let Some(map) = self.map.as_ref().and_then(|m| m.without(path)) {
            self.map = Some(Arc::new(map));
        }
        if let Some(walked) = &mut self.walked {
            walked.gone.push(path.to_path_buf());
        }
    }

    /// Call once per frame while the map of `folder` is shown.
    pub fn step(&mut self, folder: &Path, searcher: &Searcher, ctx: &egui::Context, now: Instant) {
        if self.folder != folder {
            self.folder = folder.to_path_buf();
            self.map = self.map.take().and_then(|m| m.zoomed(folder)).map(Arc::new);
            self.waiting = None;
            self.error = None;
            self.due = Some(now);
        }
        if let Some(waiting) = &mut self.waiting {
            match waiting.answer.try_recv() {
                Ok(Ok((map, walked))) => {
                    self.waiting = None;
                    self.error = None;
                    self.due = walked.is_none().then_some(now + REFRESH);
                    self.walked = walked;
                    if self.map.as_deref() != Some(&map) {
                        self.map = Some(Arc::new(map));
                    }
                }
                Ok(Err(error)) => {
                    self.waiting = None;
                    self.error = Some(error);
                    self.due = Some(now + RETRY);
                }
                Err(TryRecvError::Disconnected) => {
                    self.waiting = None;
                    self.due = Some(now + RETRY);
                }
                // The walk stops once its call returns. Not asked again
                // before F5: each time would leave a thread waiting there.
                Err(TryRecvError::Empty) if waiting.is_silent(now) => {
                    self.waiting = None;
                    self.error = Some(no_answer(folder, NETWORK_PATIENCE));
                    return;
                }
                Err(TryRecvError::Empty) => {
                    // The count of a walk goes on.
                    ctx.request_repaint_after(Duration::from_millis(200));
                    return;
                }
            }
        }
        let Some(due) = self.due else { return };
        if now < due {
            ctx.request_repaint_after(due - now);
            return;
        }
        // A map already there waits until the window is used again.
        if self.map.is_some() && self.due != Some(now) && !ctx.input(|i| i.focused) {
            return;
        }
        let ask = Ask {
            folder: folder.to_path_buf(),
            known: self.walked.clone(),
            seen: Arc::default(),
            stop: Arc::default(),
        };
        let (seen, stop) = (Arc::clone(&ask.seen), Arc::clone(&ask.stop));
        let notify = ctx.clone();
        self.waiting = Some(Waiting {
            answer: searcher.size_map(ask, move || notify.request_repaint()),
            seen,
            stop,
            since: now,
            heard: is_network(folder).then_some((0, now)),
        });
        self.due = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crowbar_fs_engine::TreeItem;

    fn node(parent: u32, is_dir: bool, size: u64, name: &str) -> Node {
        Node {
            parent,
            is_dir,
            size,
            name: name.into(),
            group: Group::of(OsStr::new(name)),
        }
    }

    fn map() -> SizeMap {
        let nodes = vec![
            node(0, true, 100, ""),
            node(0, true, 90, "a"),
            node(1, true, 60, "b"),
            node(2, false, 50, "film.mkv"),
            node(1, false, 30, "old.zip"),
            node(0, false, 10, "x"),
        ];
        SizeMap::new("/disk".into(), nodes, 0)
    }

    #[test]
    fn paths_lead_to_items_and_back() {
        let map = map();
        assert_eq!(map.path(0), Path::new("/disk"));
        assert_eq!(map.path(3), Path::new("/disk/a/b/film.mkv"));
        for at in 0..map.nodes.len() {
            assert_eq!(map.find(&map.path(at)), Some(at));
        }
        assert_eq!(map.find(Path::new("/disk/a/none")), None);
        assert_eq!(map.find(Path::new("/other")), None);
    }

    #[test]
    fn zooming_in_starts_from_what_is_known() {
        let got = map().zoomed(Path::new("/disk/a")).unwrap();
        assert_eq!((got.total(), got.nodes.len()), (90, 4));
        assert_eq!(got.path(2), Path::new("/disk/a/b/film.mkv"));
        assert!(map().zoomed(Path::new("/disk/x")).is_none(), "a file");
        assert!(map().zoomed(Path::new("/")).is_none(), "above");
    }

    #[test]
    fn a_deleted_folder_leaves_with_what_is_in_it() {
        let got = map().without(Path::new("/disk/a/b")).unwrap();
        assert_eq!((got.total(), got.nodes.len()), (40, 4));
        assert_eq!(got.nodes[got.find(Path::new("/disk/a")).unwrap()].size, 30);
        assert!(got.find(Path::new("/disk/a/old.zip")).is_some());
        assert!(got.without(Path::new("/disk/a/b")).is_none());
        assert!(
            got.without(Path::new("/disk")).is_none(),
            "the folder shown"
        );
    }

    /// A network folder is given up on when nothing comes, not when much does.
    #[test]
    fn a_silent_share_is_given_up_on() {
        let start = Instant::now();
        let after = |s| start + Duration::from_secs(s);
        let mut waiting = Waiting {
            answer: crossbeam_channel::never(),
            seen: Arc::default(),
            stop: Arc::default(),
            since: start,
            heard: Some((0, start)),
        };
        assert!(!waiting.is_silent(after(14)));
        waiting.seen.store(500, Ordering::Relaxed);
        assert!(!waiting.is_silent(after(20)));
        assert!(!waiting.is_silent(after(34)));
        assert!(waiting.is_silent(after(35)));
        // A local folder may take its time.
        waiting.heard = None;
        assert!(!waiting.is_silent(after(3600)));
    }

    #[test]
    fn a_walk_serves_the_folders_below_and_what_was_deleted() {
        let item = |parent, is_dir, size, name: &str| TreeItem {
            parent,
            name: name.into(),
            is_dir,
            size,
        };
        let tree = SizeTree {
            items: vec![
                item(0, true, 100, ""),
                item(0, true, 90, "a"),
                item(0, false, 10, "x"),
                item(1, false, 60, "film.mkv"),
                item(1, false, 30, "old.zip"),
            ],
            unread: 2,
        };
        let mut walked = Walked {
            root: "/usb".into(),
            tree: Arc::new(tree),
            gone: Vec::new(),
        };
        let all = walked.map(Path::new("/usb")).unwrap();
        assert_eq!((all.total(), all.nodes.len(), all.unread), (100, 5, 2));
        walked.gone.push("/usb/a/film.mkv".into());
        assert_eq!(walked.map(Path::new("/usb")).unwrap().total(), 40);
        let a = walked.map(Path::new("/usb/a")).unwrap();
        assert_eq!((a.total(), a.nodes.len(), a.unread), (30, 2, 0));
        assert!(walked.map(Path::new("/usb/none")).is_none());
    }

    #[test]
    fn files_are_grouped_by_extension() {
        let of = |name: &str| Group::of(OsStr::new(name));
        assert_eq!(of("A.MKV"), Group::Media);
        assert_eq!(of("song.flac"), Group::Media);
        assert_eq!(of("pagefile.sys"), Group::Programs);
        assert_eq!(of("disk.vhdx"), Group::Archives);
        assert_eq!(of("a.tar.gz"), Group::Archives);
        assert_eq!(of("main.rs"), Group::Documents);
        assert_eq!(of("no extension"), Group::Other);
        assert_eq!(of("dot."), Group::Other);
    }
}
