use super::*;
use std::fs;

/// A folder of its own, removed at the end.
struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Temp {
        let dir = std::env::temp_dir().join(format!("crowbar-local-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tree")).unwrap();
        Temp(fs::canonicalize(dir).unwrap())
    }

    /// The folder indexed.
    fn tree(&self) -> PathBuf {
        self.0.join("tree")
    }

    fn file(&self) -> PathBuf {
        self.0.join("saved").join("index")
    }

    fn write(&self, path: &str, bytes: usize) {
        let path = self.tree().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    fn options(&self) -> Options {
        Options {
            root: self.tree(),
            home: Some(self.tree()),
            file: Some(self.file()),
            threads: 2,
            watches: 100,
            mounts: Some(IndexMounts::default()),
            rescan: RESCAN,
        }
    }

    fn start(&self, options: Options) -> LocalEngine {
        let engine = LocalEngine::start(options, || {}).unwrap();
        wait(|| engine.status()[0].state == VolumeState::Ready);
        engine
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wait(mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < until, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn find(engine: &LocalEngine, text: &str, scope: Option<&Path>) -> Vec<PathBuf> {
    let (total, items) = engine
        .search(
            &crate::Query::parse(text),
            scope,
            100,
            &AtomicBool::new(false),
        )
        .unwrap()
        .unwrap();
    assert_eq!(total, items.len() as u64);
    let mut paths: Vec<PathBuf> = items
        .into_iter()
        .map(|i| OsString::from_vec(i.path).into())
        .collect();
    paths.sort();
    paths
}

fn total(engine: &LocalEngine, folder: &Path) -> u64 {
    engine.folder_sizes(folder).unwrap().total
}

/// Checks the whole index against the disk.
fn assert_true_to_disk(shared: &Shared, root: &Path) {
    fn walk(dir: &Path, all: &mut Vec<PathBuf>) -> u64 {
        let mut bytes = 0;
        for e in fs::read_dir(dir).unwrap().flatten() {
            all.push(e.path());
            bytes += if e.file_type().unwrap().is_dir() {
                walk(&e.path(), all)
            } else {
                e.metadata().unwrap().len()
            };
        }
        bytes
    }
    let mut disk = Vec::new();
    let bytes = walk(root, &mut disk);
    disk.sort();
    let tree = shared.read();
    let mut have: Vec<PathBuf> = tree.ix.slots().map(|s| tree.path(s).unwrap()).collect();
    have.sort();
    assert_eq!(have, disk);
    assert_eq!(tree.ix.size(tree.ix.root_slot()), Some(bytes));
    // The chains hold every node once, too.
    let chained: usize = tree
        .all_folders()
        .iter()
        .map(|&f| tree.children(f).count())
        .sum();
    assert_eq!(chained, disk.len());
}

#[test]
fn names_of_any_bytes_are_found_and_open() {
    let t = Temp::new("bytes");
    let odd = std::ffi::OsStr::from_bytes(b"caf\xe9 report\\1.txt");
    fs::write(t.tree().join(odd), b"abc").unwrap();
    t.write("Déjà/Über report.TXT", 5);
    let engine = t.start(t.options());
    let found = find(&engine, "report", None);
    assert_eq!(found.len(), 2);
    assert!(found.contains(&t.tree().join(odd)));
    assert!(found.iter().all(|p| fs::read(p).is_ok()));
    assert_eq!(find(&engine, "über", None).len(), 1);
    // The same after saving and loading.
    drop(engine);
    assert!(t.file().exists());
    let engine = t.start(t.options());
    assert!(engine.status()[0].detail.starts_with("loaded"));
    assert_eq!(find(&engine, "report", None), found);
    assert_eq!(total(&engine, &t.tree()), 8);
}

#[test]
fn a_deep_tree_is_read() {
    let t = Temp::new("deep");
    // Close to the longest path the system takes.
    let deep = vec!["a-folder-name"; 270].join("/");
    t.write(&format!("{deep}/needle.txt"), 7);
    let engine = t.start(t.options());
    assert_eq!(
        find(&engine, "needle", None),
        [t.tree().join(&deep).join("needle.txt")]
    );
    assert_eq!(total(&engine, &t.tree().join("a-folder-name")), 7);
}

#[test]
fn a_scope_and_folder_sizes_follow_links_and_say_what_is_missing() {
    let t = Temp::new("scope");
    t.write("a/one.txt", 10);
    t.write("a/sub/Cargo.toml", 20);
    t.write("b/one.txt", 5);
    std::os::unix::fs::symlink(t.tree().join("a"), t.tree().join("link")).unwrap();
    let engine = t.start(t.options());
    assert_eq!(find(&engine, "one", None).len(), 2);
    let a = t.tree().join("a");
    assert_eq!(find(&engine, "one", Some(&a)), [a.join("one.txt")]);
    // Through the link: shown below the link.
    let link = t.tree().join("link");
    assert_eq!(find(&engine, "one", Some(&link)), [link.join("one.txt")]);
    let sizes = engine.folder_sizes(&a).unwrap();
    assert_eq!(sizes.total, 30);
    assert_eq!(sizes.folders, [("sub".into(), Some(20), Some(Badge::Rust))]);
    let outside = engine.folder_sizes(&t.0);
    assert_eq!(outside, Err(Miss::NotCovered));
    let cancel = AtomicBool::new(false);
    let file = engine.search(
        &crate::Query::parse("x"),
        Some(&a.join("one.txt")),
        1,
        &cancel,
    );
    assert_eq!(file.unwrap_err(), Miss::NotCovered);
}

#[test]
fn changes_in_watched_folders_show_up_at_once() {
    let t = Temp::new("follow");
    t.write("docs/old.txt", 10);
    t.write("docs/deep/x.txt", 1);
    let engine = t.start(t.options());
    let root = t.tree();
    // A new file, a new folder with files made right after it, a file that grew.
    t.write("docs/new.txt", 100);
    t.write("made/just/now/inner.txt", 50);
    t.write("docs/old.txt", 1000);
    wait(|| find(&engine, "inner", None).len() == 1 && total(&engine, &root) == 1151);
    let recent: Vec<_> = engine.recent_changes(10);
    assert_eq!(recent.len(), 4, "{recent:?}");
    // Renamed, moved and deleted.
    fs::rename(root.join("docs/new.txt"), root.join("docs/newer.txt")).unwrap();
    fs::rename(root.join("docs/deep"), root.join("made/deep")).unwrap();
    fs::remove_file(root.join("docs/old.txt")).unwrap();
    wait(|| total(&engine, &root) == 151 && find(&engine, "newer", None).len() == 1);
    wait(|| find(&engine, "x.txt", None) == [root.join("made/deep/x.txt")]);
    // In the folder that moved.
    t.write("made/deep/y.txt", 9);
    wait(|| total(&engine, &root) == 160);
    // A folder in place of a file, and the other way round.
    fs::remove_file(root.join("docs/newer.txt")).unwrap();
    fs::create_dir(root.join("docs/newer.txt")).unwrap();
    fs::remove_dir_all(root.join("made")).unwrap();
    fs::write(root.join("made"), b"1").unwrap();
    wait(|| total(&engine, &root) == 1);
    assert_true_to_disk(&engine.shared, &root);
    assert_eq!(
        engine.recent_changes(10).len(),
        1,
        "gone files are left out"
    );
}

#[test]
fn dates_follow_the_disk_and_are_saved() {
    let t = Temp::new("dates");
    t.write("a/one.txt", 1);
    let one = t.tree().join("a/one.txt");
    // Both dates, as programs that copy set them (one alone counts as a
    // write). The handle writes nothing, so closing it is no event.
    let set = |path: &Path, seconds| {
        let file = fs::File::open(path).unwrap();
        let time = std::time::UNIX_EPOCH + Duration::from_secs(seconds);
        let times = fs::FileTimes::new().set_accessed(time).set_modified(time);
        file.set_times(times).unwrap();
    };
    set(&one, 1_000_000_000);
    let engine = t.start(t.options());
    let date = |engine: &LocalEngine, path: &Path| {
        let tree = engine.shared.read();
        tree.ix.modified(tree.slot_of(path)?)
    };
    assert_eq!(date(&engine, &one), Some(1_000_000_000));
    assert_eq!(date(&engine, &t.tree().join("a")), None);
    set(&one, 1_100_000_000);
    wait(|| date(&engine, &one) == Some(1_100_000_000));
    // A new file that gets an old date, as a copy does.
    t.write("a/copy.txt", 5);
    let copy = t.tree().join("a/copy.txt");
    wait(|| date(&engine, &copy).is_some());
    set(&copy, 900_000_000);
    wait(|| date(&engine, &copy) == Some(900_000_000));
    drop(engine);
    let engine = t.start(Options {
        watches: 0,
        ..t.options()
    });
    assert!(engine.status()[0].detail.starts_with("loaded"));
    assert_eq!(date(&engine, &one), Some(1_100_000_000));
    assert_eq!(date(&engine, &copy), Some(900_000_000));
}

#[test]
fn results_carry_sizes_and_dates() {
    use std::os::unix::fs::MetadataExt;
    let t = Temp::new("details");
    t.write("thing/thing.txt", 70);
    t.write("thing/empty thing", 0);
    let engine = t.start(t.options());
    let details = |engine: &LocalEngine| {
        let never = AtomicBool::new(false);
        let found = engine.search(&crate::Query::parse("thing"), None, 9, &never);
        let (_, mut items) = found.unwrap().unwrap();
        items.sort_by(|a, b| a.path.cmp(&b.path));
        items
    };
    let items = details(&engine);
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].details, None, "a folder");
    for item in &items[1..] {
        let known = item.details.unwrap();
        let disk = fs::metadata(std::ffi::OsStr::from_bytes(&item.path)).unwrap();
        assert_eq!(known.size, disk.len());
        assert_eq!(i64::from(known.modified.get()), disk.mtime());
    }
    // Loaded and not looked over yet, it does not say.
    engine.shared.set(VolumeState::Rebuilding, "");
    assert!(details(&engine).iter().all(|i| i.details.is_none()));
}

#[test]
fn the_next_start_finds_what_changed_meanwhile() {
    let t = Temp::new("restart");
    for i in 0..50 {
        t.write(&format!("d{i}/a/f.txt"), i);
    }
    drop(t.start(t.options()));
    let root = t.tree();
    t.write("d1/a/added.txt", 3);
    fs::remove_dir_all(root.join("d2")).unwrap();
    fs::rename(root.join("d3"), root.join("moved")).unwrap();
    // Without watches: only by the folders' times.
    let options = Options {
        watches: 0,
        ..t.options()
    };
    let engine = t.start(options);
    assert!(engine.status()[0].detail.starts_with("loaded"));
    assert_true_to_disk(&engine.shared, &root);
}

#[test]
fn a_look_and_a_rescan_find_changes_without_watches() {
    let t = Temp::new("look");
    t.write("a/b/c.txt", 1);
    let options = Options {
        watches: 0,
        file: None,
        rescan: Duration::from_millis(200),
        ..t.options()
    };
    let engine = t.start(options.clone());
    t.write("a/b/d.txt", 2);
    wait(|| find(&engine, "d.txt", None).len() == 1);
    drop(engine);
    // Asking for a folder's sizes has it looked at.
    let engine = t.start(Options {
        rescan: RESCAN,
        ..options
    });
    t.write("a/b/e.txt", 4);
    wait(|| total(&engine, &t.tree().join("a")) == 7);
}

#[test]
fn a_damaged_file_is_not_used() {
    let t = Temp::new("damaged");
    t.write("a/one.txt", 10);
    drop(t.start(t.options()));
    let good = fs::read(t.file()).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(fs::metadata(t.file()).unwrap().mode() & 0o777, 0o600);
    let middle = good.len() / 2;
    let mut flipped = good.clone();
    flipped[middle] ^= 0x10;
    let mut old = good.clone();
    old[8] = 99;
    let cut = good[..middle].to_vec();
    for bad in [flipped, old, cut, b"CRW".to_vec(), Vec::new()] {
        fs::write(t.file(), &bad).unwrap();
        assert!(file::read(&t.file()).is_err());
        let engine = t.start(t.options());
        assert!(engine.status()[0].detail.starts_with("read"));
        assert_eq!(find(&engine, "one", None).len(), 1);
    }
    // It was written again.
    assert!(file::read(&t.file()).is_ok());
    // Left by one that was killed (no process has this number).
    let left = t.file().with_file_name("index.4194999.tmp");
    fs::write(&left, b"half").unwrap();
    drop(t.start(t.options()));
    assert!(!left.exists());
    forget(&t.file()).unwrap();
    assert!(!t.file().exists());
    forget(&t.file()).unwrap();
}

#[test]
fn a_checksum_that_fits_does_not_make_nonsense_safe() {
    // What a crafted file could say: every lookup stays in range.
    let mut tree = Tree::new("/".into()).unwrap();
    let mut listing = tree::Listing::default();
    listing.push(scan::folder(b"a"));
    let root = tree.ix.root_slot();
    let a = tree.apply(root, 1, &listing).new[0];
    tree.apply(a, 1, &listing);
    let saved = || tree.to_saved().unwrap();
    assert!(Tree::from_saved(saved()).is_ok());
    let mut looped = saved();
    looped.index.nodes[1].parent = 2;
    assert!(Tree::from_saved(looped).is_err());
    let mut orphan = saved();
    orphan.index.nodes[2].parent = u32::MAX;
    assert!(Tree::from_saved(orphan).is_err());
    let mut far = saved();
    far.stamps.push((900, 1));
    far.recent = vec![(900, 1), (0, 1)];
    let far = Tree::from_saved(far).unwrap();
    assert_eq!(far.recent().count(), 0);
}

#[test]
fn unreadable_folders_are_passed_over_and_say_so() {
    use std::os::unix::fs::PermissionsExt;
    if crowbar_fs_engine::is_root() {
        return; // root reads everything
    }
    let t = Temp::new("denied");
    t.write("open/a.txt", 1);
    t.write("shut/b.txt", 2);
    let shut = t.tree().join("shut");
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o000)).unwrap();
    let engine = t.start(t.options());
    assert_eq!(find(&engine, "txt", None).len(), 1);
    let sizes = engine.folder_sizes(&t.tree()).unwrap();
    assert!(sizes.folders.contains(&("shut".into(), None, None)));
    assert_eq!(engine.folder_sizes(&shut), Err(Miss::NotCovered));
    drop(engine);
    // Opened up while Crowbar was not running.
    fs::set_permissions(&shut, fs::Permissions::from_mode(0o755)).unwrap();
    let engine = t.start(t.options());
    assert_eq!(find(&engine, "txt", None).len(), 2);
}

