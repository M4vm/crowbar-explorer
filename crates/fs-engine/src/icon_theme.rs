//! The desktop's icon theme (freedesktop.org icon theme specification):
//! which picture stands for a folder or a file type, for the plain icons on
//! Linux.
//!
//! - The theme is the one the desktop is set to (KDE's `kdeglobals`,
//!   GNOME's and Cinnamon's gsettings, Xfce's xfconf, GTK's `settings.ini`),
//!   then the themes it inherits from, then `hicolor`.
//! - A type's icon names come from shared-mime-info: its own name
//!   (`application-pdf`), then the generic one (`x-office-document`).
//!
//! Everything here reads the disk or starts processes: call it from a
//! background thread, never the UI.
#![allow(clippy::disallowed_methods)] // Off the UI thread (module doc).

use crate::apps::{Dirs, MimeDb};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// An icon file's contents, not yet drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picture {
    Svg(Vec<u8>),
    Png(Vec<u8>),
}

/// File types that go by a whole name ("Makefile", "CMakeLists.txt"), or
/// by its start for names without an extension ("README").
#[derive(Debug, Default)]
pub struct NamedTypes {
    pub(crate) whole: HashMap<String, String>,
    pub(crate) starts: Vec<(String, String)>,
}

impl NamedTypes {
    /// The type of a file called `name` (lower case), if it is one of these.
    pub fn of(&self, name: &str) -> Option<&str> {
        let start = || {
            let found = self.starts.iter().find(|(s, _)| name.starts_with(s));
            found.filter(|_| !name.contains('.')).map(|(_, t)| t)
        };
        self.whole.get(name).or_else(start).map(String::as_str)
    }
}

/// The desktop's theme and file types, read once.
pub struct IconTheme {
    /// Folders themes are in, the user's first.
    roots: Vec<PathBuf>,
    /// The theme, then what it falls back to.
    themes: Vec<Theme>,
    mime: MimeDb,
    /// Icon names some types ask for (`mime/icons`).
    own: HashMap<String, String>,
    /// Icons of kinds of types (`mime/generic-icons`).
    generic: HashMap<String, String>,
}

struct Theme {
    name: String,
    dirs: Vec<Dir>,
}

/// One folder of a theme, from its `index.theme`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dir {
    path: String,
    /// The pixel sizes its icons are meant for.
    min: u32,
    max: u32,
}

impl Dir {
    /// How badly its icons fit `px`; at the same distance, icons that must
    /// be shrunk go before ones that must be enlarged.
    fn misfit(&self, px: u32) -> (u32, bool) {
        if px < self.min {
            (self.min - px, false)
        } else {
            (px.saturating_sub(self.max), px > self.max)
        }
    }
}

