//! The preview pane's text: the first 64 KB of the focused file, read on a
//! thread of its own and turned into lines, so a `.rs`, `.md` or `.log`
//! shows what is in it. Never on the UI thread, never a cloud-only file
//! (reading one starts a download), and at most one read at a time per
//! network share: a share that hangs keeps one stuck thread, not one per
//! file looked at.

use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::Entry;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How much of a file is read: enough for a screenful many times over.
pub const LIMIT: usize = 64 * 1024;
/// Lines longer than this (minified files) are cut, with an ellipsis.
const LONG_LINE: usize = 1000;
/// Tab stops every this many columns.
const TAB: usize = 4;
/// Answers kept, so going back to a file just seen shows it at once.
const KEPT: usize = 8;

/// One version of one file: a new size or date reads it again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// What a file's first bytes turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Peek {
    /// Text, one string a line, tabs expanded. `cut`: the file goes on past
    /// [`LIMIT`].
    Text { lines: Vec<String>, cut: bool },
    /// Binary, empty or unreadable: the picture shows instead.
    NotText,
}

/// What the pane can show for a file now.
pub enum Look<'a> {
    Ready(&'a Peek),
    /// Being read (or waiting for its share) for this long.
    Reading(Duration),
}

/// Whether a file's name says what it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Known text: the text frame is drawn while it is read.
    Text,
    /// Known not text (pictures, media, archives, programs): never read.
    Binary,
    /// Anything else: read, and shown as text if it is.
    Unknown,
}

/// The kind of file `name` is, by its extension.
pub fn kind(name: &Path) -> Kind {
    let Some(ext) = name.extension().and_then(|e| e.to_str()) else {
        return Kind::Unknown;
    };
    let ext = ext.to_ascii_lowercase();
    const TEXT: &[&str] = &[
        "txt",
        "md",
        "markdown",
        "rst",
        "log",
        "csv",
        "tsv",
        "json",
        "jsonc",
        "json5",
        "toml",
        "yaml",
        "yml",
        "ini",
        "cfg",
        "conf",
        "config",
        "properties",
        "env",
        "xml",
        "html",
        "htm",
        "css",
        "scss",
        "sass",
        "less",
        "svg",
        "rs",
        "c",
        "h",
        "cc",
        "cpp",
        "cxx",
        "hpp",
        "hh",
        "cs",
        "java",
        "kt",
        "kts",
        "go",
        "py",
        "pyi",
        "rb",
        "php",
        "pl",
        "lua",
        "js",
        "mjs",
        "cjs",
        "jsx",
        "ts",
        "tsx",
        "vue",
        "svelte",
        "swift",
        "m",
        "mm",
        "zig",
        "nim",
        "dart",
        "scala",
        "hs",
        "ex",
        "exs",
        "erl",
        "clj",
        "sql",
        "sh",
        "bash",
        "zsh",
        "fish",
        "ps1",
        "psm1",
        "psd1",
        "bat",
        "cmd",
        "reg",
        "gradle",
        "cmake",
        "mk",
        "make",
        "dockerfile",
        "gitignore",
        "gitattributes",
        "editorconfig",
        "lock",
        "diff",
        "patch",
        "srt",
        "vtt",
        "tex",
        "bib",
        "nfo",
        "glsl",
        "hlsl",
        "wgsl",
        "vert",
        "frag",
        "proto",
        "graphql",
        "tf",
        "iss",
        "inf",
    ];
    const BINARY: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "webp", "ico", "heic", "heif", "avif",
        "jxl", "raw", "cr2", "nef", "arw", "dng", "psd", "mp4", "mkv", "mov", "avi", "wmv", "webm",
        "m4v", "mpg", "mpeg", "mp3", "wav", "flac", "ogg", "m4a", "aac", "wma", "opus", "zip",
        "7z", "rar", "gz", "tgz", "xz", "bz2", "zst", "tar", "cab", "iso", "img", "vhd", "vhdx",
        "exe", "dll", "sys", "msi", "msix", "appx", "lib", "obj", "o", "a", "so", "pdb", "rlib",
        "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "epub", "ttf",
        "otf", "woff", "woff2", "db", "sqlite", "bin", "dat", "pak", "blend", "fbx", "glb",
    ];
    if TEXT.contains(&ext.as_str()) {
        Kind::Text
    } else if BINARY.contains(&ext.as_str()) {
        Kind::Binary
    } else {
        Kind::Unknown
    }
}

/// Reads the first [`LIMIT`] bytes of `path`, and whether there is more.
/// Opened with every share mode, so a log being written still reads.
// On a "crowbar-text-read" thread, never the UI thread.
#[allow(clippy::disallowed_methods)]
fn read(path: &Path) -> std::io::Result<(Vec<u8>, bool)> {
    let file = crowbar_fs_engine::open_regular(path)?;
    let mut bytes = Vec::with_capacity(LIMIT + 1);
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    let cut = bytes.len() > LIMIT;
    bytes.truncate(LIMIT);
    Ok((bytes, cut))
}