#[test]
fn mounts_that_are_not_read_are_left_alone() {
    let t = Temp::new("mounts");
    t.write("nas/x.txt", 1);
    t.write("run/media/disk/y.txt", 2);
    t.write("run/other.txt", 4);
    t.write(".snapshots/1/y.txt", 8);
    let mounts = IndexMounts::for_test(
        vec![t.tree().join("nas"), t.tree().join("run")],
        vec![t.tree().join("run/media/disk")],
    );
    let engine = t.start(Options {
        mounts: Some(mounts),
        ..t.options()
    });
    assert_eq!(
        find(&engine, "txt", None),
        [t.tree().join("run/media/disk/y.txt")]
    );
    assert_eq!(
        engine.folder_sizes(&t.tree().join("nas")),
        Err(Miss::NotCovered)
    );
}

/// The thread that keeps the index, run by hand: everything is read.
fn keeper(options: Options) -> Keeper {
    let mut k = Keeper::new(options, Box::new(|| {})).unwrap();
    let root = k.shared.read().ix.root_slot();
    k.start(Why::Build, vec![root], true);
    while k.work() {}
    assert!(k.is_ready());
    k
}

#[test]
fn a_disk_mounted_later_is_watched() {
    let t = Temp::new("mounted");
    t.write("disk/a/old.txt", 1);
    let disk = t.tree().join("disk");
    let without = IndexMounts::for_test(vec![disk.clone()], Vec::new());
    let mut k = keeper(Options {
        mounts: Some(without.clone()),
        ..t.options()
    });
    let slot = |k: &Keeper, path: &Path| k.shared.read().slot_of(path);
    let file = disk.join("a/new.txt");
    assert_eq!(slot(&k, &disk.join("a")), None);
    k.set_mounts(IndexMounts::for_test(Vec::new(), vec![disk.clone()]));
    while k.work() {}
    let a = slot(&k, &disk.join("a")).unwrap();
    assert!(k.watches.has(a) && k.watches.has(slot(&k, &disk).unwrap()));
    // Followed from now on, without another look at all folders.
    fs::write(&file, b"new").unwrap();
    wait(|| {
        k.work();
        slot(&k, &file).is_some()
    });
    // Unmounted: nothing there is watched any more.
    k.set_mounts(without);
    while k.work() {}
    assert!(!k.watches.has(a) && !k.watches.has(slot(&k, &disk).unwrap()));
}