impl IconTheme {
    /// Reads the desktop's settings, its theme's index and the file types.
    pub fn load() -> IconTheme {
        let dirs = Dirs::from_env();
        let mut roots: Vec<PathBuf> = std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".icons"))
            .into_iter()
            .collect();
        roots.extend(dirs.data.iter().map(|d| d.join("icons")));
        let name = theme_name(&dirs);
        Self::with(roots, name, &dirs.data)
    }

    fn with(roots: Vec<PathBuf>, name: Option<String>, data: &[PathBuf]) -> IconTheme {
        let mut own = HashMap::new();
        let mut generic = HashMap::new();
        // The user's folder is first in `data`: read last, it wins.
        for dir in data.iter().rev() {
            for (file, map) in [("icons", &mut own), ("generic-icons", &mut generic)] {
                let text = std::fs::read_to_string(dir.join("mime").join(file));
                for line in text.unwrap_or_default().lines() {
                    if let Some((mime, icon)) = line.trim().split_once(':') {
                        map.insert(mime.to_owned(), icon.to_owned());
                    }
                }
            }
        }
        IconTheme {
            themes: chain(&roots, name),
            roots,
            mime: MimeDb::load(data),
            own,
            generic,
        }
    }

    /// The icon of a folder, for `px` pixels.
    pub fn folder(&self, px: u32) -> Option<Picture> {
        let names = ["folder", "inode-directory"].map(str::to_owned);
        self.find(&names, px)
    }

    /// The icon of files with this extension (lower case, "" for none), for
    /// `px` pixels. No file is looked at.
    pub fn extension(&self, ext: &str, px: u32) -> Option<Picture> {
        let mime = (!ext.is_empty())
            .then(|| self.mime.glob_type(&format!("file.{ext}")))
            .flatten();
        // A type no theme has an icon for looks like one that is not known.
        let unknown = ["unknown", "application-x-generic", "text-x-generic"].map(str::to_owned);
        mime.and_then(|m| self.find(&self.names(&m), px))
            .or_else(|| self.find(&unknown, px))
    }

    /// The icon of a file type (`text/x-readme`), for `px` pixels.
    pub fn mime(&self, mime: &str, px: u32) -> Option<Picture> {
        self.find(&self.names(mime), px)
    }

    /// The types some names have whatever their extension.
    pub fn named_types(&self) -> NamedTypes {
        self.mime.named_types()
    }

    /// Icon names for a type, the closest first.
    fn names(&self, mime: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let family = mime.split('/').next().unwrap_or_default();
        for (i, t) in self.mime.with_parents(mime).iter().enumerate() {
            out.extend(self.own.get(t).cloned());
            out.push(t.replace('/', "-"));
            out.extend(self.generic.get(t).cloned());
            // A picture is a picture before it is the XML it is written in;
            // "application" says nothing, so parents go first.
            if i == 0 && family != "application" {
                out.push(format!("{family}-x-generic"));
            }
        }
        out
    }

    /// The first of `names` the theme has, else its parents', closest in
    /// size to `px`.
    fn find(&self, names: &[String], px: u32) -> Option<Picture> {
        self.themes.iter().find_map(|theme| {
            let mut dirs: Vec<&Dir> = theme.dirs.iter().collect();
            dirs.sort_by_key(|d| d.misfit(px));
            names
                .iter()
                .find_map(|name| self.read(&theme.name, &dirs, name))
        })
    }

    fn read(&self, theme: &str, dirs: &[&Dir], name: &str) -> Option<Picture> {
        // Names come from files: never a path out of the theme.
        if name.contains('/') {
            return None;
        }
        dirs.iter().find_map(|dir| {
            self.roots.iter().find_map(|root| {
                let base = root.join(theme).join(&dir.path);
                let file = |ext: &str| std::fs::read(base.join(format!("{name}.{ext}"))).ok();
                file("svg")
                    .map(Picture::Svg)
                    .or_else(|| file("png").map(Picture::Png))
            })
        })
    }
}

/// `name` and the themes it inherits from, `hicolor` last; then the two
/// common full themes, for a desktop whose own has no file icons.
fn chain(roots: &[PathBuf], name: Option<String>) -> Vec<Theme> {
    let mut names: Vec<String> = name.into_iter().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut last = ["hicolor", "Adwaita", "breeze"].iter();
    loop {
        if i == names.len() {
            match last.next() {
                Some(n) if names.iter().any(|have| have == n) => continue,
                Some(n) => names.push((*n).to_owned()),
                None => return out,
            }
        }
        let name = names[i].clone();
        i += 1;
        let index = roots
            .iter()
            .find_map(|r| std::fs::read_to_string(r.join(&name).join("index.theme")).ok());
        let Some((parents, dirs)) = index.map(|text| parse_index(&text)) else {
            continue;
        };
        for parent in parents {
            // hicolor goes after every named parent, whoever lists it.
            if parent != "hicolor" && !parent.contains('/') && !names.contains(&parent) {
                names.push(parent);
            }
        }
        out.push(Theme { name, dirs });
    }
}

/// A theme's parents and the folders with file and folder icons. Folders for
/// scaled displays are left out: the plain ones are asked for in pixels.
fn parse_index(text: &str) -> (Vec<String>, Vec<Dir>) {
    let sections = sections(text);
    let list = |key: &str| -> Vec<String> {
        sections
            .iter()
            .find(|(name, _)| *name == "Icon Theme")
            .and_then(|(_, keys)| keys.get(key))
            .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect())
            .unwrap_or_default()
    };
    let listed = list("Directories");
    let dirs = sections
        .iter()
        .filter(|(name, _)| listed.iter().any(|d| d == name))
        .filter_map(|(name, keys)| {
            let number = |key: &str| keys.get(key).and_then(|v| v.parse::<u32>().ok());
            let context = keys.get("Context").copied().unwrap_or_default();
            if number("Scale").unwrap_or(1) != 1
                || !["mimetypes", "places", ""].contains(&context.to_lowercase().as_str())
                // Adwaita's one-colour outlines carry other names, but a
                // theme may put plain names there too.
                || name.starts_with("symbolic")
            {
                return None;
            }
            let size = number("Size")?;
            let (min, max) = match keys.get("Type").copied().unwrap_or("Threshold") {
                "Fixed" => (size, size),
                "Scalable" => (
                    number("MinSize").unwrap_or(size),
                    number("MaxSize").unwrap_or(size),
                ),
                _ => {
                    let slack = number("Threshold").unwrap_or(2);
                    (size.saturating_sub(slack), size.saturating_add(slack))
                }
            };
            Some(Dir {
                path: (*name).to_owned(),
                min,
                max,
            })
        })
        .collect();
    (list("Inherits"), dirs)
}

