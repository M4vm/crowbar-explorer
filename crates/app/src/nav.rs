//! Navigation logic: history, breadcrumbs and typed paths. Pure string and path
//! operations only: nothing here touches the disk.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf, Prefix};

/// Back/forward history around the current folder.
#[derive(Debug, Clone)]
pub struct History {
    back: Vec<PathBuf>,
    current: PathBuf,
    forward: Vec<PathBuf>,
}

impl History {
    pub fn new(current: PathBuf) -> Self {
        Self {
            back: Vec::new(),
            current,
            forward: Vec::new(),
        }
    }

    pub fn current(&self) -> &Path {
        &self.current
    }

    /// Goes to `path`: the current folder joins the back list, forward is cleared.
    /// Returns false (and changes nothing) if `path` is already current.
    pub fn navigate(&mut self, path: PathBuf) -> bool {
        if path == self.current {
            return false;
        }
        self.back.push(std::mem::replace(&mut self.current, path));
        self.forward.clear();
        true
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn go_back(&mut self) -> Option<&Path> {
        let prev = self.back.pop()?;
        self.forward
            .push(std::mem::replace(&mut self.current, prev));
        Some(&self.current)
    }

    pub fn go_forward(&mut self) -> Option<&Path> {
        let next = self.forward.pop()?;
        self.back.push(std::mem::replace(&mut self.current, next));
        Some(&self.current)
    }

    /// The folder "Up" goes to, or `None` at a drive or share root.
    pub fn parent(&self) -> Option<PathBuf> {
        parent(&self.current)
    }
}

/// The containing folder, or `None` at a drive or share root.
pub fn parent(path: &Path) -> Option<PathBuf> {
    // A string operation: `C:\` and `\\server\share\` have no parent.
    path.parent().map(Path::to_path_buf)
}

/// One clickable segment of the address bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crumb {
    /// What the segment shows (display only).
    pub label: String,
    /// Where clicking it goes: the path up to and including this segment.
    pub target: PathBuf,
}

/// Splits `path` into breadcrumb segments: the root (`C:`, `\\server\share` or
/// `/`), then one per folder.
pub fn crumbs(path: &Path) -> Vec<Crumb> {
    let mut out = Vec::new();
    let mut acc = PathBuf::new();
    let mut prefix_label = None;
    for component in path.components() {
        acc.push(component.as_os_str());
        match component {
            Component::Prefix(p) => {
                prefix_label = Some(prefix_label_of(p.kind(), p.as_os_str()));
                // A bare prefix ("C:" without "\") still deserves a crumb.
                if !path.has_root() {
                    out.push(Crumb {
                        label: prefix_label.take().unwrap_or_default(),
                        target: acc.clone(),
                    });
                }
            }
            Component::RootDir => out.push(Crumb {
                label: prefix_label.take().unwrap_or_else(|| "/".into()),
                target: acc.clone(),
            }),
            Component::Normal(name) => out.push(Crumb {
                label: name.to_string_lossy().into_owned(),
                target: acc.clone(),
            }),
            Component::CurDir | Component::ParentDir => {}
        }
    }
    out
}

fn prefix_label_of(kind: Prefix<'_>, raw: &OsStr) -> String {
    match kind {
        Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("{}:", char::from(d)),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => format!(
            r"\\{}\{}",
            server.to_string_lossy(),
            share.to_string_lossy()
        ),
        _ => raw.to_string_lossy().into_owned(),
    }
}

/// The user's home folder, where the system says it is.
pub fn home() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// `~` and `~/...` in `home`, as shells and file managers on Linux read
/// them; anything else as it is. A folder called `~` is `./~`.
fn expand_home(path: PathBuf, home: impl FnOnce() -> Option<PathBuf>) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(below) => match home() {
            // Joined with nothing, a path gets a separator at its end.
            Some(home) if below.as_os_str().is_empty() => home,
            Some(home) => home.join(below),
            None => path,
        },
        Err(_) => path,
    }
}

/// Turns what the user typed into the address bar into an absolute path:
/// trims whitespace and surrounding quotes, expands `%VARS%` and `~`,
/// resolves a relative path against `current`, and normalizes `.` and `..`.
/// Returns `None` for empty input. Does not check that the folder exists:
/// the listing reports that.
pub fn parse_typed_path(input: &str, current: &Path) -> Option<PathBuf> {
    let trimmed = input.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .trim();
    if unquoted.is_empty() {
        return None;
    }
    let expanded = expand_env(unquoted, |name| std::env::var_os(name));
    let path = expand_home(PathBuf::from(expanded), home);
    let joined = if path.is_relative() && !has_prefix(&path) {
        current.join(path)
    } else {
        path
    };
    // String-only on Windows (GetFullPathNameW); no disk access.
    let absolute = std::path::absolute(drive_root_if_bare(&joined)).ok()?;
    Some(fold_dot_dot(absolute))
}

/// `a/b/../c` → `a/c`, by the text, as Windows' GetFullPathNameW does
/// (elsewhere `absolute` keeps `..`). `..` at the root stays at the root.
fn fold_dot_dot(path: PathBuf) -> PathBuf {
    if !path.components().any(|c| c == Component::ParentDir) {
        return path;
    }
    let mut folded = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                folded.pop();
            }
            other => folded.push(other),
        }
    }
    folded
}

