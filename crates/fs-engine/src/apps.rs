//! Programs that open files, the way the Linux desktop lists them, for
//! "Open with" and "Open terminal here".
//!
//! - A file's type comes from shared-mime-info's `globs2` (by name), with
//!   `xdg-mime` asked when no name pattern matches. Types inherit from their
//!   parents (`subclasses`), so a text editor opens source code too.
//! - Programs are the `.desktop` files in the XDG data folders: their
//!   `MimeType=` lists, changed by the `mimeapps.list` files' added and
//!   removed associations; the default program comes from those files too.
//! - A program starts from its `Exec=` line, field codes filled in (`%f`,
//!   `%F`, `%u`, `%U`), detached from the app.
//!
//! Everything here reads the disk or starts processes: call it from a
//! background thread, never the UI.
#![allow(clippy::disallowed_methods)] // Off the UI thread (module doc).

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A program that can open files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// The desktop file id ("org.kde.kate.desktop").
    pub id: String,
    /// As the desktop shows it, in the user's language when the file has it.
    pub name: String,
    /// The `Exec=` line, unescaped.
    pub exec: String,
    /// Runs in a terminal.
    pub terminal: bool,
    /// The default program for these files.
    pub default: bool,
}

/// The programs that open all of `items`, the default one first. Reads the
/// disk: call it from a background thread.
pub fn apps_for(items: &[PathBuf]) -> Vec<App> {
    let dirs = Dirs::from_env();
    let mime = MimeDb::load(&dirs.data);
    let mut types: Vec<String> = Vec::new();
    for item in items.iter().take(64) {
        let t = mime.type_of(item);
        if !types.contains(&t) {
            types.push(t);
        }
    }
    let entries = desktop_entries(&dirs.data);
    let lists = MimeApps::load(&dirs);
    choose(&types, &mime, &entries, &lists)
}

/// Starts `app` for `items`: once with all of them (`%F`, `%U`), or once per
/// item (`%f`, `%u`). Not waited for.
pub fn launch(app: &App, items: &[PathBuf]) -> io::Result<()> {
    let args = split_exec(&app.exec)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "a bad Exec line"))?;
    let dir = items
        .first()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf);
    for command in commands(&args, &app.name, items) {
        let command = if app.terminal {
            in_terminal(&command, dir.as_deref())?
        } else {
            command
        };
        spawn(&command, dir.as_deref())?;
    }
    Ok(())
}

/// Opens the user's terminal in `folder`. Not waited for.
pub fn open_terminal(folder: &Path) -> io::Result<()> {
    let term = find_terminal().ok_or_else(no_terminal)?;
    let mut command = vec![term.program.clone()];
    command.extend(term.workdir_args(folder));
    spawn(&command, Some(folder))
}

fn no_terminal() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "no terminal found (set $TERMINAL to the one you use)",
    )
}

/// Where the desktop's data and settings are (the XDG base folders).
struct Dirs {
    /// `$XDG_DATA_HOME`, then `$XDG_DATA_DIRS`.
    data: Vec<PathBuf>,
    /// `$XDG_CONFIG_HOME`, then `$XDG_CONFIG_DIRS`.
    config: Vec<PathBuf>,
    /// `$XDG_CURRENT_DESKTOP`, lower case ("kde", "gnome").
    desktops: Vec<String>,
}

impl Dirs {
    fn from_env() -> Dirs {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let one = |var: &str, fallback: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(fallback)))
        };
        let many = |var: &str, fallback: &str| -> Vec<PathBuf> {
            let value = std::env::var(var).unwrap_or_default();
            let value = if value.trim().is_empty() {
                fallback.to_owned()
            } else {
                value
            };
            value
                .split(':')
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .collect()
        };
        let mut data: Vec<PathBuf> = one("XDG_DATA_HOME", ".local/share").into_iter().collect();
        data.extend(many("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
        let mut config: Vec<PathBuf> = one("XDG_CONFIG_HOME", ".config").into_iter().collect();
        config.extend(many("XDG_CONFIG_DIRS", "/etc/xdg"));
        let desktops = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|d| !d.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        Dirs {
            data,
            config,
            desktops,
        }
    }
}

/// shared-mime-info's name patterns, parents and aliases.
#[derive(Default)]
struct MimeDb {
    /// `(weight, type, pattern)`, patterns lower case.
    globs: Vec<(u32, String, String)>,
    parents: HashMap<String, Vec<String>>,
    aliases: HashMap<String, String>,
}

