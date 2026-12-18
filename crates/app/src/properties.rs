//! The Properties window where the system has none (Linux): what the chosen
//! items are, where, how big, when changed, who owns them and their
//! permissions.
//!
//! Everything is read on a thread of its own ("crowbar-properties"): first
//! the facts that one look at each item gives, then a folder's total size,
//! which walks the whole tree and can take a while. Closing the window
//! stops the walk.
#![allow(clippy::disallowed_methods)] // The reads run on the properties thread.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use crossbeam_channel::Receiver;
use crowbar_fs_engine::{folder_size, StdLister};

/// One line of the window: a label and its value.
pub type Fact = (&'static str, String);

/// What the thread found.
enum Found {
    Facts(Vec<Fact>),
    /// The total size, files and folders inside (folders only).
    Size {
        bytes: u64,
        files: u64,
        dirs: u64,
        errors: u64,
    },
    Failed(String),
    /// Nothing more to read.
    Done,
}

/// The open window.
pub struct Properties {
    /// The window's title ("photos", "3 items").
    pub title: String,
    pub facts: Vec<Fact>,
    /// "Size" and "Contains" once a folder's walk is done.
    pub size: Option<Vec<Fact>>,
    /// A folder is being walked.
    pub sizing: bool,
    pub error: Option<String>,
    found: Receiver<Found>,
    stop: Arc<AtomicBool>,
}

impl Properties {
    /// Starts reading `items`' properties.
    pub fn open(items: Vec<PathBuf>, ctx: &egui::Context) -> Properties {
        let title = match items.as_slice() {
            [one] => name_of(one),
            many => format!("{} items", crate::format::thousands(many.len() as u64)),
        };
        let (send, found) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let repaint = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("crowbar-properties".into())
            .spawn(move || {
                let tell = |f: Found| {
                    let _ = send.send(f);
                    repaint.request_repaint();
                };
                read(&items, &thread_stop, &tell);
            });
        Properties {
            title,
            facts: Vec::new(),
            size: None,
            sizing: true,
            error: None,
            found,
            stop,
        }
    }

    /// Takes in what the thread found. Call once per frame.
    pub fn poll(&mut self) {
        while let Ok(found) = self.found.try_recv() {
            match found {
                Found::Facts(facts) => self.facts = facts,
                Found::Size {
                    bytes,
                    files,
                    dirs,
                    errors,
                } => {
                    self.sizing = false;
                    self.size = Some(size_facts(bytes, files, dirs, errors));
                }
                Found::Done => self.sizing = false,
                Found::Failed(e) => {
                    self.sizing = false;
                    self.error = Some(e);
                }
            }
        }
    }
}

impl Drop for Properties {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn size_facts(bytes: u64, files: u64, dirs: u64, errors: u64) -> Vec<Fact> {
    let mut out = vec![("Size", bytes_text(bytes))];
    let mut contains = format!(
        "{} {}, {} {}",
        crate::format::thousands(files),
        if files == 1 { "file" } else { "files" },
        crate::format::thousands(dirs),
        if dirs == 1 { "folder" } else { "folders" },
    );
    if errors > 0 {
        contains.push_str(&format!(
            " ({} could not be read)",
            crate::format::thousands(errors)
        ));
    }
    out.push(("Contains", contains));
    out
}

/// "8.42 GB (9,040,123,456 bytes)".
fn bytes_text(bytes: u64) -> String {
    format!(
        "{} ({} bytes)",
        crate::format::total(bytes),
        crate::format::thousands(bytes)
    )
}

fn date(t: std::io::Result<SystemTime>) -> Option<String> {
    t.ok().map(crate::format::date_time)
}

/// The thread's work: the facts, then the sizes of folders.
fn read(items: &[PathBuf], stop: &AtomicBool, tell: &dyn Fn(Found)) {
    let mut metas = Vec::new();
    for item in items {
        match std::fs::symlink_metadata(item) {
            Ok(meta) => metas.push((item.clone(), meta)),
            Err(e) => {
                tell(Found::Failed(format!("{}: {e}", name_of(item))));
                return;
            }
        }
    }
    let facts = match metas.as_slice() {
        [(path, meta)] => one_item(path, meta),
        _ => many_items(&metas),
    };
    tell(Found::Facts(facts));
    // Sizes: files add their own; folders are walked.
    let (mut bytes, mut files, mut dirs, mut errors) = (0, 0, 0, 0);
    let mut any_folder = false;
    for (path, meta) in &metas {
        if meta.is_dir() {
            any_folder = true;
            match folder_size(&StdLister, path, stop) {
                Ok(size) => {
                    bytes += size.bytes;
                    files += size.files;
                    dirs += size.dirs;
                    errors += size.errors;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return,
                Err(e) => {
                    tell(Found::Failed(format!(
                        "Cannot total {}: {e}",
                        name_of(path)
                    )));
                    return;
                }
            }
            // A folder counts in "Contains" when several items are chosen.
            if metas.len() > 1 {
                dirs += 1;
            }
        } else {
            bytes += meta.len();
            files += 1;
        }
    }
    if any_folder || metas.len() > 1 {
        tell(Found::Size {
            bytes,
            files,
            dirs,
            errors,
        });
    } else {
        // One file: its size is among the facts already.
        tell(Found::Done);
    }
}

fn one_item(path: &Path, meta: &std::fs::Metadata) -> Vec<Fact> {
    let mut facts = vec![("Name", name_of(path))];
    let kind = if meta.file_type().is_symlink() {
        "Link".to_owned()
    } else if meta.is_dir() {
        "Folder".to_owned()
    } else {
        match path.extension() {
            Some(ext) if !ext.is_empty() => {
                format!("{} file", ext.to_string_lossy().to_uppercase())
            }
            _ => "File".to_owned(),
        }
    };
    facts.push(("Type", kind));
    if meta.file_type().is_symlink() {
        if let Ok(target) = std::fs::read_link(path) {
            facts.push(("Points to", target.display().to_string()));
        }
    }
    if let Some(parent) = path.parent() {
        facts.push(("Location", parent.display().to_string()));
    }
    if !meta.is_dir() {
        facts.push(("Size", bytes_text(meta.len())));
    }
    if let Some(t) = date(meta.modified()) {
        facts.push(("Modified", t));
    }
    if let Some(t) = date(meta.accessed()) {
        facts.push(("Accessed", t));
    }
    if let Some(t) = date(meta.created()) {
        facts.push(("Created", t));
    }
    facts.extend(owner_and_mode(meta));
    facts
}

fn many_items(metas: &[(PathBuf, std::fs::Metadata)]) -> Vec<Fact> {
    let folders = metas.iter().filter(|(_, m)| m.is_dir()).count() as u64;
    let files = metas.len() as u64 - folders;
    let mut facts = vec![(
        "Chosen",
        format!(
            "{} {}, {} {}",
            crate::format::thousands(files),
            if files == 1 { "file" } else { "files" },
            crate::format::thousands(folders),
            if folders == 1 { "folder" } else { "folders" },
        ),
    )];
    let parent = metas.first().and_then(|(p, _)| p.parent());
    if let Some(parent) = parent.filter(|dir| metas.iter().all(|(p, _)| p.parent() == Some(dir))) {
        facts.push(("Location", parent.display().to_string()));
    }
    facts
}

#[cfg(unix)]
fn owner_and_mode(meta: &std::fs::Metadata) -> Vec<Fact> {
    use std::os::unix::fs::MetadataExt;
    let user = name_in("/etc/passwd", meta.uid()).unwrap_or_else(|| meta.uid().to_string());
    let group = name_in("/etc/group", meta.gid()).unwrap_or_else(|| meta.gid().to_string());
    vec![
        ("Owner", format!("{user} (group {group})")),
        ("Permissions", mode_text(meta.mode())),
    ]
}

#[cfg(not(unix))]
fn owner_and_mode(_meta: &std::fs::Metadata) -> Vec<Fact> {
    Vec::new()
}

/// The name for `id` in `/etc/passwd` or `/etc/group` (`name:x:id:...`).
/// Accounts from a directory service are not there: the number is shown.
#[cfg(unix)]
fn name_in(file: &str, id: u32) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    find_name(&text, id)
}

#[cfg_attr(not(unix), allow(dead_code))]
fn find_name(text: &str, id: u32) -> Option<String> {
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        (fields.next()?.parse::<u32>().ok()? == id).then(|| name.to_owned())
    })
}

