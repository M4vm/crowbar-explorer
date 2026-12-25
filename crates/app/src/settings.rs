//! The settings, remembered between runs.
//!
//! Kept in `%LOCALAPPDATA%\Crowbar Explorer\settings.txt`, read and written
//! on threads by `keep` ([`SettingsLoad`], [`SettingsSaver`]). Plain text,
//! one setting a line:
//!
//! ```text
//! crowbar-settings 1
//! theme<tab>system
//! material-icons<tab>on
//! verify-copies<tab>off
//! nav-pane<tab>on
//! preview-pane<tab>on
//! nav-width<tab>240
//! preview-width<tab>270
//! window<tab>120<tab>80<tab>1220<tab>800<tab>normal
//! updates<tab>on
//! updates-checked<tab>1765800000
//! updates-latest<tab>1.7.0
//! updates-dismissed<tab>1.7.0
//! search-index<tab>on
//! one-window<tab>on
//! ```
//!
//! The window line is Windows' placement (`shell::placement`): the restored
//! rectangle in physical pixels, then `normal` or `maximized`.
//!
//! A setting missing or not understood keeps its default, so a file from an
//! older or newer build still reads. A window writes only the lines it
//! changed, so two windows do not undo each other's settings.

use crate::keep::Kept;
use crate::shell::placement::Placement;
use crate::updates::Version;
use std::collections::HashSet;
use std::path::PathBuf;

const HEADER: &str = "crowbar-settings 1";

/// Light, dark, or as Windows is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    pub fn of(preference: egui::ThemePreference) -> Theme {
        match preference {
            egui::ThemePreference::System => Theme::System,
            egui::ThemePreference::Light => Theme::Light,
            egui::ThemePreference::Dark => Theme::Dark,
        }
    }

    pub fn preference(self) -> egui::ThemePreference {
        match self {
            Theme::System => egui::ThemePreference::System,
            Theme::Light => egui::ThemePreference::Light,
            Theme::Dark => egui::ThemePreference::Dark,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
    }

    fn named(name: &str) -> Option<Theme> {
        Some(match name {
            "system" => Theme::System,
            "light" => Theme::Light,
            "dark" => Theme::Dark,
            _ => return None,
        })
    }
}

/// Every setting kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub theme: Theme,
    /// Windows' accent colour, or Crowbar's signal orange.
    pub windows_accent: bool,
    /// Material Icon Theme's icons, or Windows' own.
    pub material_icons: bool,
    /// Each copy is read back and compared.
    pub verify_copies: bool,
    pub nav_pane: bool,
    pub preview_pane: bool,
    /// The panes' widths, in points.
    pub nav_width: f32,
    pub preview_width: f32,
    /// Where the window was; none: Windows' default place.
    pub window: Option<Placement>,
    /// GitHub is asked once a day for a newer version (`updates`).
    pub updates: bool,
    /// When it last answered, seconds since 1970; 0: never.
    pub updates_checked: u64,
    /// The newest version it named, and the one waved away.
    pub updates_latest: Option<Version>,
    pub updates_dismissed: Option<Version>,
    /// The index of this computer's disks (Linux only).
    pub search_index: bool,
    /// Folders opened from other programs come as tabs (one_window.rs).
    pub one_window: bool,
}

pub const NAV_WIDTH: f32 = 240.0;
pub const PREVIEW_WIDTH: f32 = 270.0;

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::System,
            windows_accent: false,
            material_icons: true,
            verify_copies: false,
            nav_pane: true,
            preview_pane: true,
            nav_width: NAV_WIDTH,
            preview_width: PREVIEW_WIDTH,
            window: None,
            updates: true,
            updates_checked: 0,
            updates_latest: None,
            updates_dismissed: None,
            search_index: true,
            one_window: true,
        }
    }
}

/// Where the settings are kept; none without %LOCALAPPDATA%.
pub fn default_file() -> Option<PathBuf> {
    crate::keep::file_of(<Settings as Kept>::NAME)
}

/// The settings file being read.
pub type SettingsLoad = crate::keep::Load<Settings>;
/// Writes the settings as they change, on a thread.
pub type SettingsSaver = crate::keep::Saver<Settings>;

fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

/// A width from the file: a finite number of points in a sane range.
fn width(value: &str) -> Option<f32> {
    let w = value.parse::<f32>().ok()?;
    (w.is_finite() && (100.0..=2000.0).contains(&w)).then_some(w)
}

