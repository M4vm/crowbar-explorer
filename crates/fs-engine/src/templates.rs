//! The user's template files: the ones "New file" offers, from the desktop's
//! Templates folder (`XDG_TEMPLATES_DIR` in `user-dirs.dirs`), as GNOME
//! Files does.
//!
//! Reads the disk: call it from a background thread, never the UI.
#![allow(clippy::disallowed_methods)] // Off the UI thread (module doc).

use crate::apps::Dirs;
use std::path::{Path, PathBuf};

/// The most offered: the menu is for a handful.
const MOST: usize = 50;

/// The template files, by name.
pub fn list() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let set = Dirs::from_env()
        .config
        .first()
        .and_then(|c| std::fs::read_to_string(c.join("user-dirs.dirs")).ok())
        .and_then(|text| folder_in(&text, &home));
    let folder = set.unwrap_or_else(|| home.join("Templates"));
    // The home folder itself is how "no such folder" is written.
    if folder == home {
        return Vec::new();
    }
    files_in(&folder)
}

/// `XDG_TEMPLATES_DIR="$HOME/Templates"`, as xdg-user-dirs writes it.
fn folder_in(text: &str, home: &Path) -> Option<PathBuf> {
    let value = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("XDG_TEMPLATES_DIR="))?
        .trim()
        .trim_matches('"');
    let path = match value.strip_prefix("$HOME") {
        // `components` drops a trailing slash.
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    path.is_absolute().then(|| path.components().collect())
}

/// Plain files; not hidden ones, nor KDE's descriptions of templates.
fn files_in(folder: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !e.file_name().as_encoded_bytes().starts_with(b"."))
        .map(|e| e.path())
        .filter(|p| p.extension().is_none_or(|e| e != "desktop") && p.is_file())
        .collect();
    found.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    found.truncate(MOST);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_read_as_the_desktop_writes_it() {
        let home = std::env::temp_dir();
        let of = |text: &str| folder_in(text, &home);
        assert_eq!(
            of("# note\nXDG_TEMPLATES_DIR=\"$HOME/My Templates\"\n"),
            Some(home.join("My Templates"))
        );
        assert_eq!(of("XDG_TEMPLATES_DIR=\"$HOME/\""), Some(home.clone()));
        assert_eq!(of("XDG_TEMPLATES_DIR=\"relative\""), None);
        assert_eq!(of("XDG_MUSIC_DIR=\"$HOME/Music\""), None);
    }

    #[test]
    fn only_plain_files_are_offered() {
        let dir = std::env::temp_dir().join(format!("crowbar-templates-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        for name in ["b.odt", "A.txt", ".hidden", "kde.desktop"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let names: Vec<_> = files_in(&dir)
            .iter()
            .map(|p| p.file_name().unwrap().to_owned())
            .collect();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(names, ["A.txt", "b.odt"]);
        assert!(files_in(&dir).is_empty());
    }
}