#[test]
fn a_listing_does_not_undo_what_changed_after_it() {
    let t = Temp::new("older");
    t.write("docs/gone.txt", 1);
    t.write("docs/grown.txt", 1);
    t.write("docs/same.txt", 1);
    t.write("docs/again/inner.txt", 1);
    let mut k = keeper(t.options());
    let docs = t.tree().join("docs");
    let slot = |k: &Keeper, name: &str| k.shared.read().slot_of(&docs.join(name));
    // Read, but the answer waits.
    let again = slot(&k, "again").unwrap();
    k.queue = vec![(slot(&k, "").unwrap(), true)];
    k.hand_out();
    let listed = k.pool.answers.recv().unwrap();
    k.out -= 1;
    // Meanwhile this happens, and the watch tells.
    fs::write(docs.join("new.txt"), b"new").unwrap();
    fs::create_dir(docs.join("made")).unwrap();
    fs::write(docs.join("grown.txt"), b"grown").unwrap();
    fs::remove_file(docs.join("gone.txt")).unwrap();
    let size = |k: &Keeper, name| slot(k, name).and_then(|s| k.shared.read().ix.size(s));
    wait(|| {
        k.follow();
        size(&k, "new.txt") == Some(3)
            && size(&k, "grown.txt") == Some(5)
            && slot(&k, "made").is_some()
            && slot(&k, "gone.txt").is_none()
    });
    let made = slot(&k, "made");
    k.take(listed);
    assert_eq!(size(&k, "new.txt"), Some(3));
    assert_eq!(size(&k, "grown.txt"), Some(5));
    assert_eq!(size(&k, "same.txt"), Some(1));
    assert_eq!(slot(&k, "made"), made, "kept, not read anew");
    assert_eq!(slot(&k, "gone.txt"), None);
    // A reader missed this folder, but it is there (again).
    k.take(vec![(again, Read::Gone)]);
    assert_eq!(slot(&k, "again"), Some(again));
    while k.work() {}
    assert!(k.asked.is_empty());
    assert_true_to_disk(&k.shared, &t.tree());
}