fn window_of(value: &str) -> Option<Placement> {
    let mut f = value.split('\t');
    let mut n = || f.next()?.parse::<i32>().ok();
    let (left, top, right, bottom) = (n()?, n()?, n()?, n()?);
    let maximized = match f.next()? {
        "maximized" => true,
        "normal" => false,
        _ => return None,
    };
    let p = Placement {
        left,
        top,
        right,
        bottom,
        maximized,
    };
    p.is_sane().then_some(p)
}

fn flag(value: &str) -> Option<bool> {
    match value {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

impl Kept for Settings {
    const NAME: &'static str = "settings";

    fn format(&self) -> String {
        let mut text = format!(
            "{HEADER}\n\
             theme\t{}\n\
             accent\t{}\n\
             material-icons\t{}\n\
             verify-copies\t{}\n\
             nav-pane\t{}\n\
             preview-pane\t{}\n\
             nav-width\t{}\n\
             preview-width\t{}\n",
            self.theme.name(),
            if self.windows_accent {
                "windows"
            } else {
                "signal"
            },
            on_off(self.material_icons),
            on_off(self.verify_copies),
            on_off(self.nav_pane),
            on_off(self.preview_pane),
            self.nav_width.round(),
            self.preview_width.round(),
        );
        if let Some(w) = &self.window {
            text.push_str(&format!(
                "window\t{}\t{}\t{}\t{}\t{}\n",
                w.left,
                w.top,
                w.right,
                w.bottom,
                if w.maximized { "maximized" } else { "normal" }
            ));
        }
        text.push_str(&format!("updates\t{}\n", on_off(self.updates)));
        if self.updates_checked > 0 {
            text.push_str(&format!("updates-checked\t{}\n", self.updates_checked));
        }
        if let Some(v) = self.updates_latest {
            text.push_str(&format!("updates-latest\t{v}\n"));
        }
        if let Some(v) = self.updates_dismissed {
            text.push_str(&format!("updates-dismissed\t{v}\n"));
        }
        if cfg!(target_os = "linux") {
            text.push_str(&format!("search-index\t{}\n", on_off(self.search_index)));
        }
        text.push_str(&format!("one-window\t{}\n", on_off(self.one_window)));
        text
    }

    /// `file` with the lines that differ between `base` and this state; the
    /// rest stays as another window, or a newer build, left it.
    fn merged(&self, base: Option<&Self>, file: &str) -> String {
        let Some(base) = base.filter(|_| Self::parse(file).is_some()) else {
            return self.format();
        };
        let (old, new) = (base.format(), self.format());
        let key = |line: &str| line.split('\t').next().unwrap_or(line).to_owned();
        let in_new: HashSet<&str> = new.lines().collect();
        let in_old: HashSet<&str> = old.lines().collect();
        let changed: Vec<&str> = new.lines().filter(|l| !in_old.contains(l)).collect();
        let gone: HashSet<String> = old
            .lines()
            .filter(|l| !in_new.contains(l))
            .chain(changed.iter().copied())
            .map(key)
            .collect();
        let mut out = String::new();
        for line in file
            .lines()
            .filter(|l| !gone.contains(&key(l)))
            .chain(changed)
        {
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// None unless it is our file; inside it, what is not understood keeps
    /// its default.
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()?.trim_end() != HEADER {
            return None;
        }
        let mut s = Settings::default();
        for line in lines {
            let Some((key, value)) = line.trim_end().split_once('\t') else {
                continue;
            };
            match key {
                "theme" => {
                    if let Some(t) = Theme::named(value) {
                        s.theme = t;
                    }
                }
                "accent" => match value {
                    "windows" => s.windows_accent = true,
                    "signal" => s.windows_accent = false,
                    _ => {}
                },
                "material-icons" => s.material_icons = flag(value).unwrap_or(s.material_icons),
                "verify-copies" => s.verify_copies = flag(value).unwrap_or(s.verify_copies),
                "nav-pane" => s.nav_pane = flag(value).unwrap_or(s.nav_pane),
                "preview-pane" => s.preview_pane = flag(value).unwrap_or(s.preview_pane),
                "nav-width" => s.nav_width = width(value).unwrap_or(s.nav_width),
                "preview-width" => s.preview_width = width(value).unwrap_or(s.preview_width),
                "window" => s.window = window_of(value).or(s.window),
                "updates" => s.updates = flag(value).unwrap_or(s.updates),
                "updates-checked" => s.updates_checked = value.parse().unwrap_or(0),
                "updates-latest" => s.updates_latest = Version::parse(value),
                "search-index" => s.search_index = flag(value).unwrap_or(s.search_index),
                "one-window" => s.one_window = flag(value).unwrap_or(s.one_window),
                "updates-dismissed" => s.updates_dismissed = Version::parse(value),
                _ => {}
            }
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn changed() -> Settings {
        Settings {
            theme: Theme::Light,
            windows_accent: true,
            material_icons: false,
            verify_copies: true,
            nav_pane: false,
            preview_pane: false,
            nav_width: 300.0,
            preview_width: 410.0,
            window: Some(Placement {
                left: -1800,
                top: 40,
                right: -200,
                bottom: 1000,
                maximized: true,
            }),
            updates: false,
            updates_checked: 1_765_800_000,
            updates_latest: Some(Version(1, 7, 0)),
            updates_dismissed: Some(Version(1, 6, 9)),
            search_index: !cfg!(target_os = "linux"),
            one_window: false,
        }
    }

    #[test]
    fn settings_come_back_as_they_were_kept() {
        for s in [Settings::default(), changed()] {
            let text = s.format();
            assert!(text.starts_with("crowbar-settings 1\n"));
            assert_eq!(Settings::parse(&text), Some(s));
        }
    }

    #[test]
    fn what_is_missing_or_odd_keeps_its_default() {
        assert_eq!(Settings::parse(""), None);
        assert_eq!(Settings::parse("crowbar-tabs 1\ntheme\tdark\n"), None);
        let s = Settings::parse(
            "crowbar-settings 1\n\
             theme\tpurple\n\
             material-icons\tmaybe\n\
             verify-copies\ton\n\
             nav-width\t5\n\
             preview-width\tNaN\n\
             window\t0\t0\t10\t10\tnormal\n\
             colour\tred\n\
             nonsense\n",
        )
        .expect("our file");
        assert_eq!(
            s,
            Settings {
                verify_copies: true,
                ..Settings::default()
            }
        );
        // Windows line ends.
        let s = Settings::parse("crowbar-settings 1\r\ntheme\tdark\r\n").expect("our file");
        assert_eq!(s.theme, Theme::Dark);
    }

    #[test]
    fn themes_map_both_ways() {
        for t in [Theme::System, Theme::Light, Theme::Dark] {
            assert_eq!(Theme::of(t.preference()), t);
        }
    }

    #[test]
    fn the_saver_writes_and_the_loader_reads() {
        let dir = std::env::temp_dir().join(format!("crowbar-settings-{}", std::process::id()));
        let file = dir.join("settings.txt");
        let mut saver = SettingsSaver::start(Some(file.clone()));
        saver.save(Settings::default());
        saver.save(changed());
        drop(saver); // waits for the last write
        let loaded = SettingsLoad::spawn(file).take(Duration::from_secs(5));
        assert_eq!(loaded, Ok(Some(changed())));
        #[allow(clippy::disallowed_methods)] // test clean-up
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_windows_keep_each_others_settings() {
        let dir = std::env::temp_dir().join(format!("crowbar-settings2-{}", std::process::id()));
        let file = dir.join("settings.txt");
        let start = Settings {
            updates_dismissed: Some(Version(1, 6, 9)),
            ..Settings::default()
        };
        let mut first = SettingsSaver::start(Some(file.clone()));
        first.save(start.clone());
        drop(first);
        let (mut a, mut b) = (
            SettingsSaver::start(Some(file.clone())),
            SettingsSaver::start(Some(file.clone())),
        );
        a.known(start.clone());
        b.known(start.clone());
        a.save(Settings {
            theme: Theme::Dark,
            updates_dismissed: None,
            ..start.clone()
        });
        drop(a);
        b.save(Settings {
            nav_width: 300.0,
            ..start.clone()
        });
        drop(b);
        let loaded = SettingsLoad::spawn(file).take(Duration::from_secs(5));
        let both = Settings {
            theme: Theme::Dark,
            nav_width: 300.0,
            ..Settings::default()
        };
        assert_eq!(loaded, Ok(Some(both)));
        #[allow(clippy::disallowed_methods)] // test clean-up
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_changed_lines_are_written() {
        let base = Settings::default();
        let new = Settings {
            theme: Theme::Dark,
            ..Settings::default()
        };
        // What a newer build keeps stays.
        let file = "crowbar-settings 1\ntheme\tlight\nverify-copies\ton\ncolour\tred\n";
        assert_eq!(
            new.merged(Some(&base), file),
            "crowbar-settings 1\nverify-copies\ton\ncolour\tred\ntheme\tdark\n"
        );
        assert_eq!(new.merged(Some(&base), "not ours"), new.format());
    }
}
