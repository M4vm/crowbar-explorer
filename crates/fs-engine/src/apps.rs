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
use std::ffi::OsString;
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
    apps_for_types(&Dirs::from_env(), |mime| {
        let mut types: Vec<String> = Vec::new();
        for item in items.iter().take(64) {
            let t = mime.type_of(item);
            if !types.contains(&t) {
                types.push(t);
            }
        }
        types
    })
}

/// The programs that open all of `types`, the default one first.
fn apps_for_types(dirs: &Dirs, types: impl FnOnce(&MimeDb) -> Vec<String>) -> Vec<App> {
    let mime = MimeDb::load(&dirs.data);
    let types = types(&mime);
    // Programs and settings may name a type by an alias (audio/mp3 for
    // audio/mpeg): compared by the canonical name, as files are.
    let mut entries = desktop_entries(&dirs.data);
    for entry in &mut entries {
        for t in &mut entry.types {
            *t = mime.canonical(t);
        }
    }
    let mut lists = MimeApps::load(dirs);
    lists.canonicalize(&mime);
    choose(&types, &mime, &entries, &lists)
}

/// What some files are, and what opens them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileType {
    /// The MIME type; "" when the files differ in it.
    pub mime: String,
    /// As the desktop calls it, in the user's language: "PDF document".
    pub name: String,
    /// The programs that open it, the default one first.
    pub apps: Vec<App>,
    /// Every other program that can be given a file, by name.
    pub others: Vec<App>,
}

/// The type `items` share. Reads the disk, and may start `xdg-mime`: call it
/// from a background thread.
#[cfg(target_os = "linux")]
pub fn file_type(items: &[PathBuf]) -> FileType {
    /// Items without a name pattern cost a process each.
    const MOST: usize = 64;
    let dirs = Dirs::from_env();
    let mime = MimeDb::load(&dirs.data);
    let mut types = items.iter().take(MOST).map(|i| mime.type_of(i));
    let Some(kind) = types.next() else {
        return FileType::default();
    };
    if items.len() > MOST || types.any(|t| t != kind) {
        return FileType::default();
    }
    let apps = apps_for(&items[..1]);
    let mut names: HashSet<String> = apps.iter().map(|a| a.name.clone()).collect();
    let mut others: Vec<App> = desktop_entries(&dirs.data)
        .into_iter()
        .filter(|e| !e.no_display)
        .filter(|e| ["%f", "%F", "%u", "%U"].iter().any(|c| e.exec.contains(c)))
        .filter(|e| names.insert(e.name.clone()))
        .map(|e| App {
            id: e.id,
            name: e.name,
            exec: e.exec,
            terminal: e.terminal,
            default: false,
        })
        .collect();
    others.sort_by_key(|a| a.name.to_lowercase());
    let name = name_of_type(&dirs, &kind);
    FileType {
        mime: kind,
        name,
        apps,
        others,
    }
}

/// What the desktop calls `item`'s type. Reads the disk, as [`file_type`].
#[cfg(target_os = "linux")]
pub(crate) fn type_name(item: &Path) -> String {
    let dirs = Dirs::from_env();
    let kind = MimeDb::load(&dirs.data).type_of(item);
    name_of_type(&dirs, &kind)
}

/// The name of the MIME type `kind`; itself when it has none.
#[cfg(target_os = "linux")]
fn name_of_type(dirs: &Dirs, kind: &str) -> String {
    let lang = language();
    dirs.data
        .iter()
        .filter_map(|d| std::fs::read_to_string(d.join("mime").join(format!("{kind}.xml"))).ok())
        .find_map(|xml| type_comment(&xml, &lang))
        .unwrap_or_else(|| kind.to_owned())
}

/// The user's language for messages ("en_GB.UTF-8"), or "".
fn language() -> String {
    std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_MESSAGES"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default()
}