/// Turns a file's first bytes into lines, or says it is not text. UTF-8
/// (with or without a BOM), UTF-16 (with a BOM, or mostly ASCII without
/// one) and, for bytes that are not UTF-8, Windows-1252.
pub fn decode(bytes: &[u8], cut: bool) -> Peek {
    let Some(text) = to_text(bytes) else {
        return Peek::NotText;
    };
    // Control characters other than layout ones mean binary.
    let (mut chars, mut controls) = (0usize, 0usize);
    for c in text.chars() {
        chars += 1;
        if c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0c' | '\x1b') {
            controls += 1;
        }
    }
    if chars == 0 || controls * 100 > chars {
        return Peek::NotText;
    }
    let mut lines: Vec<String> = text.split('\n').map(tidy).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    Peek::Text { lines, cut }
}

fn to_text(bytes: &[u8]) -> Option<String> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return Some(utf8(rest));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return Some(utf16(rest, u16::from_le_bytes));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return Some(utf16(rest, u16::from_be_bytes));
    }
    match utf16_without_bom(bytes) {
        Some(true) => return Some(utf16(bytes, u16::from_le_bytes)),
        Some(false) => return Some(utf16(bytes, u16::from_be_bytes)),
        None => {}
    }
    if bytes.contains(&0) {
        return None;
    }
    Some(utf8(bytes))
}

/// UTF-16 without a BOM, told by its zero bytes: mostly-ASCII text has a
/// zero in every other byte. `Some(true)` little-endian, `Some(false)` big.
fn utf16_without_bom(bytes: &[u8]) -> Option<bool> {
    let sample = &bytes[..bytes.len().min(4096) & !1];
    let pairs = sample.len() / 2;
    if pairs < 2 {
        return None;
    }
    let even = sample.iter().step_by(2).filter(|&&b| b == 0).count();
    let odd = sample
        .iter()
        .skip(1)
        .step_by(2)
        .filter(|&&b| b == 0)
        .count();
    if odd * 10 >= pairs * 4 && even * 20 < pairs {
        Some(true)
    } else if even * 10 >= pairs * 4 && odd * 20 < pairs {
        Some(false)
    } else {
        None
    }
}

/// UTF-8, or Windows-1252 if the bytes are not: a file with more broken
/// sequences than good non-ASCII characters was written in the old code
/// page. A character cut by [`LIMIT`] at the end is dropped.
fn utf8(bytes: &[u8]) -> String {
    let (mut good, mut broken) = (0usize, 0usize);
    let mut chunks = bytes.utf8_chunks().peekable();
    while let Some(chunk) = chunks.next() {
        good += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        // An incomplete sequence at the very end is the cut, not a fault.
        let tail = chunks.peek().is_none() && is_incomplete_tail(chunk.invalid());
        if !chunk.invalid().is_empty() && !tail {
            broken += 1;
        }
    }
    if broken > good {
        return bytes.iter().map(|&b| windows_1252(b)).collect();
    }
    let mut out = String::with_capacity(bytes.len());
    let mut chunks = bytes.utf8_chunks().peekable();
    while let Some(chunk) = chunks.next() {
        out.push_str(chunk.valid());
        let tail = chunks.peek().is_none() && is_incomplete_tail(chunk.invalid());
        if !chunk.invalid().is_empty() && !tail {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    out
}

/// Whether `invalid` is the start of a multi-byte character that ran out
/// of bytes, rather than bytes that are wrong.
fn is_incomplete_tail(invalid: &[u8]) -> bool {
    let Some(&lead) = invalid.first() else {
        return false;
    };
    let needed = match lead {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return false,
    };
    invalid.len() < needed && invalid[1..].iter().all(|&b| b & 0xC0 == 0x80)
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let mut units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&p| unit(p)).collect();
    // A surrogate pair cut in half by the limit.
    if units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
        units.pop();
    }
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// A byte in Windows-1252: Latin-1, but 0x80–0x9F hold quotes, dashes and
/// the euro sign.
fn windows_1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9F => HIGH[usize::from(b - 0x80)],
        _ => char::from(b),
    }
}

/// One line as drawn: no `\r`, tabs to the next stop, other control
/// characters as spaces, cut with an ellipsis past [`LONG_LINE`].
fn tidy(line: &str) -> String {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let mut out = String::with_capacity(line.len());
    let mut column = 0usize;
    for c in line.chars() {
        if column >= LONG_LINE {
            out.push('…');
            break;
        }
        match c {
            '\t' => {
                let next = (column / TAB + 1) * TAB;
                out.extend(std::iter::repeat_n(' ', next - column));
                column = next;
            }
            c if c.is_control() => {
                out.push(' ');
                column += 1;
            }
            c => {
                out.push(c);
                column += 1;
            }
        }
    }
    out
}