#[test]
fn too_few_watches_and_lost_events_are_made_up_for() {
    let t = Temp::new("few");
    for i in 0..20 {
        t.write(&format!("d{i}/f.txt"), 1);
    }
    let options = Options {
        watches: 3,
        rescan: Duration::from_millis(300),
        ..t.options()
    };
    let engine = t.start(options);
    for i in 0..20 {
        t.write(&format!("d{i}/new/g.txt"), 1);
    }
    wait(|| find(&engine, "g.txt", None).len() == 20);
    assert_true_to_disk(&engine.shared, &t.tree());
}

#[test]
fn a_flood_of_changes_ends_up_right() {
    let t = Temp::new("flood");
    t.write("busy/keep.txt", 1);
    let engine = t.start(Options {
        rescan: Duration::from_secs(1),
        ..t.options()
    });
    // More events than the queue holds (16,384), and two rounds of the same
    // names, so that adds and removals mix.
    for round in 0..2 {
        for i in 0..6000 {
            let path = t.tree().join("busy").join(format!("f{i}"));
            fs::write(&path, vec![b'x'; round + 1]).unwrap();
            if (i + round) % 3 == 0 {
                fs::remove_file(&path).unwrap();
            }
        }
    }
    fs::write(t.tree().join("busy/last"), b"").unwrap();
    let on_disk = fs::read_dir(t.tree().join("busy")).unwrap().count();
    let have = || {
        let tree = engine.shared.read();
        let busy = tree.slot_of(&t.tree().join("busy")).unwrap();
        let n = tree.children(busy).count();
        n
    };
    // Lost events are made up for by a look at all folders.
    wait(|| have() == on_disk);
}