/// The name in a type's shared-mime-info file (`<comment>`), in `lang` if it
/// has it. update-mime-database writes each on a line of its own.
#[cfg(target_os = "linux")]
fn type_comment(xml: &str, lang: &str) -> Option<String> {
    let lang = lang.split(['.', '@']).next().unwrap_or("");
    let short = lang.split('_').next().unwrap_or("");
    let mut best: Option<(u8, &str)> = None;
    for line in xml.lines() {
        let Some(rest) = line.trim().strip_prefix("<comment") else {
            continue;
        };
        let Some((attributes, text)) = rest.split_once('>') else {
            continue;
        };
        let text = text.strip_suffix("</comment>").unwrap_or(text);
        let of = attributes
            .split_once("xml:lang=\"")
            .and_then(|(_, l)| l.split('"').next())
            .map(|l| l.replace('-', "_"));
        let rank = match of.as_deref() {
            None => 1,
            Some(l) if !l.is_empty() && l == lang => 3,
            Some(l) if !l.is_empty() && l == short => 2,
            Some(_) => continue,
        };
        if best.is_none_or(|(r, _)| rank > r) {
            best = Some((rank, text));
        }
    }
    let text = best?.1;
    let text = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    (!text.is_empty()).then_some(text)
}

/// The desktop file id of the default program for `mime`.
#[cfg(target_os = "linux")]
pub fn default_for(mime: &str) -> Option<String> {
    let apps = apps_for_types(&Dirs::from_env(), |_| vec![mime.to_owned()]);
    apps.into_iter().find(|a| a.default).map(|a| a.id)
}

/// Makes the program with desktop file `id` the default for `mime`, in the
/// user's `mimeapps.list`, where the desktop's own settings keep it.
#[cfg(target_os = "linux")]
pub fn set_default(mime: &str, id: &str) -> io::Result<()> {
    change_lists(|old| with_default(old, mime, id))
}

/// Takes `id` out of the user's defaults for `mime`: the program that was
/// the default before, or the desktop's own, is it again.
#[cfg(target_os = "linux")]
pub fn unset_default(mime: &str, id: &str) -> io::Result<()> {
    change_lists(|old| without_default(old, mime, id))
}

/// Puts what `change` makes of the user's `mimeapps.list` in its place.
#[cfg(target_os = "linux")]
fn change_lists(change: impl FnOnce(&str) -> String) -> io::Result<()> {
    let dirs = Dirs::from_env();
    let dir = dirs
        .config
        .first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no settings folder known"))?;
    std::fs::create_dir_all(dir)?;
    let file = dir.join("mimeapps.list");
    // A link (settings kept elsewhere) stays one.
    let file = std::fs::canonicalize(&file).unwrap_or(file);
    let old = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    // Through a temporary file: a crash leaves the old one or the new.
    let new = file.with_extension(format!("crowbar-{}", std::process::id()));
    std::fs::write(&new, change(&old))
        .and_then(|()| match std::fs::metadata(&file) {
            Ok(m) => std::fs::set_permissions(&new, m.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&new, &file))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&new);
        })
}

/// `text` (a `mimeapps.list`) with `id` first among `mime`'s defaults and
/// added programs, and not among those removed. The rest stays as it is.
#[cfg(target_os = "linux")]
fn with_default(text: &str, mime: &str, id: &str) -> String {
    const GROUPS: [(&str, bool); 3] = [
        ("[Added Associations]", true),
        ("[Removed Associations]", false),
        ("[Default Applications]", true),
    ];
    with_places(text, mime, id, &GROUPS)
}

/// `text` (a `mimeapps.list`) with `id` neither a default for `mime` nor
/// added to it.
#[cfg(target_os = "linux")]
fn without_default(text: &str, mime: &str, id: &str) -> String {
    const GROUPS: [(&str, bool); 2] = [
        ("[Added Associations]", false),
        ("[Default Applications]", false),
    ];
    with_places(text, mime, id, &GROUPS)
}

/// `text` with `id` first for `mime` in the groups that want it, and not in
/// the others given.
#[cfg(target_os = "linux")]
fn with_places(text: &str, mime: &str, id: &str, groups: &[(&str, bool)]) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    for &(group, wanted) in groups {
        let start = lines.iter().position(|l| l.trim() == group);
        let Some(start) = start else {
            if wanted {
                if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    lines.push(String::new());
                }
                lines.push(group.to_owned());
                lines.push(format!("{mime}={id};"));
            }
            continue;
        };
        let end = lines[start + 1..]
            .iter()
            .position(|l| l.trim_start().starts_with('['))
            .map_or(lines.len(), |n| start + 1 + n);
        let at = (start + 1..end).find(|&i| {
            lines[i]
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == mime)
        });
        let mut ids: Vec<String> = at
            .and_then(|i| lines[i].split_once('='))
            .map(|(_, v)| v.split(';').map(str::trim))
            .into_iter()
            .flatten()
            .filter(|x| !x.is_empty() && *x != id)
            .map(str::to_owned)
            .collect();
        if wanted {
            ids.insert(0, id.to_owned());
        }
        let line = format!("{mime}={};", ids.join(";"));
        match at {
            Some(i) if ids.is_empty() => {
                lines.remove(i);
            }
            Some(i) => lines[i] = line,
            None if wanted => lines.insert(start + 1, line),
            None => {}
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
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
    let term = if app.terminal {
        Some(find_terminal().ok_or_else(no_terminal)?)
    } else {
        None
    };
    for command in commands(&args, &app.name, items) {
        let command = match &term {
            Some(term) => term.command(dir.as_deref(), &command),
            None => command,
        };
        spawn(&command, dir.as_deref())?;
    }
    Ok(())
}