impl MimeDb {
    fn load(data: &[PathBuf]) -> MimeDb {
        let mut db = MimeDb::default();
        // Later folders first, so earlier ones (the user's) come last and win
        // ties in `glob_type` and override in the maps.
        for dir in data.iter().rev() {
            let mime = dir.join("mime");
            if let Ok(text) = std::fs::read_to_string(mime.join("globs2")) {
                db.add_globs(&text);
            }
            if let Ok(text) = std::fs::read_to_string(mime.join("subclasses")) {
                db.add_pairs(&text, true);
            }
            if let Ok(text) = std::fs::read_to_string(mime.join("aliases")) {
                db.add_pairs(&text, false);
            }
        }
        db
    }

    fn add_globs(&mut self, text: &str) {
        for line in text.lines() {
            if line.starts_with('#') {
                continue;
            }
            let mut parts = line.splitn(4, ':');
            let (Some(weight), Some(mime), Some(glob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(weight) = weight.parse() else {
                continue;
            };
            self.globs
                .push((weight, mime.to_owned(), glob.to_lowercase()));
        }
    }

    /// `child parent` lines (subclasses) or `alias type` lines.
    fn add_pairs(&mut self, text: &str, parents: bool) {
        for line in text.lines() {
            let Some((a, b)) = line.trim().split_once(' ') else {
                continue;
            };
            if parents {
                let list = self.parents.entry(a.to_owned()).or_default();
                if !list.iter().any(|p| p == b) {
                    list.push(b.to_owned());
                }
            } else {
                self.aliases.insert(a.to_owned(), b.to_owned());
            }
        }
    }

    fn canonical(&self, mime: &str) -> String {
        self.aliases
            .get(mime)
            .cloned()
            .unwrap_or_else(|| mime.to_owned())
    }

    /// The type of a file by its name: the heaviest matching pattern, the
    /// longest among equals.
    fn glob_type(&self, name: &str) -> Option<String> {
        let lower = name.to_lowercase();
        self.globs
            .iter()
            .filter(|(_, _, glob)| glob_matches(glob, &lower))
            .max_by_key(|(weight, _, glob)| (*weight, glob.len()))
            .map(|(_, mime, _)| self.canonical(mime))
    }

    fn type_of(&self, path: &Path) -> String {
        if std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
            return "inode/directory".to_owned();
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(t) = self.glob_type(&name) {
            return t;
        }
        // No name pattern (a file without an extension): the desktop looks
        // at its contents.
        xdg_mime_type(path)
            .map(|t| self.canonical(&t))
            .unwrap_or_else(|| "application/octet-stream".to_owned())
    }

    /// `mime` and its ancestors, nearest first; every `text/*` is also
    /// `text/plain`.
    fn with_parents(&self, mime: &str) -> Vec<String> {
        let mut out = vec![mime.to_owned()];
        let mut i = 0;
        while i < out.len() && out.len() < 32 {
            let current = out[i].clone();
            for parent in self.parents.get(&current).into_iter().flatten() {
                if !out.contains(parent) {
                    out.push(parent.clone());
                }
            }
            i += 1;
        }
        if mime.starts_with("text/") && !out.iter().any(|t| t == "text/plain") {
            out.push("text/plain".to_owned());
        }
        out
    }
}

/// A shared-mime-info pattern (`*.txt`, `Makefile`, `*.[ch]` is rare and
/// taken literally) against a lower-case name.
fn glob_matches(glob: &str, name: &str) -> bool {
    match glob.strip_prefix('*') {
        Some(tail) if !tail.contains(['*', '?', '[']) => name.ends_with(tail) && name != tail,
        _ if !glob.contains(['*', '?', '[']) => name == glob,
        _ => false,
    }
}

fn xdg_mime_type(path: &Path) -> Option<String> {
    let out = Command::new("xdg-mime")
        .args(["query", "filetype"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let mime = text.trim().split(';').next()?.trim();
    (out.status.success() && mime.contains('/')).then(|| mime.to_owned())
}

/// One `.desktop` file, the parts "Open with" needs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    id: String,
    name: String,
    exec: String,
    terminal: bool,
    types: Vec<String>,
}

/// Every application in `data`'s `applications` folders that can be shown;
/// an id found in an earlier folder hides the later ones.
fn desktop_entries(data: &[PathBuf]) -> Vec<Entry> {
    let lang = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in data {
        let root = dir.join("applications");
        let mut files = Vec::new();
        collect_desktop_files(&root, &root, &mut files, 0);
        for (id, file) in files {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            if let Some(entry) = parse_desktop(&id, &text, &lang) {
                out.push(entry);
            }
        }
    }
    out
}

/// The `.desktop` files under `dir`, each with its id: the path below
/// `root` with `/` turned into `-`.
fn collect_desktop_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>, depth: u32) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read.filter_map(Result::ok) {
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir && depth < 3 {
            collect_desktop_files(root, &path, out, depth + 1);
        } else if path.extension().is_some_and(|e| e == "desktop") {
            if let Ok(rel) = path.strip_prefix(root) {
                let id = rel.to_string_lossy().replace('/', "-");
                out.push((id, path));
            }
        }
    }
}

/// The `[Desktop Entry]` group of a desktop file, if it is an application
/// to show.
fn parse_desktop(id: &str, text: &str, lang: &str) -> Option<Entry> {
    let mut in_group = false;
    let mut keys: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_group = line == "[Desktop Entry]";
            continue;
        }
        if !in_group || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            keys.entry(key.trim()).or_insert(value.trim());
        }
    }
    let flag = |key: &str| keys.get(key).is_some_and(|v| *v == "true");
    if keys.get("Type") != Some(&"Application") || flag("Hidden") || flag("NoDisplay") {
        return None;
    }
    let exec = unescape(keys.get("Exec")?);
    // "en_US.UTF-8" -> Name[en_US], then Name[en].
    let lang = lang.split(['.', '@']).next().unwrap_or("");
    let short = lang.split('_').next().unwrap_or("");
    let name = [format!("Name[{lang}]"), format!("Name[{short}]")]
        .iter()
        .filter(|_| !lang.is_empty())
        .find_map(|k| keys.get(k.as_str()))
        .or_else(|| keys.get("Name"))
        .map(|v| unescape(v))?;
    let types = keys
        .get("MimeType")
        .map(|v| {
            v.split(';')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(Entry {
        id: id.to_owned(),
        name,
        exec,
        terminal: flag("Terminal"),
        types,
    })
}

/// A desktop file's string escapes: `\s`, `\n`, `\t`, `\r`, `\\`.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// What the `mimeapps.list` files say.
#[derive(Debug, Default)]
struct MimeApps {
    /// Per type, the default programs in order of preference.
    defaults: HashMap<String, Vec<String>>,
    added: HashMap<String, Vec<String>>,
    removed: HashMap<String, HashSet<String>>,
}

impl MimeApps {
    fn load(dirs: &Dirs) -> MimeApps {
        let mut files = Vec::new();
        let app_dirs: Vec<PathBuf> = dirs.data.iter().map(|d| d.join("applications")).collect();
        for dir in dirs.config.iter().chain(&app_dirs) {
            for desktop in &dirs.desktops {
                files.push(dir.join(format!("{desktop}-mimeapps.list")));
            }
            files.push(dir.join("mimeapps.list"));
        }
        let mut lists = MimeApps::default();
        for file in files {
            if let Ok(text) = std::fs::read_to_string(file) {
                lists.add(&text);
            }
        }
        lists
    }

    /// One file, after the ones that take precedence over it.
    fn add(&mut self, text: &str) {
        let mut group = "";
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                group = line;
                continue;
            }
            let Some((mime, ids)) = line.split_once('=') else {
                continue;
            };
            let ids = ids
                .split(';')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let mime = mime.trim().to_owned();
            match group {
                "[Default Applications]" => self.defaults.entry(mime).or_default().extend(ids),
                "[Added Associations]" => self.added.entry(mime).or_default().extend(ids),
                "[Removed Associations]" => self.removed.entry(mime).or_default().extend(ids),
                _ => {}
            }
        }
    }
}

