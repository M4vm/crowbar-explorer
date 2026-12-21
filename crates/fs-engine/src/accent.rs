//! The desktop's accent colour (Linux): KDE's from `kdeglobals`, GNOME's
//! from its settings.
//!
//! Reads the disk and may start `gsettings`: call it from a background
//! thread, never the UI.
#![allow(clippy::disallowed_methods)] // Off the UI thread (module doc).

use crate::apps::Dirs;
use crate::icon_theme::{asked, on_desktop, setting};
use std::path::PathBuf;
use std::time::SystemTime;

/// The accent, as red, green and blue; none if the desktop has none.
pub fn accent() -> Option<[u8; 3]> {
    let dirs = Dirs::from_env();
    if on_desktop(&dirs, &["kde"]) {
        // The colour picked, else the colour scheme's selection.
        let read = |section, key| setting(kde_files(&dirs).into_iter(), section, key);
        return read("General", "AccentColor")
            .and_then(|v| rgb(&v))
            .or_else(|| rgb(&read("Colors:Selection", "BackgroundNormal")?));
    }
    named(&asked(
        "gsettings",
        &["get", "org.gnome.desktop.interface", "accent-color"],
    )?)
}

/// Changes when the desktop's settings do; cheap enough to ask for often.
pub fn stamp() -> Vec<Option<SystemTime>> {
    let dirs = Dirs::from_env();
    let mut files = kde_files(&dirs);
    files.extend(dirs.config.first().map(|c| c.join("dconf/user")));
    files
        .iter()
        .map(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok())
        .collect()
}

fn kde_files(dirs: &Dirs) -> Vec<PathBuf> {
    dirs.config
        .iter()
        .flat_map(|c| [c.join("kdeglobals"), c.join("kdedefaults/kdeglobals")])
        .collect()
}

/// `61,174,233` or `#3daee9`.
fn rgb(text: &str) -> Option<[u8; 3]> {
    if let Some(hex) = text.strip_prefix('#') {
        let n = u32::from_str_radix(hex, 16)
            .ok()
            .filter(|_| hex.len() == 6)?;
        return Some([(n >> 16) as u8, (n >> 8) as u8, n as u8]);
    }
    let mut parts = text.split(',').map(|p| p.trim().parse::<u8>().ok());
    Some([parts.next()??, parts.next()??, parts.next()??])
}

/// GNOME's accents, by the names its settings give them.
fn named(name: &str) -> Option<[u8; 3]> {
    rgb(match name {
        "blue" => "#3584e4",
        "teal" => "#2190a4",
        "green" => "#3a944a",
        "yellow" => "#c88800",
        "orange" => "#ed5b00",
        "red" => "#e62d42",
        "pink" => "#d56199",
        "purple" => "#9141ac",
        "slate" => "#6f8396",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_are_read_both_ways() {
        assert_eq!(rgb("61,174,233"), Some([61, 174, 233]));
        assert_eq!(rgb("61, 174, 233, 255"), Some([61, 174, 233]));
        assert_eq!(rgb("#3daee9"), Some([61, 174, 233]));
        assert_eq!(rgb("61,174"), None);
        assert_eq!(rgb("300,1,1"), None);
        assert_eq!(rgb("#fff"), None);
        assert_eq!(named("teal"), Some([0x21, 0x90, 0xa4]));
        assert_eq!(named("mauve"), None);
    }
}