/// Opens the user's terminal in `folder`. Not waited for.
pub fn open_terminal(folder: &Path) -> io::Result<()> {
    let term = find_terminal().ok_or_else(no_terminal)?;
    spawn(&term.command(Some(folder), &[]), Some(folder))
}

/// Runs the script at `item` in the user's terminal, in its own folder. The
/// terminal waits for Enter at the end, so that what it wrote can be read.
#[cfg(target_os = "linux")]
pub(crate) fn run_in_terminal(item: &Path) -> io::Result<()> {
    // The path is an argument, never part of the command's text.
    const RUN: &str =
        r#""$1"; printf '\nFinished (exit code %s). Press Enter to close. ' "$?"; read -r _"#;
    let term = find_terminal().ok_or_else(no_terminal)?;
    let run: [OsString; 5] = [
        "sh".into(),
        "-c".into(),
        RUN.into(),
        "sh".into(),
        item.into(),
    ];
    spawn(&term.command(item.parent(), &run), item.parent())
}

fn no_terminal() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "no terminal found (set $TERMINAL to the one you use)",
    )
}

/// Where the desktop's data and settings are (the XDG base folders).
pub(crate) struct Dirs {
    /// `$XDG_DATA_HOME`, then `$XDG_DATA_DIRS`.
    pub(crate) data: Vec<PathBuf>,
    /// `$XDG_CONFIG_HOME`, then `$XDG_CONFIG_DIRS`.
    pub(crate) config: Vec<PathBuf>,
    /// `$XDG_CURRENT_DESKTOP`, lower case ("kde", "gnome").
    pub(crate) desktops: Vec<String>,
}