/// Reads the preview's text off the UI thread and keeps the last few
/// answers. Asked every frame for the file shown; starts a read when it has
/// neither the answer nor a read on the way.
pub struct TextPreview {
    kept: Vec<(Key, Peek)>,
    reading: HashMap<Key, Instant>,
    /// Network roots with a read on the way, shared with the threads.
    busy: Arc<Mutex<HashSet<PathBuf>>>,
    /// When the wanted file started waiting for its busy share.
    waiting: Option<(Key, Instant)>,
    answers: Receiver<(Key, Peek)>,
    send: Sender<(Key, Peek)>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl TextPreview {
    /// `notify` runs after each answer, from the reading thread.
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        let (send, answers) = crossbeam_channel::unbounded();
        Self {
            kept: Vec::new(),
            reading: HashMap::new(),
            busy: Arc::default(),
            waiting: None,
            answers,
            send,
            notify: Arc::new(notify),
        }
    }

    /// What to show for `entry` in `folder`, or `None` for a file that is
    /// never read: a folder, a cloud-only file, or a known binary type.
    pub fn look(&mut self, folder: &Path, entry: &Entry) -> Option<Look<'_>> {
        if entry.is_dir || entry.cloud || kind(Path::new(&entry.name)) == Kind::Binary {
            return None;
        }
        let key = Key {
            path: folder.join(&entry.name),
            size: entry.size,
            modified: entry.modified,
        };
        Some(self.get(key, Instant::now()))
    }

    fn get(&mut self, key: Key, now: Instant) -> Look<'_> {
        while let Ok((k, peek)) = self.answers.try_recv() {
            self.reading.remove(&k);
            self.kept.retain(|(old, _)| *old != k);
            self.kept.push((k, peek));
            if self.kept.len() > KEPT {
                self.kept.remove(0);
            }
        }
        if let Some(i) = self.kept.iter().position(|(k, _)| *k == key) {
            self.waiting = None;
            return Look::Ready(&self.kept[i].1);
        }
        if let Some(&since) = self.reading.get(&key) {
            return Look::Reading(now.saturating_duration_since(since));
        }
        let root = crowbar_thumbs::root_of(&key.path);
        let remote = crowbar_thumbs::is_remote_root(&root);
        if remote && lock(&self.busy).contains(&root) {
            let since = match &self.waiting {
                Some((k, since)) if *k == key => *since,
                _ => {
                    self.waiting = Some((key, now));
                    now
                }
            };
            return Look::Reading(now.saturating_duration_since(since));
        }
        self.waiting = None;
        if remote {
            lock(&self.busy).insert(root.clone());
        }
        self.reading.insert(key.clone(), now);
        let (send, notify, busy) = (self.send.clone(), self.notify.clone(), self.busy.clone());
        let job = key.clone();
        let started = std::thread::Builder::new()
            .name("crowbar-text-read".into())
            .spawn(move || {
                let peek = match read(&job.path) {
                    Ok((bytes, cut)) => decode(&bytes, cut),
                    Err(_) => Peek::NotText,
                };
                if remote {
                    lock(&busy).remove(&root);
                }
                // The window may be gone; nothing to tell then.
                let _ = send.send((job, peek));
                notify();
            });
        if started.is_err() {
            self.reading.remove(&key);
            self.kept.push((key.clone(), Peek::NotText));
            let last = self.kept.len() - 1;
            return Look::Ready(&self.kept[last].1);
        }
        Look::Reading(Duration::ZERO)
    }
}