/// An INI file's sections with their keys.
fn sections(text: &str) -> Vec<(&str, HashMap<&str, &str>)> {
    let mut out: Vec<(&str, HashMap<&str, &str>)> = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push((name, HashMap::new()));
        } else if let (Some((_, keys)), Some((key, value))) = (out.last_mut(), line.split_once('='))
        {
            keys.insert(key.trim(), value.trim());
        }
    }
    out
}

/// Whether the desktop is one of `names` (lower case).
pub(crate) fn on_desktop(dirs: &Dirs, names: &[&str]) -> bool {
    dirs.desktops.iter().any(|d| names.contains(&d.as_str()))
}

/// The icon theme the desktop is set to.
fn theme_name(dirs: &Dirs) -> Option<String> {
    let on = |names: &[&str]| on_desktop(dirs, names);
    let gsettings = |schema: &str| asked("gsettings", &["get", schema, "icon-theme"]);
    let gnome = || gsettings("org.gnome.desktop.interface");
    let own = if on(&["kde"]) {
        // What the user picked, else what their global theme brings.
        let files = dirs
            .config
            .iter()
            .flat_map(|c| [c.join("kdeglobals"), c.join("kdedefaults/kdeglobals")]);
        setting(files, "Icons", "Theme").or_else(|| Some("breeze".to_owned()))
    } else if on(&["x-cinnamon", "cinnamon"]) {
        gsettings("org.cinnamon.desktop.interface")
    } else if on(&["xfce"]) {
        asked(
            "xfconf-query",
            &["-c", "xsettings", "-p", "/Net/IconThemeName"],
        )
    } else if on(&["gnome", "unity", "budgie", "pantheon"]) {
        gnome()
    } else {
        None
    };
    let gtk = || {
        let files = dirs
            .config
            .iter()
            .flat_map(|c| ["gtk-4.0", "gtk-3.0"].map(|g| c.join(g).join("settings.ini")));
        setting(files, "Settings", "gtk-icon-theme-name")
    };
    own.or_else(gtk).or_else(gnome)
}

/// A key's value in the first of `files` that has it.
pub(crate) fn setting(
    files: impl Iterator<Item = PathBuf>,
    section: &str,
    key: &str,
) -> Option<String> {
    let of = |file: &Path| {
        let text = std::fs::read_to_string(file).ok()?;
        let sections = sections(&text);
        let (_, keys) = sections.iter().find(|(name, _)| *name == section)?;
        clean(keys.get(key)?)
    };
    files.into_iter().find_map(|f| of(&f))
}

/// What a settings program answers.
pub(crate) fn asked(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| clean(&text)).flatten()
}