/// The programs for files of all `types`: the default for the first type
/// first, then those that name a type itself, then those that take a
/// parent type, each group by name.
fn choose(types: &[String], mime: &MimeDb, entries: &[Entry], lists: &MimeApps) -> Vec<App> {
    if types.is_empty() {
        return Vec::new();
    }
    let by_id: HashMap<&str, &Entry> = entries.iter().map(|e| (e.id.as_str(), e)).collect();
    // For each type: its ancestors, and per program how near the match is
    // (0: the type itself).
    let mut rank: HashMap<&str, usize> = HashMap::new();
    let mut first = true;
    for t in types {
        let family = mime.with_parents(t);
        let mut here: HashMap<&str, usize> = HashMap::new();
        for (distance, member) in family.iter().enumerate() {
            let removed = lists.removed.get(member);
            let added = lists.added.get(member).into_iter().flatten();
            let listed = entries
                .iter()
                .filter(|e| e.types.iter().any(|x| x == member))
                .map(|e| e.id.as_str());
            for id in added.map(String::as_str).chain(listed) {
                if removed.is_some_and(|r| r.contains(id)) || !by_id.contains_key(id) {
                    continue;
                }
                here.entry(id).or_insert(distance);
            }
        }
        if first {
            rank = here;
            first = false;
        } else {
            rank.retain(|id, d| match here.get(id) {
                Some(other) => {
                    *d = (*d).max(*other);
                    true
                }
                None => false,
            });
        }
    }
    let default = mime.with_parents(&types[0]).iter().find_map(|t| {
        lists
            .defaults
            .get(t)
            .into_iter()
            .flatten()
            .find(|id| rank.contains_key(id.as_str()))
            .cloned()
    });
    let mut apps: Vec<(bool, usize, App)> = rank
        .into_iter()
        .filter_map(|(id, distance)| {
            let e = by_id.get(id)?;
            let is_default = default.as_deref() == Some(id);
            Some((
                is_default,
                distance.min(1),
                App {
                    id: e.id.clone(),
                    name: e.name.clone(),
                    exec: e.exec.clone(),
                    terminal: e.terminal,
                    default: is_default,
                },
            ))
        })
        .collect();
    apps.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then_with(|| a.2.name.to_lowercase().cmp(&b.2.name.to_lowercase()))
    });
    // Two desktop files with the same name (a Flatpak and a package): one.
    let mut names = HashSet::new();
    apps.into_iter()
        .map(|(_, _, app)| app)
        .filter(|app| names.insert(app.name.clone()))
        .collect()
}