impl Dirs {
    pub(crate) fn from_env() -> Dirs {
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

/// The desktop's data folders, the user's first (`$XDG_DATA_HOME`, then
/// `$XDG_DATA_DIRS`).
pub fn data_dirs() -> Vec<PathBuf> {
    Dirs::from_env().data
}

/// One `globs2` line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Glob {
    weight: u32,
    mime: String,
    /// Lower case unless `case_sensitive`.
    pattern: String,
    /// The `cs` flag: `*.C` (C++) is not `*.c` (C).
    case_sensitive: bool,
}

/// shared-mime-info's name patterns, parents and aliases.
#[derive(Default)]
pub struct MimeDb {
    globs: Vec<Glob>,
    parents: HashMap<String, Vec<String>>,
    aliases: HashMap<String, String>,
}

impl MimeDb {
    /// Reads the `mime` folders in `data`.
    pub fn load(data: &[PathBuf]) -> MimeDb {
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
            let case_sensitive = parts
                .next()
                .is_some_and(|flags| flags.split(',').any(|f| f.trim() == "cs"));
            self.globs.push(Glob {
                weight,
                mime: mime.to_owned(),
                pattern: if case_sensitive {
                    glob.to_owned()
                } else {
                    glob.to_lowercase()
                },
                case_sensitive,
            });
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

    /// `mime` by its main name, when it is an alias.
    pub fn canonical(&self, mime: &str) -> String {
        self.aliases
            .get(mime)
            .cloned()
            .unwrap_or_else(|| mime.to_owned())
    }

    /// The type of a file by its name: the heaviest matching pattern, the
    /// longest among equals, a case-sensitive one before one that is not.
    pub fn glob_type(&self, name: &str) -> Option<String> {
        let lower = name.to_lowercase();
        self.globs
            .iter()
            .filter(|g| {
                let name = if g.case_sensitive { name } else { &lower };
                glob_matches(&g.pattern, name)
            })
            .max_by_key(|g| (g.weight, g.pattern.len(), g.case_sensitive))
            .map(|g| self.canonical(&g.mime))
    }

    /// The patterns that are whole names, and those of a name's start.
    #[cfg(unix)]
    pub(crate) fn named_types(&self) -> crate::icon_theme::NamedTypes {
        let mut out = crate::icon_theme::NamedTypes::default();
        let special = ['*', '?', '['];
        for g in self.globs.iter().filter(|g| !g.case_sensitive) {
            let mime = self.canonical(&g.mime);
            if !g.pattern.contains(special) {
                out.whole.insert(g.pattern.clone(), mime);
            } else if let Some(start) = g.pattern.strip_suffix('*') {
                if !start.is_empty() && !start.contains(special) && !start.contains('.') {
                    out.starts.push((start.to_owned(), mime));
                }
            }
        }
        out
    }

    fn type_of(&self, path: &Path) -> String {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.is_dir() {
                return "inode/directory".to_owned();
            }
            // Never opened to see what is in them: a pipe would wait.
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                let kind = meta.file_type();
                for (is, name) in [
                    (kind.is_fifo(), "inode/fifo"),
                    (kind.is_socket(), "inode/socket"),
                    (kind.is_char_device(), "inode/chardevice"),
                    (kind.is_block_device(), "inode/blockdevice"),
                ] {
                    if is {
                        return name.to_owned();
                    }
                }
            }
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
    pub(crate) fn with_parents(&self, mime: &str) -> Vec<String> {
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
/// taken literally) against a name (lower case for a pattern that is).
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
    /// Not in menus: only there for the types it opens.
    no_display: bool,
    types: Vec<String>,
}

/// Every application in `data`'s `applications` folders;
/// an id found in an earlier folder hides the later ones.
fn desktop_entries(data: &[PathBuf]) -> Vec<Entry> {
    let lang = language();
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

/// What the desktop calls its programs, to name a running one.
#[cfg(target_os = "linux")]
pub(crate) struct Names {
    /// By desktop file id, without ".desktop".
    ids: HashMap<String, String>,
    /// By the file name of the program run.
    programs: HashMap<String, String>,
}

#[cfg(target_os = "linux")]
impl Names {
    /// Reads every desktop file: a few milliseconds.
    pub(crate) fn load() -> Names {
        Names::new(desktop_entries(&Dirs::from_env().data))
    }

    fn new(entries: Vec<Entry>) -> Names {
        let mut names = Names {
            ids: HashMap::new(),
            programs: HashMap::new(),
        };
        // How many arguments the entry naming a program has: the plainest
        // command names it (a browser, not a web page kept as a program).
        let mut plain: HashMap<String, usize> = HashMap::new();
        for e in entries.into_iter().filter(|e| !e.no_display) {
            let mut args = split_exec(&e.exec)
                .unwrap_or_default()
                .into_iter()
                .skip_while(|a| a.contains('=') || a == "env" || a.ends_with("/env"));
            if let Some(program) = args.next() {
                let program = program.rsplit('/').next().unwrap_or_default().to_owned();
                let more = args.filter(|a| !a.starts_with('%')).count();
                if plain.get(&program).is_none_or(|&least| more < least) {
                    plain.insert(program.clone(), more);
                    names.programs.insert(program, e.name.clone());
                }
            }
            let id = e.id.strip_suffix(".desktop").unwrap_or(&e.id).to_owned();
            names.ids.entry(id).or_insert(e.name);
        }
        names
    }

    pub(crate) fn of_id(&self, id: &str) -> Option<&str> {
        self.ids.get(id).map(String::as_str)
    }

    /// None for programs that only start others: their entries are named
    /// after what they start.
    pub(crate) fn of_program(&self, program: &str) -> Option<&str> {
        if matches!(program, "flatpak" | "snap" | "sh" | "bash" | "python3") {
            return None;
        }
        self.programs.get(program).map(String::as_str)
    }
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
/// (`Hidden` means that it was removed).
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
    if keys.get("Type") != Some(&"Application") || flag("Hidden") {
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
        no_display: flag("NoDisplay"),
        types,
    })
}

/// A desktop file's string escapes: `\s`, `\n`, `\t`, `\r`, `\\`.
pub fn unescape(value: &str) -> String {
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
    /// Per type, the default programs in order of preference, but for those
    /// removed by a file that takes precedence.
    defaults: HashMap<String, Vec<String>>,
    /// Added by a file and not removed by one that takes precedence.
    added: HashMap<String, Vec<String>>,
    /// Removed by any file: applies to what the files of less precedence
    /// add (already left out of `added`) and to the desktop files' lists.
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
                "[Default Applications]" | "[Added Associations]" => {
                    // A file before this one removed it: it stays removed.
                    let removed = self.removed.get(&mime);
                    let ids = ids.filter(|id| !removed.is_some_and(|r| r.contains(id)));
                    let list = match group {
                        "[Default Applications]" => &mut self.defaults,
                        _ => &mut self.added,
                    };
                    list.entry(mime).or_default().extend(ids);
                }
                "[Removed Associations]" => self.removed.entry(mime).or_default().extend(ids),
                _ => {}
            }
        }
    }

