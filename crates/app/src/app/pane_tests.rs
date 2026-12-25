//! The app without a window: what happens in a pane that has the keys, and
//! in those that do not. Only `logic` runs, nothing is drawn, and only
//! folders of the tests' own are touched.

use super::pane::TabKey;
use super::*;
use crate::ui::command_bar::Ask;
use crowbar_fs_engine::Op;
use eframe::App as _;
use std::path::Path;
use std::time::Duration;

/// The app on an empty folder of its own, deleted at the end.
struct Bench {
    ctx: egui::Context,
    app: CrowbarApp,
    dir: PathBuf,
}

impl Bench {
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn new(name: &str) -> Bench {
        let dir = std::env::temp_dir().join(format!("crowbar-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = egui::Context::default();
        let fonts = crate::Fonts {
            ui: None,
            semibold: None,
            mono: None,
            icons: None,
        };
        let app = CrowbarApp::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            dir.clone(),
            fonts,
            false,
            false,
            false,
            crate::theme::AccentWatch::spawn(),
        )
        .unwrap();
        let mut bench = Bench { ctx, app, dir };
        bench.listed(&[]);
        bench
    }

    fn frame(&mut self) {
        let app = &mut self.app;
        let mut out = self.ctx.run_ui(egui::RawInput::default(), |ui| {
            app.logic(ui.ctx(), &mut eframe::Frame::_new_kittest());
        });
        out.textures_delta.clear();
    }

    /// Frames until `done`; the time only ends a test that fails.
    fn until(&mut self, what: &str, mut done: impl FnMut(&mut CrowbarApp) -> bool) {
        let t = Instant::now();
        loop {
            self.frame();
            if done(&mut self.app) {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until the pane with the keys lists exactly `names`.
    fn listed(&mut self, names: &[&str]) {
        self.until(&format!("{names:?} listed"), |app| {
            *app.pane.folder.state() == LoadState::Done && names_in(&app.pane) == names
        });
    }

    fn key(&mut self, key: TabKey) {
        let ctx = self.ctx.clone();
        self.app.tab_command(&ctx, key);
    }

    /// Goes to `folder`, in the pane with the keys.
    fn go(&mut self, folder: &Path, names: &[&str]) {
        let ctx = self.ctx.clone();
        self.app.run(&ctx, NavCommand::Go(folder.to_path_buf()));
        self.listed(names);
    }

    /// Nobody tells the panes of changes, as in a folder that cannot be
    /// watched.
    fn unwatch(&mut self) {
        for pane in self.app.panes_mut() {
            pane.watcher = None;
        }
    }

    /// Files dropped on the pane with the keys, in the folder shown there.
    fn drop_here(&mut self, op: Op) {
        let into = self.app.pane.folder.path().to_path_buf();
        let dropped = crate::shell::dragdrop::Dropped { op, into };
        self.app.take_drop(dropped);
    }

    fn jobs_ended(&mut self) {
        self.until("the job ended", |app| app.queue_watch.is_empty());
    }

    #[allow(clippy::disallowed_methods)] // Test setup.
    fn write(&self, path: impl AsRef<Path>) -> PathBuf {
        let path = self.dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"text").unwrap();
        path
    }
}

impl Drop for Bench {
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The names a pane lists, sorted.
fn names_in(pane: &Pane) -> Vec<String> {
    let name = |(_, e): (usize, &crowbar_fs_engine::Entry)| e.name.to_string_lossy().into_owned();
    let mut names: Vec<String> = pane.folder.every().map(name).collect();
    names.sort();
    names
}

/// The names selected in a pane, sorted.
fn selected_in(pane: &Pane) -> Vec<String> {
    let entry = |flat| pane.folder.get(flat);
    let mut names: Vec<String> = pane
        .selection
        .flats()
        .filter_map(entry)
        .map(|e| e.name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
#[allow(clippy::disallowed_methods)] // Test setup.
fn a_match_is_the_item_named_after_a_refresh_too() {
    let mut b = Bench::new("suggest-item");
    for name in ["one.txt", "two.txt", "tune.txt", "tuna.txt"] {
        b.write(name);
    }
    b.listed(&["one.txt", "tuna.txt", "tune.txt", "two.txt"]);
    let ctx = b.ctx.clone();
    b.app.update_suggest(&ctx, "tu");
    // The first match, whichever it is, is deleted: the other items are at
    // other places in the list then.
    let ui::suggest::Item::Here(gone) = b.app.pane.suggest.items()[0].clone() else {
        panic!("a match in the folder");
    };
    let left = b.app.pane.suggest.items()[1].clone();
    std::fs::remove_file(b.dir.join(&gone)).unwrap();
    b.until("refreshed", |app| app.pane.folder.count() == 3);

    b.app
        .show_picked(Some(ui::suggest::Item::Here(gone.clone())));
    assert_eq!(selected_in(&b.app.pane), Vec::<String>::new());
    b.app.open_suggested(&ctx, ui::suggest::Item::Here(gone));
    assert_eq!(selected_in(&b.app.pane), Vec::<String>::new());
    let ui::suggest::Item::Here(name) = left.clone() else {
        panic!("two matches in the folder");
    };
    b.app.show_picked(Some(left));
    assert_eq!(selected_in(&b.app.pane), [name.to_string_lossy()]);
}

#[test]
fn what_an_operation_made_is_selected_where_it_was_started() {
    let mut b = Bench::new("made-tab");
    b.unwatch();
    let ctx = b.ctx.clone();
    b.app.command_bar(&ctx, Ask::NewFolder);
    // Another tab, on the same folder, has the keys when it ends.
    b.key(TabKey::New);
    b.app.pane.watcher = None;
    b.until("done", |app| app.running.is_empty());
    b.listed(&["New folder"]);
    assert!(selected_in(&b.app.pane).is_empty());
    assert!(b.app.pane.rename.is_none());

    b.key(TabKey::Show(0));
    b.until("selected", |app| selected_in(&app.pane) == ["New folder"]);
    assert!(b.app.pane.rename.is_none(), "its name took the keys");
}

#[test]
fn a_new_folder_is_named_where_the_keys_stayed() {
    let mut b = Bench::new("made-here");
    let ctx = b.ctx.clone();
    b.app.command_bar(&ctx, Ask::NewFolder);
    b.until("named", |app| app.pane.rename.is_some());
    assert_eq!(selected_in(&b.app.pane), ["New folder"]);
}

#[test]
fn a_job_selects_in_its_own_half_of_a_split() {
    let mut b = Bench::new("made-split");
    let file = b.write("sub/x.txt");
    b.listed(&["sub"]);
    b.key(TabKey::Split);
    let left = b.app.pane.id;
    b.drop_here(Op::Copy {
        sources: vec![file],
        dest: b.dir.clone(),
    });
    b.key(TabKey::OtherPane);
    let right = b.app.pane.id;
    b.jobs_ended();
    b.until("selected", |app| {
        app.on_pane(left, |app| selected_in(&app.pane) == ["x.txt"]) == Some(true)
    });
    b.listed(&["sub", "x.txt"]);
    assert!(selected_in(&b.app.pane).is_empty());
    assert_eq!((b.app.pane.id, b.app.tab().focus), (right, 1));
}

#[test]
fn every_pane_on_a_changed_folder_shows_it() {
    let mut b = Bench::new("changed-panes");
    let file = b.write("from/x.txt");
    let (from, to, other) = (b.dir.join("from"), b.dir.join("to"), b.dir.join("other"));
    b.write("to/y.txt");
    b.write("other/z.txt");
    b.listed(&["from", "other", "to"]);
    // One tab on each; the job is started in "to".
    b.go(&from, &["x.txt"]);
    b.key(TabKey::New);
    b.go(&other, &["z.txt"]);
    b.key(TabKey::New);
    b.go(&to, &["y.txt"]);
    b.unwatch();
    b.drop_here(Op::Move {
        sources: vec![file],
        dest: to,
    });
    b.key(TabKey::Show(1));
    b.jobs_ended();
    b.key(TabKey::Show(0));
    b.listed(&[]);
    b.key(TabKey::Show(2));
    b.listed(&["x.txt", "y.txt"]);
    b.until("selected", |app| selected_in(&app.pane) == ["x.txt"]);
}

#[test]
fn a_selection_changed_meanwhile_stays_in_other_panes_too() {
    let mut b = Bench::new("made-touched");
    let file = b.write("sub/x.txt");
    b.listed(&["sub"]);
    b.drop_here(Op::Copy {
        sources: vec![file],
        dest: b.dir.clone(),
    });
    let pane = &mut b.app.pane;
    pane.selection.click(&pane.folder, 0, Mods::default());
    b.key(TabKey::New);
    b.jobs_ended();
    b.key(TabKey::Show(0));
    b.listed(&["sub", "x.txt"]);
    assert_eq!(selected_in(&b.app.pane), ["sub"]);
}

#[test]
fn a_moved_tab_is_found_and_a_closed_one_is_no_trouble() {
    let mut b = Bench::new("made-moved");
    let file = b.write("sub/x.txt");
    b.listed(&["sub"]);
    let started = b.app.pane.id;
    let copy = Op::Copy {
        sources: vec![file],
        dest: b.dir.clone(),
    };
    b.drop_here(copy.clone());
    b.key(TabKey::New);
    b.key(TabKey::Move(0, 1));
    b.jobs_ended();
    b.key(TabKey::Show(1));
    assert_eq!(b.app.pane.id, started);
    b.until("selected", |app| selected_in(&app.pane) == ["x.txt"]);

    b.drop_here(copy);
    b.key(TabKey::Close);
    b.jobs_ended();
    assert!(!b.app.is_open(started));
    b.listed(&["sub", "x (2).txt", "x.txt"]);
    assert!(selected_in(&b.app.pane).is_empty());
}

/// "Extract all" on `photos.zip`, which holds `photos/a.txt`, asked for in
/// the pane with the keys. The archive is selected.
fn extract_all(b: &mut Bench) {
    let file = b.write("photos/a.txt");
    let zip = b.dir.join("photos.zip");
    let go_on = &mut |_, _| crowbar_fs_engine::ControlFlow::Continue(());
    crowbar_fs_engine::archive::compress_zip(&[file], &zip, go_on).unwrap();
    b.listed(&["photos", "photos.zip"]);
    b.app.choose_named("photos.zip".as_ref());
    let ctx = b.ctx.clone();
    b.app.command_bar(&ctx, Ask::ExtractAll);
}

/// Waits for the extraction, whose end is taken where the window is drawn.
fn extracted(b: &mut Bench) {
    let ctx = b.ctx.clone();
    b.until("extracted", |app| {
        let ended = app.extractions.poll();
        let any = !ended.is_empty();
        for finished in ended {
            app.extracted(&ctx, finished);
        }
        any
    });
}

#[test]
fn extract_all_goes_there_in_the_tab_that_started_it() {
    let mut b = Bench::new("extract-tab");
    extract_all(&mut b);
    b.key(TabKey::New);
    extracted(&mut b);
    assert_eq!(b.app.active, 1);
    assert_eq!(b.app.pane.history.current(), b.dir);
    assert!(b.app.notice.is_none());
    b.key(TabKey::Show(0));
    assert_eq!(b.app.pane.history.current(), b.dir.join("photos (2)"));
    b.listed(&["a.txt"]);
}

#[test]
fn extract_all_leaves_a_pane_that_went_elsewhere() {
    let mut b = Bench::new("extract-gone");
    extract_all(&mut b);
    let elsewhere = b.dir.join("photos");
    b.go(&elsewhere, &["a.txt"]);
    extracted(&mut b);
    assert_eq!(b.app.pane.history.current(), elsewhere);
    assert!(b.app.notice.is_some(), "says where it is");
}

#[test]
fn extract_all_of_a_closed_tab_moves_nobody() {
    let mut b = Bench::new("extract-closed");
    b.key(TabKey::New);
    b.listed(&[]);
    extract_all(&mut b);
    b.key(TabKey::Close);
    extracted(&mut b);
    assert_eq!(b.app.pane.history.current(), b.dir);
    assert!(b.app.notice.is_some());
}

/// Changes are let go by while a search is on its way: one that ends before
/// its first result leaves a folder that is listed again.
#[test]
fn a_search_ended_early_leaves_a_fresh_folder() {
    let mut b = Bench::new("search-early");
    b.write("a.txt");
    b.listed(&["a.txt"]);
    b.unwatch();
    let ctx = b.ctx.clone();
    let now = Instant::now();
    b.app.pane.search_box.set("nothing like it", false);
    b.app.search_changed(&ctx, now);
    b.app.step_refresh(&ctx, now + Duration::from_secs(1));
    let searching = |pane: &Pane| pane.pending.as_ref().is_some_and(FolderModel::is_results);
    assert!(searching(&b.app.pane) && b.app.pane.saved.is_none());

    b.write("b.txt");
    assert!(!b.app.end_search(&ctx), "no results were shown");
    assert!(!searching(&b.app.pane));
    b.listed(&["a.txt", "b.txt"]);
}