/// The set, even if a reading thread panicked while holding it.
fn lock(busy: &Mutex<HashSet<PathBuf>>) -> std::sync::MutexGuard<'_, HashSet<PathBuf>> {
    busy.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(peek: &Peek) -> Vec<&str> {
        match peek {
            Peek::Text { lines, .. } => lines.iter().map(String::as_str).collect(),
            Peek::NotText => panic!("not text"),
        }
    }

    #[test]
    fn utf8_text_splits_into_lines() {
        let peek = decode(b"fn main() {\r\n\tprintln!();\r\n}\r\n", false);
        assert_eq!(lines(&peek), ["fn main() {", "    println!();", "}"]);
    }

    #[test]
    fn tabs_go_to_the_next_stop() {
        assert_eq!(tidy("ab\tc"), "ab  c");
        assert_eq!(tidy("abcd\te"), "abcd    e");
    }

    #[test]
    fn long_lines_are_cut() {
        let long = "x".repeat(5000);
        let line = tidy(&long);
        assert_eq!(line.chars().count(), LONG_LINE + 1);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn a_bom_is_dropped() {
        let peek = decode(b"\xEF\xBB\xBFhello", false);
        assert_eq!(lines(&peek), ["hello"]);
    }

    #[test]
    fn utf16_with_and_without_bom() {
        let le: Vec<u8> = "héllo\nwörld"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let with_bom = [&[0xFF, 0xFE][..], &le].concat();
        assert_eq!(lines(&decode(&with_bom, false)), ["héllo", "wörld"]);
        assert_eq!(lines(&decode(&le, false)), ["héllo", "wörld"]);
        let be: Vec<u8> = "hello there"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert_eq!(lines(&decode(&be, false)), ["hello there"]);
    }

    #[test]
    fn old_code_page_text_reads_as_windows_1252() {
        // "café – €5" in Windows-1252.
        let peek = decode(b"caf\xE9 \x96 \x805", false);
        assert_eq!(lines(&peek), ["café – €5"]);
    }

    #[test]
    fn a_character_cut_at_the_limit_is_dropped() {
        // "é" is C3 A9: the cut left only C3.
        let peek = decode(b"caf\xC3\xA9 caf\xC3", true);
        assert_eq!(
            peek,
            Peek::Text {
                lines: vec!["café caf".into()],
                cut: true
            }
        );
    }

    #[test]
    fn one_bad_byte_in_utf8_stays_utf8() {
        let peek = decode("naïve ünïcödé \u{2014} ".as_bytes(), false);
        assert_eq!(lines(&peek), ["naïve ünïcödé \u{2014} "]);
        let mut bytes = "naïve ünïcödé".as_bytes().to_vec();
        bytes.push(0xFF);
        bytes.extend_from_slice(b" end");
        assert_eq!(lines(&decode(&bytes, false)), ["naïve ünïcödé\u{FFFD} end"]);
    }

    #[test]
    fn binary_is_not_text() {
        assert_eq!(
            decode(b"MZ\x90\x00\x03\x00\x00\x00\x04", false),
            Peek::NotText
        );
        let controls: Vec<u8> = (1u8..32).cycle().take(400).collect();
        assert_eq!(decode(&controls, false), Peek::NotText);
        assert_eq!(decode(b"", false), Peek::NotText);
    }

    #[test]
    fn kinds_come_from_the_extension() {
        assert_eq!(kind(Path::new("main.RS")), Kind::Text);
        assert_eq!(kind(Path::new("photo.jpg")), Kind::Binary);
        assert_eq!(kind(Path::new("Makefile")), Kind::Unknown);
        assert_eq!(kind(Path::new("notes.weird")), Kind::Unknown);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // Test setup and cleanup.
    fn read_stops_at_the_limit() {
        let dir = std::env::temp_dir().join(format!("crowbar-text-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("small.txt");
        let big = dir.join("big.txt");
        std::fs::write(&small, "hi\n").unwrap();
        std::fs::write(&big, vec![b'a'; LIMIT + 10]).unwrap();
        assert_eq!(read(&small).unwrap(), (b"hi\n".to_vec(), false));
        let (bytes, cut) = read(&big).unwrap();
        assert_eq!((bytes.len(), cut), (LIMIT, true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A named pipe is not waited for: it is no text.
    #[cfg(target_os = "linux")]
    #[test]
    #[allow(clippy::disallowed_methods)] // Test setup and cleanup.
    fn a_pipe_is_not_read() {
        let dir = std::env::temp_dir().join(format!("crowbar-text-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pipe = dir.join("log.txt");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (done, got) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = done.send(read(&pipe).is_err());
        });
        assert_eq!(got.recv_timeout(Duration::from_secs(10)), Ok(true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // Test setup and cleanup.
    fn a_read_runs_off_thread_and_is_kept() {
        let dir = std::env::temp_dir().join(format!("crowbar-text-bg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        let (tell, told) = crossbeam_channel::unbounded();
        let mut preview = TextPreview::new(move || {
            let _ = tell.send(());
        });
        let entry = Entry {
            name: "a.txt".into(),
            is_dir: false,
            size: 8,
            modified: None,
            hidden: false,
            link: false,
            cloud: false,
            shown: None,
        };
        assert!(matches!(preview.look(&dir, &entry), Some(Look::Reading(_))));
        told.recv_timeout(Duration::from_secs(5)).unwrap();
        match preview.look(&dir, &entry) {
            Some(Look::Ready(peek)) => assert_eq!(lines(peek), ["one", "two"]),
            _ => panic!("not ready"),
        }
        // Cloud-only files and folders are never read.
        let cloud = Entry {
            cloud: true,
            ..entry.clone()
        };
        assert!(preview.look(&dir, &cloud).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