/// An `Exec=` line split into arguments: spaces separate them, double
/// quotes group them (`\"`, `` \` ``, `\$`, `\\` escaped inside).
fn split_exec(exec: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if quoted => current.push(chars.next()?),
            ' ' | '\t' if !quoted => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if started {
        args.push(current);
    }
    (!args.is_empty()).then_some(args)
}

/// The command lines to run: field codes filled in from `items`. `%f` and
/// `%u` mean one command per item.
fn commands(args: &[String], name: &str, items: &[PathBuf]) -> Vec<Vec<String>> {
    let one_each = args.iter().any(|a| a.contains("%f") || a.contains("%u"));
    let uri = |p: &PathBuf| crate::uri::file_uri(p).unwrap_or_else(|| p.display().to_string());
    let path = |p: &PathBuf| p.to_string_lossy().into_owned();
    let fill = |items: &[PathBuf]| -> Vec<String> {
        let mut out = Vec::new();
        for arg in args {
            match arg.as_str() {
                "%F" => out.extend(items.iter().map(path)),
                "%U" => out.extend(items.iter().map(uri)),
                "%i" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
                _ => {
                    let mut filled = String::new();
                    let mut chars = arg.chars();
                    while let Some(c) = chars.next() {
                        if c != '%' {
                            filled.push(c);
                            continue;
                        }
                        match chars.next() {
                            Some('%') => filled.push('%'),
                            Some('f') => filled.extend(items.first().map(path)),
                            Some('u') => filled.extend(items.first().map(uri)),
                            Some('c') => filled.push_str(name),
                            _ => {}
                        }
                    }
                    // A lone %f with no file leaves nothing, not "".
                    if !(filled.is_empty() && arg.starts_with('%')) {
                        out.push(filled);
                    }
                }
            }
        }
        out
    };
    if one_each && items.len() > 1 {
        items
            .iter()
            .map(|i| fill(std::slice::from_ref(i)))
            .collect()
    } else {
        vec![fill(items)]
    }
}

/// A terminal program and how it takes a folder and a command.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Terminal {
    program: String,
    kind: TermKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TermKind {
    Konsole,
    /// gnome-terminal, ptyxis, kgx: `--working-directory=`, `--` before a command.
    Gnome,
    Xfce,
    Tilix,
    Alacritty,
    Kitty,
    Wezterm,
    Foot,
    /// xterm and the unknown: the folder as the current directory, `-e`.
    Plain,
}