#[test]
fn removed_files_give_their_room_back() {
    let t = Temp::new("compact");
    for i in 0..3 {
        t.write(&format!("keep{i}/f.txt"), 10);
    }
    let mut tree = Tree::new("/".into()).unwrap();
    let root = tree.ix.root_slot();
    let mut many = tree::Listing::default();
    for i in 0..12_000 {
        many.push(scan::folder(format!("gone{i}").as_bytes()));
    }
    many.push(scan::folder(b"keep"));
    let keep = *tree.apply(root, 5, &many).new.last().unwrap();
    let mut one = tree::Listing::default();
    one.push(tree::Found {
        name: b"f.txt",
        attributes: 0,
        size: 10,
        modified: 50,
    });
    tree.apply(keep, 7, &one);
    tree.ix.start_totals();
    let mut only = tree::Listing::default();
    only.push(scan::folder(b"keep"));
    assert_eq!(tree.apply(root, 6, &only).gone.len(), 12_000);
    assert!(tree.is_wasteful());
    let before = tree.memory();
    let moved = tree.compact().unwrap();
    assert!(!tree.is_wasteful() && tree.memory() < before / 10);
    let keep = moved[keep as usize];
    assert_eq!(tree.stamp(keep), Some(7));
    let f = tree.child(keep, b"f.txt").unwrap();
    assert_eq!(tree.path(f), Some("/keep/f.txt".into()));
    assert_eq!(tree.ix.size(tree.ix.root_slot()), Some(10));
    assert_eq!(tree.recent().collect::<Vec<_>>(), [(f, 50)]);
    // New ones after it do not get in the way of saving.
    tree.apply(keep, 8, &many);
    let saved = tree.to_saved().unwrap();
    assert_eq!(Tree::from_saved(saved).unwrap().ix.len(), tree.ix.len());
}

#[test]
fn stopping_is_quick_in_the_middle_of_the_first_read() {
    let t = Temp::new("stop");
    for i in 0..300 {
        t.write(&format!("d{}/e{i}/f.txt", i % 10), 1);
    }
    let engine = LocalEngine::start(t.options(), || {}).unwrap();
    let started = Instant::now();
    drop(engine);
    assert!(started.elapsed() < Duration::from_millis(600));
}