/// `C:` alone means the root of C: here, as in Explorer. Left alone, Windows
/// resolves it to the process's current folder on that drive.
pub fn drive_root_if_bare(path: &Path) -> std::borrow::Cow<'_, Path> {
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Prefix(p)), None)
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
        {
            let mut root = path.as_os_str().to_owned();
            root.push(std::path::MAIN_SEPARATOR_STR);
            std::borrow::Cow::Owned(PathBuf::from(root))
        }
        _ => std::borrow::Cow::Borrowed(path),
    }
}

fn has_prefix(path: &Path) -> bool {
    matches!(path.components().next(), Some(Component::Prefix(_)))
}

/// Replaces `%NAME%` with the variable's value. Unknown names and lone `%`
/// stay as typed, like Explorer.
pub fn expand_env(
    input: &str,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> std::ffi::OsString {
    let mut out = std::ffi::OsString::new();
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match lookup(name) {
                    Some(value) => out.push(value),
                    None => out.push(&rest[start..start + end + 2]),
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push("%");
                rest = after;
            }
        }
    }
    out.push(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn history_back_forward_and_new_branch() {
        let mut h = History::new(p("a"));
        assert!(!h.can_go_back() && !h.can_go_forward());
        assert!(h.navigate(p("b")));
        assert!(h.navigate(p("c")));
        assert!(!h.navigate(p("c")), "same folder is not a new entry");
        assert_eq!(h.go_back().unwrap(), p("b"));
        assert_eq!(h.go_back().unwrap(), p("a"));
        assert!(h.go_back().is_none());
        assert_eq!(h.go_forward().unwrap(), p("b"));
        // Navigating somewhere new drops the forward list.
        h.navigate(p("x"));
        assert!(!h.can_go_forward());
        assert_eq!(h.go_back().unwrap(), p("b"));
    }

    #[test]
    fn env_expansion() {
        let lookup = |name: &str| match name {
            "HOME" => Some("C:\\Users\\me".into()),
            _ => None,
        };
        assert_eq!(expand_env(r"%HOME%\docs", lookup), r"C:\Users\me\docs");
        assert_eq!(expand_env("%NOPE%\\x", lookup), "%NOPE%\\x");
        assert_eq!(expand_env("100% sure", lookup), "100% sure");
        assert_eq!(expand_env("a%%b", lookup), "a%%b");
        assert_eq!(expand_env("plain", lookup), "plain");
    }

    #[test]
    fn typed_paths() {
        let cur = std::path::absolute("base").unwrap();
        assert_eq!(parse_typed_path("  ", &cur), None);
        assert_eq!(parse_typed_path("sub", &cur).unwrap(), cur.join("sub"));
        assert_eq!(parse_typed_path("\"sub\"", &cur).unwrap(), cur.join("sub"));
        assert_eq!(
            parse_typed_path("sub/../other", &cur).unwrap(),
            cur.join("other")
        );
        assert_eq!(parse_typed_path("..", &cur).unwrap(), parent(&cur).unwrap());
    }

    #[test]
    fn a_tilde_is_the_home_folder() {
        let (cur, home) = (std::path::absolute("base").unwrap(), home().unwrap());
        let typed = |s: &str| parse_typed_path(s, &cur).unwrap();
        assert_eq!(typed("~"), home);
        assert_eq!(typed("~/"), home);
        assert_eq!(typed("\"~/My Docs\""), home.join("My Docs"));
        assert_eq!(typed("~/a/../b"), home.join("b"));
        // Names with one in them, and a folder called so.
        assert_eq!(typed("./~"), cur.join("~"));
        assert_eq!(typed("./~/x"), cur.join("~").join("x"));
        assert_eq!(typed("~x"), cur.join("~x"));
        assert_eq!(typed("x/~"), cur.join("x").join("~"));
        // No home known: as it is.
        assert_eq!(expand_home(p("~/x"), || None), p("~/x"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_crumbs_and_parents() {
        let labels = |path: &str| -> Vec<String> {
            crumbs(Path::new(path))
                .into_iter()
                .map(|c| c.label)
                .collect()
        };
        assert_eq!(
            labels(r"C:\Windows\System32"),
            ["C:", "Windows", "System32"]
        );
        assert_eq!(labels(r"\\server\share\dir"), [r"\\server\share", "dir"]);
        assert_eq!(labels(r"\\?\D:\deep"), ["D:", "deep"]);
        let c = crumbs(Path::new(r"C:\Windows\System32"));
        assert_eq!(c[0].target, p(r"C:\"));
        assert_eq!(c[2].target, p(r"C:\Windows\System32"));
        assert_eq!(parent(Path::new(r"C:\Windows")), Some(p(r"C:\")));
        assert_eq!(parent(Path::new(r"C:\")), None);
        assert_eq!(parent(Path::new(r"\\server\share\")), None);
        assert_eq!(
            parse_typed_path(r"D:\x\..\y", Path::new(r"C:\cur")),
            Some(p(r"D:\y"))
        );
        // A bare drive is its root, not the process's folder on that drive.
        assert_eq!(
            parse_typed_path("C:", Path::new(r"E:\cur")),
            Some(p(r"C:\"))
        );
        assert_eq!(
            parse_typed_path(" d: ", Path::new(r"E:\cur")),
            Some(p(r"d:\"))
        );
        assert_eq!(drive_root_if_bare(Path::new("C:x")), Path::new("C:x"));
        assert_eq!(drive_root_if_bare(Path::new(r"C:\")), Path::new(r"C:\"));
    }
}
