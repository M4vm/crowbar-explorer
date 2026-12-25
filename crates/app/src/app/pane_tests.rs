//! The app without a window: what happens in a pane that has the keys, and
//! in those that do not. Only `logic` runs, nothing is drawn, and only
//! folders of the tests' own are touched.

use super::*;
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