    /// Every type key by its canonical name, the lists of aliases merged
    /// in after the canonical type's own.
    fn canonicalize(&mut self, mime: &MimeDb) {
        fn merge<V: Default + Extend<String> + IntoIterator<Item = String>>(
            map: &mut HashMap<String, V>,
            mime: &MimeDb,
        ) {
            let aliased: Vec<String> = map
                .keys()
                .filter(|k| mime.canonical(k) != **k)
                .cloned()
                .collect();
            for key in aliased {
                if let Some(values) = map.remove(&key) {
                    map.entry(mime.canonical(&key)).or_default().extend(values);
                }
            }
        }
        merge(&mut self.defaults, mime);
        merge(&mut self.added, mime);
        merge(&mut self.removed, mime);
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
            // The spec wants a default program to be associated with the type
            // some way. The desktops do not check, and open files with it all
            // the same (Okular, whose main file names no PDF): so it is.
            let added = [&lists.added, &lists.defaults]
                .into_iter()
                .filter_map(|list| list.get(member))
                .flatten();
            let listed = entries
                .iter()
                .filter(|e| e.types.iter().any(|x| x == member))
                .map(|e| e.id.as_str());
            // Added ones were already checked against the removals that
            // take precedence over them; the desktop files' own lists come
            // last, under every removal.
            let listed = listed.filter(|id| !removed.is_some_and(|r| r.contains(*id)));
            for id in added.map(String::as_str).chain(listed) {
                if by_id.contains_key(id) {
                    here.entry(id).or_insert(distance);
                }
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
    let mut apps: Vec<(bool, usize, bool, App)> = rank
        .into_iter()
        .filter_map(|(id, distance)| {
            let e = by_id.get(id)?;
            let is_default = default.as_deref() == Some(id);
            Some((
                is_default,
                distance.min(1),
                e.no_display,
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
            .then_with(|| a.3.name.to_lowercase().cmp(&b.3.name.to_lowercase()))
            .then_with(|| (a.2, &a.3.id).cmp(&(b.2, &b.3.id)))
    });
    // Two desktop files with the same name (a Flatpak and a package): one,
    // rather one that is in the menus.
    let mut names = HashSet::new();
    apps.into_iter()
        .map(|(_, _, _, app)| app)
        .filter(|app| names.insert(app.name.clone()))
        .collect()
}

/// An `Exec=` line split into arguments: spaces separate them, double
/// quotes group them (`\"`, `` \` ``, `\$`, `\\` escaped inside).
pub fn split_exec(exec: &str) -> Option<Vec<String>> {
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
/// `%u` mean one command per item. Paths stay as they are on the disk
/// (`OsString`), whatever their bytes.
fn commands(args: &[String], name: &str, items: &[PathBuf]) -> Vec<Vec<OsString>> {
    let one_each = args.iter().any(|a| a.contains("%f") || a.contains("%u"));
    let uri = |p: &PathBuf| -> OsString {
        crate::uri::file_uri(p).map_or_else(|| p.clone().into_os_string(), OsString::from)
    };
    let path = |p: &PathBuf| -> OsString { p.clone().into_os_string() };
    let fill = |items: &[PathBuf]| -> Vec<OsString> {
        let mut out = Vec::new();
        for arg in args {
            match arg.as_str() {
                "%F" => out.extend(items.iter().map(path)),
                "%U" => out.extend(items.iter().map(uri)),
                "%i" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
                _ => {
                    let mut filled = OsString::new();
                    let mut chars = arg.chars();
                    while let Some(c) = chars.next() {
                        if c != '%' {
                            filled.push(c.encode_utf8(&mut [0; 4]));
                            continue;
                        }
                        match chars.next() {
                            Some('%') => filled.push("%"),
                            Some('f') => {
                                if let Some(p) = items.first() {
                                    filled.push(path(p));
                                }
                            }
                            Some('u') => {
                                if let Some(p) = items.first() {
                                    filled.push(uri(p));
                                }
                            }
                            Some('c') => filled.push(name),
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
    /// The whole command line: the terminal in `folder` (if given), running
    /// `run` (if not empty) instead of a shell.
    fn command(&self, folder: Option<&Path>, run: &[OsString]) -> Vec<OsString> {
        let mut out: Vec<OsString> = vec![self.program.clone().into()];
        let flag_eq = |flag: &str, f: &Path| {
            let mut arg = OsString::from(flag);
            arg.push(f.as_os_str());
            arg
        };
        if let Some(f) = folder {
            match self.kind {
                TermKind::Konsole => out.extend(["--workdir".into(), f.into()]),
                TermKind::Alacritty => out.extend(["--working-directory".into(), f.into()]),
                TermKind::Gnome | TermKind::Xfce | TermKind::Tilix | TermKind::Foot => {
                    out.push(flag_eq("--working-directory=", f));
                }
                TermKind::Kitty => out.extend(["--directory".into(), f.into()]),
                TermKind::Wezterm => out.extend(["start".into(), "--cwd".into(), f.into()]),
                TermKind::Plain => {}
            }
        } else if self.kind == TermKind::Wezterm && !run.is_empty() {
            out.push("start".into());
        }
        if run.is_empty() {
            return out;
        }
        // What comes before the command: wezterm's `start` is in already.
        let before: &[&str] = match self.kind {
            TermKind::Konsole | TermKind::Alacritty | TermKind::Plain => &["-e"],
            TermKind::Gnome | TermKind::Wezterm => &["--"],
            // -x takes the rest of the line; -e would take one string.
            TermKind::Xfce | TermKind::Tilix => &["-x"],
            TermKind::Kitty | TermKind::Foot => &[],
        };
        out.extend(before.iter().map(OsString::from));
        out.extend(run.iter().cloned());
        out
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

fn on_path(program: &str) -> bool {
    find_program(program).is_some()
}

/// Where `program` is: a path to a file, or a file in a `$PATH` folder.
pub fn find_program(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program)).filter(|p| p.is_file());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

/// Starts `command` in `dir`, in a process group of its own so it outlives
/// the app; a thread reaps it.
pub(crate) fn spawn(command: &[OsString], dir: Option<&Path>) -> io::Result<()> {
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
    let mut child = cmd.spawn().map_err(|e| {
        let name = Path::new(program).display();
        io::Error::new(e.kind(), format!("cannot run {name}: {e}"))
    })?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn o(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_type_is_named_in_the_users_language() {
        let xml = "<mime-type>\n  <comment>C &amp; C++</comment>\n  \
                   <comment xml:lang=\"sr-Cyrl\">x</comment>\n  \
                   <comment xml:lang=\"de\">C-Datei</comment>\n</mime-type>";
        assert_eq!(type_comment(xml, "de_AT.UTF-8").unwrap(), "C-Datei");
        assert_eq!(type_comment(xml, "en_GB.UTF-8").unwrap(), "C & C++");
        assert_eq!(type_comment(xml, "").unwrap(), "C & C++");
        assert_eq!(type_comment("<a/>", "de"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_default_leaves_the_rest_of_the_file() {
        let old = "# mine\n[Added Associations]\ntext/plain=a.desktop;b.desktop;\n\n\
                   [Removed Associations]\ntext/plain=b.desktop;\nimage/png=b.desktop;\n\n\
                   [Default Applications]\nimage/png=c.desktop\n";
        assert_eq!(
            with_default(old, "text/plain", "b.desktop"),
            "# mine\n[Added Associations]\ntext/plain=b.desktop;a.desktop;\n\n\
             [Removed Associations]\nimage/png=b.desktop;\n\n\
             [Default Applications]\ntext/plain=b.desktop;\nimage/png=c.desktop\n"
        );
        assert_eq!(
            with_default("", "a/b", "x.desktop"),
            "[Added Associations]\na/b=x.desktop;\n\n[Default Applications]\na/b=x.desktop;\n"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_default_taken_back_gives_way_to_the_one_before() {
        let old = "[Added Associations]\na/b=y.desktop;\n\n\
                   [Default Applications]\na/b=y.desktop;\nc/d=x.desktop;\n";
        let set = with_default(old, "a/b", "x.desktop");
        assert_eq!(without_default(&set, "a/b", "x.desktop"), old);
        // The only one: the desktop's own list decides again.
        assert_eq!(
            without_default(
                "[Default Applications]\na/b=x.desktop\n",
                "a/b",
                "x.desktop"
            ),
            "[Default Applications]\n"
        );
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

    #[cfg(unix)] // Paths as Linux has them.
    #[test]
    fn field_codes_are_filled() {
        let items = vec![PathBuf::from("/a b.txt"), PathBuf::from("/c.txt")];
        // %F: one command with every file.
        assert_eq!(
            commands(&s(&["kate", "%F", "%i"]), "Kate", &items),
            [o(&["kate", "/a b.txt", "/c.txt"])]
        );
        // %u: one command per file, as URIs.
        assert_eq!(
            commands(&s(&["app", "--open=%u", "%c"]), "App", &items),
            [
                o(&["app", "--open=file:///a%20b.txt", "App"]),
                o(&["app", "--open=file:///c.txt", "App"])
            ]
        );
        // No files: the code leaves nothing.
        assert_eq!(commands(&s(&["app", "%U"]), "App", &[]), [o(&["app"])]);
        assert_eq!(
            commands(&s(&["app", "100%%"]), "App", &[]),
            [o(&["app", "100%"])]
        );
    }

    #[cfg(unix)]
    #[test]
    fn paths_that_are_not_utf8_reach_the_program_as_they_are() {
        use std::os::unix::ffi::OsStringExt;
        let name = OsString::from_vec(b"/caf\xe9.txt".to_vec());
        let items = vec![PathBuf::from(name.clone())];
        assert_eq!(
            commands(&s(&["kate", "%F"]), "Kate", &items),
            [vec![OsString::from("kate"), name.clone()]]
        );
        let mut joined = OsString::from("--file=");
        joined.push(&name);
        assert_eq!(
            commands(&s(&["app", "--file=%f"]), "App", &items),
            [vec![OsString::from("app"), joined]]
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
        let with = |line: &str| {
            let text = format!("[Desktop Entry]\nType=Application\nName=X\nExec=x\n{line}\n");
            parse_desktop("x.desktop", &text, "")
        };
        assert_eq!(with("Hidden=true"), None);
        assert!(with("NoDisplay=true").unwrap().no_display);
        assert!(!with("NoDisplay=false").unwrap().no_display);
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
            no_display: false,
            types: s(types),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_programs_get_the_desktops_names() {
        let with = |id: &str, name: &str, exec: &str| Entry {
            exec: exec.to_owned(),
            ..entry(id, name, &[])
        };
        let names = Names::new(vec![
            with("page.desktop", "A page", "/usr/bin/web --app=page %U"),
            with("web.desktop", "Web", "env LANG=C /usr/bin/web"),
            with("org.x.Draw.desktop", "Draw", "flatpak run org.x.Draw"),
        ]);
        assert_eq!(names.of_program("web"), Some("Web"));
        assert_eq!(names.of_program("flatpak"), None);
        assert_eq!(names.of_program("other"), None);
        assert_eq!(names.of_id("org.x.Draw"), Some("Draw"));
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

    /// KDE's Okular: its main desktop file is the default for PDFs and does
    /// not name them; another, not in menus, does.
    #[test]
    fn a_default_that_does_not_name_the_type_is_offered_first() {
        let hidden = |id: &str, name: &str| Entry {
            no_display: true,
            ..entry(id, name, &["application/pdf"])
        };
        let entries = vec![
            entry("evince.desktop", "Evince", &["application/pdf"]),
            entry("okular.desktop", "Okular", &["application/x-okular"]),
            hidden("okular_pdf.desktop", "Okular"),
            hidden("import.desktop", "Import"),
        ];
        let db = MimeDb::default();
        let chosen = |lists: &MimeApps| {
            let apps = choose(&s(&["application/pdf"]), &db, &entries, lists);
            let of = |a: App| (a.id, a.default);
            apps.into_iter().map(of).collect::<Vec<_>>()
        };
        let of = |id: &str, default| (id.to_owned(), default);
        let default = "[Default Applications]\napplication/pdf=okular.desktop\n";
        let mut lists = MimeApps::default();
        lists.add(default);
        assert_eq!(
            chosen(&lists),
            [
                of("okular.desktop", true),
                of("evince.desktop", false),
                of("import.desktop", false)
            ]
        );
        // Removed by the user: the system's default does not count.
        let mut lists = MimeApps::default();
        lists.add("[Removed Associations]\napplication/pdf=okular.desktop\n");
        lists.add(default);
        assert_eq!(
            chosen(&lists),
            [
                of("evince.desktop", false),
                of("import.desktop", false),
                of("okular_pdf.desktop", false)
            ]
        );
    }

    #[test]
    fn terminals_get_the_folder_and_command_their_way() {
        let t = |kind| Terminal {
            program: "t".into(),
            kind,
        };
        let f = Path::new("/home/me");
        let vim = o(&["vim", "a.txt"]);
        assert_eq!(
            t(TermKind::Konsole).command(Some(f), &[]),
            o(&["t", "--workdir", "/home/me"])
        );
        assert_eq!(
            t(TermKind::Alacritty).command(Some(f), &vim),
            o(&["t", "--working-directory", "/home/me", "-e", "vim", "a.txt"])
        );
        assert_eq!(
            t(TermKind::Gnome).command(Some(f), &vim),
            o(&["t", "--working-directory=/home/me", "--", "vim", "a.txt"])
        );
        // Tilix: -x takes the rest of the line.
        assert_eq!(
            t(TermKind::Tilix).command(Some(f), &vim),
            o(&["t", "--working-directory=/home/me", "-x", "vim", "a.txt"])
        );
        // wezterm: one `start`, with or without a folder.
        assert_eq!(
            t(TermKind::Wezterm).command(Some(f), &vim),
            o(&["t", "start", "--cwd", "/home/me", "--", "vim", "a.txt"])
        );
        assert_eq!(
            t(TermKind::Wezterm).command(None, &vim),
            o(&["t", "start", "--", "vim", "a.txt"])
        );
        assert_eq!(t(TermKind::Plain).command(Some(f), &[]), o(&["t"]));
    }

    #[test]
    fn case_sensitive_patterns_tell_c_from_cpp() {
        let mut db = MimeDb::default();
        db.add_globs("50:text/x-csrc:*.c\n50:text/x-c++src:*.C:cs\n");
        assert_eq!(db.glob_type("main.c").as_deref(), Some("text/x-csrc"));
        assert_eq!(db.glob_type("main.C").as_deref(), Some("text/x-c++src"));
        // The other order in the file gives the same answers.
        let mut db = MimeDb::default();
        db.add_globs("50:text/x-c++src:*.C:cs\n50:text/x-csrc:*.c\n");
        assert_eq!(db.glob_type("main.c").as_deref(), Some("text/x-csrc"));
        assert_eq!(db.glob_type("main.C").as_deref(), Some("text/x-c++src"));
    }

    #[test]
    fn aliases_and_removals_follow_the_spec() {
        let mut db = MimeDb::default();
        db.add_pairs("audio/mp3 audio/mpeg\n", false);
        // The user's file first: it adds foo; the system's removes foo and
        // names vlc the default for the alias.
        let mut lists = MimeApps::default();
        lists.add("[Added Associations]\ntext/plain=foo.desktop\n");
        lists.add("[Removed Associations]\ntext/plain=foo.desktop;bar.desktop\n[Default Applications]\naudio/mp3=vlc.desktop\n");
        lists.canonicalize(&db);
        let mut vlc = entry("vlc.desktop", "VLC", &["audio/mp3"]);
        vlc.types = vlc.types.iter().map(|t| db.canonical(t)).collect();
        let entries = vec![
            entry("foo.desktop", "Foo", &[]),
            entry("bar.desktop", "Bar", &["text/plain"]),
            vlc,
        ];
        let ids = |apps: Vec<App>| apps.into_iter().map(|a| a.id).collect::<Vec<_>>();
        // foo stays (added before the removal); bar goes (its own list).
        assert_eq!(
            ids(choose(&s(&["text/plain"]), &db, &entries, &lists)),
            ["foo.desktop"]
        );
        let songs = choose(&s(&["audio/mpeg"]), &db, &entries, &lists);
        assert!(songs[0].default && songs[0].id == "vlc.desktop");
    }
}