const TERMINALS: &[(&str, TermKind)] = &[
    ("konsole", TermKind::Konsole),
    ("ptyxis", TermKind::Gnome),
    ("kgx", TermKind::Gnome),
    ("gnome-terminal", TermKind::Gnome),
    ("xfce4-terminal", TermKind::Xfce),
    ("tilix", TermKind::Tilix),
    ("alacritty", TermKind::Alacritty),
    ("kitty", TermKind::Kitty),
    ("wezterm", TermKind::Wezterm),
    ("foot", TermKind::Foot),
    ("xterm", TermKind::Plain),
];

impl Terminal {
    fn workdir_args(&self, folder: &Path) -> Vec<String> {
        let f = folder.to_string_lossy().into_owned();
        match self.kind {
            TermKind::Konsole => vec!["--workdir".into(), f],
            TermKind::Alacritty => vec!["--working-directory".into(), f],
            TermKind::Gnome | TermKind::Xfce | TermKind::Tilix | TermKind::Foot => {
                vec![format!("--working-directory={f}")]
            }
            TermKind::Kitty => vec!["--directory".into(), f],
            TermKind::Wezterm => vec!["start".into(), "--cwd".into(), f],
            TermKind::Plain => Vec::new(),
        }
    }

    /// The arguments before a command to run in it.
    fn exec_args(&self) -> Vec<String> {
        match self.kind {
            TermKind::Konsole | TermKind::Alacritty | TermKind::Tilix | TermKind::Plain => {
                vec!["-e".into()]
            }
            TermKind::Gnome => vec!["--".into()],
            TermKind::Xfce => vec!["-x".into()],
            TermKind::Wezterm => vec!["start".into(), "--".into()],
            TermKind::Kitty | TermKind::Foot => Vec::new(),
        }
    }
}