/// "rwxr-xr-x (755)", for the owner, the group and others.
#[cfg_attr(not(unix), allow(dead_code))]
fn mode_text(mode: u32) -> String {
    let mut text = String::with_capacity(9);
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 7;
        text.push(if bits & 4 != 0 { 'r' } else { '-' });
        text.push(if bits & 2 != 0 { 'w' } else { '-' });
        text.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    format!("{text} ({:o})", mode & 0o7777)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_and_owners_read_as_people_say_them() {
        assert_eq!(mode_text(0o100_644), "rw-r--r-- (644)");
        assert_eq!(mode_text(0o40_755), "rwxr-xr-x (755)");
        let passwd = "root:x:0:0:root:/root:/bin/bash\nme:x:1000:1000::/home/me:/bin/zsh\n";
        assert_eq!(find_name(passwd, 1000).as_deref(), Some("me"));
        assert_eq!(find_name(passwd, 5), None);
    }

    #[test]
    fn sizes_say_files_and_folders() {
        let facts = size_facts(2048, 1, 3, 0);
        assert_eq!(facts[0], ("Size", "2 KB (2,048 bytes)".to_owned()));
        assert_eq!(facts[1], ("Contains", "1 file, 3 folders".to_owned()));
        let facts = size_facts(0, 0, 0, 2);
        assert!(facts[1].1.ends_with("(2 could not be read)"));
    }

    #[test]
    fn a_folder_is_read_off_the_ui_thread() {
        let dir = std::env::temp_dir().join(format!("crowbar-props-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("a.txt"), b"12345").unwrap();
        let (send, found) = crossbeam_channel::unbounded();
        let stop = AtomicBool::new(false);
        read(std::slice::from_ref(&dir), &stop, &|f| {
            let _ = send.send(f);
        });
        let all: Vec<Found> = found.try_iter().collect();
        assert!(
            matches!(&all[0], Found::Facts(f) if f.iter().any(|(k, v)| *k == "Type" && v == "Folder"))
        );
        assert!(matches!(
            all[1],
            Found::Size {
                bytes: 5,
                files: 1,
                dirs: 1,
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