/// A value without its quotes; none if it is empty or a path.
fn clean(value: &str) -> Option<String> {
    let name = value.trim().trim_matches(['\'', '"']);
    (!name.is_empty() && !name.contains('/')).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own for a test, removed when it ends.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("crowbar-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn put(&self, path: &str, text: &str) {
            let file = self.0.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const INDEX: &str = "[Icon Theme]\nInherits=hicolor,parent\nDirectories=m/16,m/64,p/16,a/16\n\
        ScaledDirectories=m/16@2x\n\
        [m/16]\nSize=16\nContext=MimeTypes\nType=Fixed\n\
        [m/16@2x]\nSize=16\nScale=2\nContext=MimeTypes\nType=Fixed\n\
        [m/64]\nSize=64\nContext=MimeTypes\nType=Scalable\nMinSize=64\nMaxSize=256\n\
        [p/16]\nSize=16\nContext=Places\n\
        [a/16]\nSize=16\nContext=Actions\n";

    fn svg(text: &str) -> Option<Picture> {
        Some(Picture::Svg(text.as_bytes().to_vec()))
    }

    fn theme(t: &Temp) -> IconTheme {
        t.put("icons/mine/index.theme", INDEX);
        t.put(
            "icons/parent/index.theme",
            "[Icon Theme]\nDirectories=48\n[48]\nSize=48\nContext=MimeTypes\n",
        );
        t.put(
            "mime/globs2",
            "50:application/pdf:*.pdf\n50:image/svg+xml:*.svg\n50:text/x-new:*.new\n\
             50:application/x-sheet:*.sheet\n",
        );
        t.put("mime/subclasses", "image/svg+xml application/xml\n");
        t.put(
            "mime/generic-icons",
            "application/x-sheet:x-office-spreadsheet\n",
        );
        IconTheme::with(
            vec![t.0.join("icons")],
            Some("mine".into()),
            std::slice::from_ref(&t.0),
        )
    }

    #[test]
    fn an_index_gives_parents_and_the_folders_that_matter() {
        let (parents, dirs) = parse_index(INDEX);
        assert_eq!(parents, ["hicolor", "parent"]);
        let got: Vec<_> = dirs
            .iter()
            .map(|d| (d.path.as_str(), d.min, d.max))
            .collect();
        assert_eq!(got, [("m/16", 16, 16), ("m/64", 64, 256), ("p/16", 14, 18)]);
    }

    #[test]
    fn the_closest_size_is_taken() {
        let t = Temp::new("icon-size");
        let theme = theme(&t);
        t.put("icons/mine/m/16/application-pdf.svg", "small");
        t.put("icons/mine/m/64/application-pdf.svg", "big");
        assert_eq!(theme.extension("pdf", 16), svg("small"));
        assert_eq!(theme.extension("pdf", 48), svg("big"));
        assert_eq!(theme.extension("pdf", 256), svg("big"));
    }

    #[test]
    fn names_go_from_the_type_to_its_kind_to_unknown() {
        let t = Temp::new("icon-names");
        let theme = theme(&t);
        t.put("icons/mine/m/16/unknown.svg", "?");
        t.put("icons/mine/m/16/text-x-generic.svg", "text");
        t.put("icons/mine/m/16/image-x-generic.svg", "image");
        t.put("icons/mine/m/16/application-xml.svg", "xml");
        t.put("icons/mine/m/16/x-office-spreadsheet.svg", "sheet");
        t.put("icons/mine/p/16/folder.svg", "folder");
        assert_eq!(theme.folder(16), svg("folder"));
        assert_eq!(theme.extension("new", 16), svg("text"));
        assert_eq!(theme.extension("svg", 16), svg("image"));
        assert_eq!(theme.extension("sheet", 16), svg("sheet"));
        assert_eq!(theme.extension("pdf", 16), svg("?"));
        assert_eq!(theme.extension("zzqq", 16), svg("?"));
        assert_eq!(theme.extension("", 16), svg("?"));
        assert_eq!(theme.extension("../../x", 16), svg("?"));
    }

    #[test]
    fn a_parent_theme_fills_in_and_png_is_read() {
        let t = Temp::new("icon-parent");
        let theme = theme(&t);
        t.put("icons/mine/m/16/unknown.svg", "?");
        t.put("icons/parent/48/application-pdf.png", "png");
        assert_eq!(
            theme.extension("pdf", 16),
            Some(Picture::Png(b"png".to_vec()))
        );
    }

    #[test]
    fn some_names_have_a_type_of_their_own() {
        let t = Temp::new("icon-named");
        t.put(
            "mime/globs2",
            "50:text/x-makefile:makefile\n50:text/x-cmake:cmakelists.txt\n\
             10:text/x-readme:readme*\n50:text/plain:*.txt\n10:text/x-makefile:makefile.*\n",
        );
        let names = IconTheme::with(Vec::new(), None, std::slice::from_ref(&t.0)).named_types();
        assert_eq!(names.of("makefile"), Some("text/x-makefile"));
        assert_eq!(names.of("cmakelists.txt"), Some("text/x-cmake"));
        assert_eq!(names.of("readme"), Some("text/x-readme"));
        // An extension says more than how the name starts.
        assert_eq!(names.of("readme.txt"), None);
        assert_eq!(names.of("notes.txt"), None);
    }

    #[test]
    fn theme_names_lose_their_quotes() {
        assert_eq!(clean("'Adwaita'\n").as_deref(), Some("Adwaita"));
        assert_eq!(clean("''"), None);
        assert_eq!(clean("../x"), None);
    }
}