/// The user's terminal: `$TERMINAL`, then the desktop's own, then the
/// first of the known ones that is installed.
fn find_terminal() -> Option<Terminal> {
    let known = |program: &str| {
        let base = Path::new(program)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        TERMINALS
            .iter()
            .find(|(name, _)| *name == base)
            .map_or(TermKind::Plain, |(_, kind)| *kind)
    };
    if let Ok(program) = std::env::var("TERMINAL") {
        let program = program.trim().to_owned();
        if !program.is_empty() && on_path(&program) {
            let kind = known(&program);
            return Some(Terminal { program, kind });
        }
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let preferred: &[&str] = if desktop.contains("kde") {
        &["konsole"]
    } else if desktop.contains("gnome") {
        &["ptyxis", "kgx", "gnome-terminal"]
    } else if desktop.contains("xfce") {
        &["xfce4-terminal"]
    } else {
        &[]
    };
    preferred
        .iter()
        .copied()
        .chain(TERMINALS.iter().map(|(name, _)| *name))
        .find(|name| on_path(name))
        .map(|name| Terminal {
            program: name.to_owned(),
            kind: known(name),
        })
}

/// `program` is a path to a file, or a file in a `$PATH` folder.
fn on_path(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// `command` wrapped to run in the user's terminal.
fn in_terminal(command: &[String], dir: Option<&Path>) -> io::Result<Vec<String>> {
    let term = find_terminal().ok_or_else(no_terminal)?;
    let mut out = vec![term.program.clone()];
    if let Some(dir) = dir {
        out.extend(term.workdir_args(dir));
    }
    out.extend(term.exec_args());
    out.extend(command.iter().cloned());
    Ok(out)
}

/// Starts `command` in `dir`, in a process group of its own so it outlives
/// the app; a thread reaps it.
fn spawn(command: &[String], dir: Option<&Path>) -> io::Result<()> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no command"))?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = dir.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("cannot run {program}: {e}")))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn exec_lines_split_with_quotes_and_escapes() {
        assert_eq!(
            split_exec(r#"kate -b %U"#).unwrap(),
            s(&["kate", "-b", "%U"])
        );
        assert_eq!(
            split_exec(r#""/opt/My App/run" --name "a \"b\"" %f"#).unwrap(),
            s(&["/opt/My App/run", "--name", "a \"b\"", "%f"])
        );
        assert_eq!(split_exec(r#"x "open"#), None);
        assert_eq!(split_exec("  "), None);
    }

    #[test]
    fn field_codes_are_filled() {
        let items = vec![PathBuf::from("/a b.txt"), PathBuf::from("/c.txt")];
        // %F: one command with every file.
        assert_eq!(
            commands(&s(&["kate", "%F", "%i"]), "Kate", &items),
            [s(&["kate", "/a b.txt", "/c.txt"])]
        );
        // %u: one command per file, as URIs.
        assert_eq!(
            commands(&s(&["app", "--open=%u", "%c"]), "App", &items),
            [
                s(&["app", "--open=file:///a%20b.txt", "App"]),
                s(&["app", "--open=file:///c.txt", "App"])
            ]
        );
        // No files: the code leaves nothing.
        assert_eq!(commands(&s(&["app", "%U"]), "App", &[]), [s(&["app"])]);
        assert_eq!(
            commands(&s(&["app", "100%%"]), "App", &[]),
            [s(&["app", "100%"])]
        );
    }

    #[test]
    fn desktop_files_are_read() {
        let text = "[Desktop Entry]\nType=Application\nName=Text Editor\nName[de]=Texteditor\n\
                    Exec=editor %F\nMimeType=text/plain;text/markdown;\n\n[Desktop Action new]\n\
                    Name=New Window\nExec=editor --new\n";
        let entry = parse_desktop("editor.desktop", text, "de_DE.UTF-8").unwrap();
        assert_eq!(entry.name, "Texteditor");
        assert_eq!(entry.exec, "editor %F");
        assert_eq!(entry.types, s(&["text/plain", "text/markdown"]));
        assert_eq!(
            parse_desktop("e.desktop", text, "fr_FR").unwrap().name,
            "Text Editor"
        );
        let hidden = "[Desktop Entry]\nType=Application\nName=X\nExec=x\nNoDisplay=true\n";
        assert_eq!(parse_desktop("x.desktop", hidden, ""), None);
        assert_eq!(unescape(r"a\sb\\c"), r"a b\c");
    }

    #[test]
    fn names_find_their_types() {
        let mut db = MimeDb::default();
        db.add_globs("50:text/plain:*.txt\n50:text/x-csrc:*.c\n10:text/x-makefile:makefile\n55:application/x-compressed-tar:*.tar.gz\n50:application/gzip:*.gz\n");
        assert_eq!(db.glob_type("Notes.TXT").as_deref(), Some("text/plain"));
        assert_eq!(db.glob_type("Makefile").as_deref(), Some("text/x-makefile"));
        assert_eq!(
            db.glob_type("a.tar.gz").as_deref(),
            Some("application/x-compressed-tar")
        );
        assert_eq!(db.glob_type("README"), None);
        assert_eq!(db.glob_type(".txt"), None);
    }

    fn entry(id: &str, name: &str, types: &[&str]) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            exec: format!("{id} %F"),
            terminal: false,
            types: s(types),
        }
    }

    #[test]
    fn programs_are_chosen_default_first_then_direct_then_by_parent() {
        let mut db = MimeDb::default();
        db.add_pairs("text/x-csrc text/plain\n", true);
        let entries = vec![
            entry("zed.desktop", "Zed", &["text/x-csrc"]),
            entry("kate.desktop", "Kate", &["text/plain"]),
            entry("gimp.desktop", "GIMP", &["image/png"]),
            entry("vim.desktop", "Vim", &["text/plain"]),
        ];
        let mut lists = MimeApps::default();
        lists.add("[Default Applications]\ntext/plain=missing.desktop;vim.desktop\n[Removed Associations]\ntext/plain=kate.desktop\n");
        let ids = |apps: Vec<App>| apps.into_iter().map(|a| a.id).collect::<Vec<_>>();
        let apps = choose(&s(&["text/x-csrc"]), &db, &entries, &lists);
        assert!(apps[0].default);
        assert_eq!(ids(apps), ["vim.desktop", "zed.desktop"]);
        // A C file and a PNG: nothing opens both.
        assert!(choose(&s(&["text/x-csrc", "image/png"]), &db, &entries, &lists).is_empty());
    }

    #[test]
    fn terminals_get_the_folder_their_way() {
        let t = |kind| Terminal {
            program: "t".into(),
            kind,
        };
        let f = Path::new("/home/me");
        assert_eq!(
            t(TermKind::Konsole).workdir_args(f),
            s(&["--workdir", "/home/me"])
        );
        assert_eq!(
            t(TermKind::Alacritty).workdir_args(f),
            s(&["--working-directory", "/home/me"])
        );
        assert_eq!(
            t(TermKind::Gnome).workdir_args(f),
            s(&["--working-directory=/home/me"])
        );
        assert!(t(TermKind::Plain).workdir_args(f).is_empty());
        assert_eq!(t(TermKind::Gnome).exec_args(), s(&["--"]));
    }
}
