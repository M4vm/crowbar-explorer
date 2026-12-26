//! Thumbnails off Windows: the desktop's shared thumbnail cache, then
//! pictures decoded in plain Rust.
//!
//! The shared cache is the freedesktop.org Thumbnail Managing Standard:
//! `$XDG_CACHE_HOME/thumbnails/{normal,large,x-large,xx-large}/<md5 of the
//! file's URI>.png` (128, 256, 512 and 1024 px), written by GNOME Files,
//! Dolphin, Thunar and others. A PNG there is used only while its
//! `Thumb::MTime` (and `Thumb::Size`, when given) match the file, so a
//! changed file never shows its old picture.
//!
//! Videos, PDFs and documents without one there are made on Linux by other
//! programs ([`crate::programs`]) and written back too. A file that failed
//! is remembered under `fail/`, as the standard asks, and not tried again
//! until it changes. None are made as root, nor for files on network shares
//! and FUSE mounts.
//!
//! Pictures (JPEG, PNG, GIF, WebP, BMP, TIFF, ICO) are decoded with the
//! `image` crate, scaled, turned upright (EXIF), and the 256 px ones are
//! written back to the shared cache (`large`) for the other programs.

#[cfg(target_os = "linux")]
use crate::programs::{Fail, Programs, Tool};
use crate::{thumb_size, Decoder, Error, Image};
use crowbar_fs_engine::open_regular;
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// The shared cache's folders and their longest side, smallest first.
const FOLDERS: [(&str, u32); 4] = [
    ("normal", 128),
    ("large", 256),
    ("x-large", 512),
    ("xx-large", 1024),
];

/// Extensions decoded here (lower case).
const PICTURES: [&str; 14] = [
    "jpg", "jpeg", "jpe", "jfif", "png", "apng", "gif", "webp", "bmp", "dib", "tif", "tiff", "ico",
    "cur",
];

/// Shared cache PNGs larger than this are not read (a 1024 px RGBA PNG is
/// at most about 4 MB).
const MAX_SHARED: u64 = 8 << 20;
/// Nor are longer sides than this decoded.
const MAX_SHARED_SIDE: u32 = 4096;

/// Pictures that take more memory than this decoded are refused: a file of a
/// few megabytes can hold gigabytes. A 200 megapixel photo (600 MB) fits.
const MAX_DECODED: u64 = 600 << 20;

/// The decoder used off Windows.
pub struct Freedesktop {
    /// `…/thumbnails`; `None` when there is no home to find it in.
    shared: Option<PathBuf>,
    /// Whether pictures decoded here are written to the shared cache.
    write: bool,
    /// The programs that make other files' thumbnails; found when first
    /// needed. `None` as root: a root window starts no programs.
    #[cfg(target_os = "linux")]
    programs: std::sync::OnceLock<Option<Programs>>,
}

impl Freedesktop {
    /// The user's shared cache, written to.
    pub fn new() -> Self {
        Self {
            shared: shared_dir(),
            write: true,
            #[cfg(target_os = "linux")]
            programs: Default::default(),
        }
    }

    /// A decoder with its shared cache at `shared`, and no programs (tests).
    #[cfg(test)]
    fn at(shared: Option<PathBuf>, write: bool) -> Self {
        Self {
            shared,
            write,
            #[cfg(target_os = "linux")]
            programs: std::sync::OnceLock::from(None),
        }
    }

    #[cfg(target_os = "linux")]
    fn programs(&self) -> Option<&Programs> {
        self.programs
            .get_or_init(|| (!crowbar_fs_engine::is_root()).then(Programs::load))
            .as_ref()
    }

    /// The program to make `path`'s thumbnail with, or why there is none.
    #[cfg(target_os = "linux")]
    fn tool_for(&self, path: &Path) -> Result<Tool, Error> {
        let tool = self
            .programs()
            .and_then(|p| p.tool_for(path))
            .ok_or(Error::Unsupported)?;
        let fail = |e: io::Error| Error::Unreadable(e.to_string());
        // Links resolved: what counts is where the file really is.
        let real = fs::canonicalize(path).map_err(fail)?;
        if !fs::metadata(&real).map_err(fail)?.is_file() {
            return Err(Error::Unsupported);
        }
        // The standard: never thumbnail the thumbnails.
        if self.shared.as_ref().is_some_and(|s| real.starts_with(s)) {
            return Err(Error::Unsupported);
        }
        if !is_local(&real) {
            return Err(Error::Skipped("the file is not on a local disk"));
        }
        if self.has_failed(path, &tool) {
            return Err(Error::Decode("it could not be made before".into()));
        }
        Ok(tool)
    }

    /// The file that says `path` has no thumbnail, and `path`'s URI.
    #[cfg(target_os = "linux")]
    fn fail_file(&self, path: &Path) -> Option<(PathBuf, String, String)> {
        let folder = self
            .shared
            .as_ref()?
            .join("fail")
            .join(concat!("crowbar-explorer-", env!("CARGO_PKG_VERSION")));
        let uri = file_uri(path)?;
        let name = format!("{:x}.png", md5::compute(uri.as_bytes()));
        Some((folder, name, uri))
    }

    /// Whether `tool` failed on `path` as it is now.
    #[cfg(target_os = "linux")]
    fn has_failed(&self, path: &Path, tool: &Tool) -> bool {
        let known = || {
            let (folder, name, uri) = self.fail_file(path)?;
            let keys = texts(&fs::read(folder.join(name)).ok()?);
            let same_tool = (FAILED_TOOL.to_owned(), tool.id());
            Some(is_current(&keys, &uri, &Stat::of(path)?) && keys.contains(&same_tool))
        };
        known().unwrap_or(false)
    }

    /// Remembers that `tool` failed on `path`.
    #[cfg(target_os = "linux")]
    fn remember_failure(&self, path: &Path, tool: &Tool, stat: &Stat) {
        let Some((folder, name, uri)) = self.fail_file(path).filter(|_| self.write) else {
            return;
        };
        let id = tool.id();
        let blank = image::RgbaImage::new(1, 1);
        let _ = write_shared(&folder, &name, &uri, stat, &blank, Some((FAILED_TOOL, &id)));
    }

    /// Makes `path`'s thumbnail with a program, for `edge`.
    #[cfg(target_os = "linux")]
    fn make(&self, path: &Path, edge: u32, cancelled: &dyn Fn() -> bool) -> Result<Image, Error> {
        let tool = self.tool_for(path)?;
        let programs = self.programs().ok_or(Error::Unsupported)?;
        let gone = || Error::Unreadable("the file is gone".into());
        let stat = Stat::of(path).ok_or_else(gone)?;
        // A file that cannot be opened is not a failure to remember.
        open_regular(path).map_err(|e| Error::Unreadable(e.to_string()))?;
        wait_until_settled(path, cancelled);
        if Stat::of(path) != Some(stat) {
            // Still being written: its next size is a new request.
            return Err(Error::Skipped("the file is being written"));
        }
        // At least 256 px: one run then serves every icon size.
        let (folder, side) = FOLDERS
            .into_iter()
            .find(|(_, side)| *side >= edge.max(256))
            .unwrap_or(FOLDERS[FOLDERS.len() - 1]);
        let made = programs.make(&tool, path, side, cancelled);
        let changed = Stat::of(path) != Some(stat);
        let mut straight = match made {
            Ok(image) => image,
            Err(Fail::Cancelled) => return Err(Error::Skipped("no longer wanted")),
            Err(_) if changed => return Err(Error::Skipped("the file is being written")),
            Err(Fail::Run(e)) => {
                eprintln!("thumbnails: {}: {e}", tool.id());
                return Err(Error::Skipped("the program could not be run"));
            }
            Err(e @ (Fail::Made(_) | Fail::TimedOut)) => {
                self.remember_failure(path, &tool, &stat);
                return Err(match e {
                    Fail::TimedOut => Error::TimedOut,
                    e => Error::Decode(e.to_string()),
                });
            }
        };
        let (w, h) = thumb_size(straight.width(), straight.height(), side);
        if (w, h) != straight.dimensions() {
            premultiply(&mut straight);
            straight = image::imageops::thumbnail(&straight, w, h);
            unpremultiply(&mut straight);
        }
        self.share(path, folder, &straight, &stat);
        let (w, h) = thumb_size(w, h, edge);
        Ok(premultiply_scale(straight, w, h))
    }

    /// The shared cache's thumbnail of `path` for `edge`, if there is a
    /// current one. Only sizes at least `edge` are taken, unless `any_size`
    /// (for files with no other source, a smaller picture beats none).
    fn shared_thumb(&self, path: &Path, edge: u32, any_size: bool) -> Option<Image> {
        let shared = self.shared.as_ref()?;
        let stat = Stat::of(path)?;
        let uri = file_uri(path)?;
        let name = format!("{:x}.png", md5::compute(uri.as_bytes()));
        let order = FOLDERS
            .iter()
            .filter(|(_, side)| *side >= edge)
            .chain(FOLDERS.iter().rev().filter(|(_, side)| *side < edge));
        for (folder, side) in order {
            if *side < edge && !any_size {
                break;
            }
            let file = shared.join(folder).join(&name);
            if let Some(image) = read_shared(&file, &uri, &stat) {
                let (w, h) = thumb_size(image.width(), image.height(), edge);
                return Some(premultiply_scale(image, w, h));
            }
        }
        None
    }

    /// Writes `straight` (RGBA, not premultiplied) to the shared cache's
    /// `folder`, as the thumbnail of `path` as it was at `stat`, read before
    /// the file was; not if it has changed since. Failures are ignored: it is
    /// a courtesy.
    fn share(&self, path: &Path, folder: &str, straight: &image::RgbaImage, stat: &Stat) {
        let Some(shared) = self.shared.as_ref().filter(|_| self.write) else {
            return;
        };
        // The standard: never thumbnail the thumbnails.
        if path.starts_with(shared) {
            return;
        }
        if Stat::of(path) != Some(*stat) {
            return;
        }
        let Some(uri) = file_uri(path) else {
            return;
        };
        let folder = shared.join(folder);
        let name = format!("{:x}.png", md5::compute(uri.as_bytes()));
        let _ = write_shared(&folder, &name, &uri, stat, straight, None);
    }
}

/// In a failure's PNG: the program that failed ([`Tool::id`]).
#[cfg(target_os = "linux")]
const FAILED_TOOL: &str = "X-Crowbar::Program";

/// A file changed this recently may still be being written.
#[cfg(target_os = "linux")]
const SETTLED: std::time::Duration = std::time::Duration::from_secs(2);

/// Waits until `path` was last changed [`SETTLED`] ago (so at most that
/// long), or `cancelled` turns true.
#[cfg(target_os = "linux")]
fn wait_until_settled(path: &Path, cancelled: &dyn Fn() -> bool) {
    let changed = fs::metadata(path).and_then(|m| m.modified());
    // A time in the future says nothing.
    let age = changed.ok().and_then(|t| t.elapsed().ok());
    let Some(rest) = age.and_then(|age| SETTLED.checked_sub(age)) else {
        return;
    };
    let until = std::time::Instant::now() + rest;
    while std::time::Instant::now() < until && !cancelled() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Whether `path` (links resolved) is on a disk of this computer. Tests may
/// run on a container's overlay, which is not one.
#[cfg(target_os = "linux")]
fn is_local(path: &Path) -> bool {
    cfg!(test) || crowbar_fs_engine::Mounts::read().is_local(path)
}

impl Default for Freedesktop {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder for Freedesktop {
    fn decode(&self, path: &Path, edge: u32) -> Result<Image, Error> {
        if !is_picture(path) {
            #[cfg(target_os = "linux")]
            let why = match self.shared_thumb(path, edge, false) {
                Some(image) => return Ok(image),
                None => match self.tool_for(path) {
                    Ok(_) => return Err(Error::NeedsProgram),
                    Err(why) => why,
                },
            };
            #[cfg(not(target_os = "linux"))]
            let why = Error::Unsupported;
            return self.shared_thumb(path, edge, true).ok_or(why);
        }
        if let Some(image) = self.shared_thumb(path, edge, false) {
            return Ok(image);
        }
        // Decoded at the shared cache's size (normal 128 px, large 256 px),
        // shared, then shrunk for `edge`: the details rows (32) and medium
        // icons (96) feed the desktop's 128 px thumbnails too.
        let share = FOLDERS
            .iter()
            .find(|(_, side)| *side >= edge && *side <= 256);
        let (decode_at, folder) = share.map_or((edge, None), |(f, side)| (*side, Some(*f)));
        let stat = Stat::of(path).filter(Stat::is_settled);
        let (image, straight) = decode_picture(path, decode_at)?;
        if let (Some(folder), Some(straight), Some(stat)) = (folder, straight, stat) {
            self.share(path, folder, &straight, &stat);
        }
        Ok(shrink(image, edge))
    }

    fn cached_only(&self, path: &Path, edge: u32) -> Result<Image, Error> {
        self.shared_thumb(path, edge, true).ok_or(Error::Cloud)
    }

    fn reads_whole(&self, path: &Path) -> bool {
        is_picture(path)
    }

    #[cfg(target_os = "linux")]
    fn program_threads(&self) -> usize {
        if crowbar_fs_engine::is_root() {
            0
        } else {
            crate::programs::MAX_PROGRAMS
        }
    }

    #[cfg(target_os = "linux")]
    fn run_program(
        &self,
        path: &Path,
        edge: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Image, Error> {
        // A smaller picture from the shared cache beats none.
        self.make(path, edge, cancelled)
            .or_else(|e| self.shared_thumb(path, edge, true).ok_or(e))
    }
}

/// Whether `path` has a picture extension decoded here.
pub fn is_picture(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| PICTURES.iter().any(|p| e.eq_ignore_ascii_case(p)))
}

/// `$XDG_CACHE_HOME/thumbnails`, or `~/.cache/thumbnails`.
fn shared_dir() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(cache.join("thumbnails"))
}

/// What the standard checks a thumbnail against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    /// Modified time, whole seconds since 1970, which is all the standard
    /// looks at...
    mtime: u64,
    /// ...and the rest of it.
    nanos: u32,
    size: u64,
}

impl Stat {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            mtime: modified.as_secs(),
            nanos: modified.subsec_nanos(),
            size: meta.len(),
        })
    }

    /// Whether a change from now on gets another [`Stat::mtime`]. Asked right
    /// after reading it.
    fn is_settled(&self) -> bool {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        now.is_ok_and(|now| now.as_secs() > self.mtime + 1)
    }
}

/// `file://` and the absolute path, escaped as GLib's `g_filename_to_uri`
/// does (the hash must match the other programs'): letters, digits and
/// ``!$&'()*+,-./:=@_~`` stay; every other byte becomes `%XX`, upper case.
pub fn file_uri(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    // Tests on Windows: the path as `/`-separated UTF-8.
    #[cfg(not(unix))]
    let bytes = path.to_str()?.replace('\\', "/").into_bytes();
    let mut uri = String::from("file://");
    for b in bytes {
        if b.is_ascii_alphanumeric() || b"!$&'()*+,-./:=@_~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    Some(uri)
}

/// The PNG at `file`, straight RGBA, if it is a current thumbnail of the
/// file with `uri` and `stat`.
fn read_shared(file: &Path, uri: &str, stat: &Stat) -> Option<image::RgbaImage> {
    let meta = fs::metadata(file).ok()?;
    if !meta.is_file() || meta.len() > MAX_SHARED {
        return None;
    }
    let bytes = fs::read(file).ok()?;
    if !is_current(&texts(&bytes), uri, stat) {
        return None;
    }
    let mut reader =
        image::ImageReader::with_format(io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SHARED_SIDE);
    limits.max_image_height = Some(MAX_SHARED_SIDE);
    reader.limits(limits);
    Some(reader.decode().ok()?.into_rgba8())
}

/// Whether a thumbnail's text chunks say it is of `uri` as it is now.
fn is_current(texts: &[(String, String)], uri: &str, stat: &Stat) -> bool {
    let get = |key: &str| {
        texts
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    if get("Thumb::URI") != Some(uri) {
        return false;
    }
    // Whole seconds; some writers add a fraction.
    let mtime = get("Thumb::MTime")
        .and_then(|v| v.split('.').next())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if mtime != Some(stat.mtime) {
        return false;
    }
    match get("Thumb::Size").map(|v| v.trim().parse::<u64>()) {
        None => true,
        Some(Ok(size)) => size == stat.size,
        Some(Err(_)) => false,
    }
}

/// The `tEXt` chunks of a PNG, and `iTXt` ones that are not compressed.
fn texts(png: &[u8]) -> Vec<(String, String)> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    let mut out = Vec::new();
    let Some(mut rest) = png.strip_prefix(SIGNATURE) else {
        return out;
    };
    while rest.len() >= 12 {
        let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        let kind = &rest[4..8];
        let Some(data) = rest.get(8..8 + len) else {
            break;
        };
        match kind {
            b"tEXt" => {
                if let Some(nul) = data.iter().position(|&b| b == 0) {
                    let latin1 = |s: &[u8]| s.iter().map(|&b| b as char).collect::<String>();
                    out.push((latin1(&data[..nul]), latin1(&data[nul + 1..])));
                }
            }
            b"iTXt" => {
                // keyword \0 compressed method \0 language \0 translated \0 text
                if let Some(nul) = data.iter().position(|&b| b == 0) {
                    let after = &data[nul + 1..];
                    if after.first() == Some(&0) {
                        let mut parts = after.get(2..).unwrap_or(&[]).splitn(3, |&b| b == 0);
                        let (_, _, text) = (parts.next(), parts.next(), parts.next());
                        if let (Ok(k), Some(Ok(t))) = (
                            std::str::from_utf8(&data[..nul]),
                            text.map(std::str::from_utf8),
                        ) {
                            out.push((k.to_owned(), t.to_owned()));
                        }
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }
        rest = rest.get(12 + len..).unwrap_or(&[]);
    }
    out
}

/// Writes the thumbnail as the standard asks: a PNG with `Thumb::URI`,
/// `Thumb::MTime` and `Thumb::Size`, private (0600, its folders 0700),
/// written to a temporary name and renamed, so readers never see half.
/// `extra` is one more key and its value.
fn write_shared(
    folder: &Path,
    name: &str,
    uri: &str,
    stat: &Stat,
    straight: &image::RgbaImage,
    extra: Option<(&str, &str)>,
) -> io::Result<()> {
    make_private_dirs(folder)?;
    // Each write its own temporary name: two workers may share the same
    // thumbnail at once (one picture shown at two sizes).
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    let temp = folder.join(format!(".{name}.crowbar-{}-{n}", std::process::id()));
    let result = (|| {
        let file = create_private(&temp)?;
        let mut out = io::BufWriter::new(file);
        let mut png = png::Encoder::new(&mut out, straight.width(), straight.height());
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.set_compression(png::Compression::Fast);
        let text = |e: png::EncodingError| io::Error::other(e.to_string());
        png.add_text_chunk("Thumb::URI".into(), uri.into())
            .map_err(text)?;
        png.add_text_chunk("Thumb::MTime".into(), stat.mtime.to_string())
            .map_err(text)?;
        png.add_text_chunk("Thumb::Size".into(), stat.size.to_string())
            .map_err(text)?;
        png.add_text_chunk("Software".into(), "Crowbar Explorer".into())
            .map_err(text)?;
        if let Some((key, value)) = extra {
            png.add_text_chunk(key.into(), value.into()).map_err(text)?;
        }
        let mut writer = png.write_header().map_err(text)?;
        writer.write_image_data(straight.as_raw()).map_err(text)?;
        writer.finish().map_err(text)?;
        out.flush()?;
        fs::rename(&temp, folder.join(name))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn make_private_dirs(folder: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(folder)
    }
}

fn create_private(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// A picture decoded and scaled for `edge`: the thumbnail (premultiplied)
/// and, when it was scaled from something larger, the same picture with
/// straight alpha for the shared cache.
/// Pictures over this many pixels take a turn...
const LARGE_PIXELS: u64 = 20_000_000;
/// ...and those that take this much memory decoded.
const LARGE_BYTES: u64 = 4 * LARGE_PIXELS;
/// How many large pictures are decoded at once.
const LARGE_AT_ONCE: usize = 2;

/// One of the `LARGE_AT_ONCE` turns to decode a large picture; given back
/// when dropped.
struct LargeTurn;

static LARGE_BUSY: Mutex<usize> = Mutex::new(0);
static LARGE_FREED: Condvar = Condvar::new();

impl LargeTurn {
    /// Waits for a turn.
    fn take() -> Self {
        let mut busy = LARGE_BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        while *busy >= LARGE_AT_ONCE {
            busy = LARGE_FREED
                .wait(busy)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *busy += 1;
        LargeTurn
    }
}

impl Drop for LargeTurn {
    fn drop(&mut self) {
        let mut busy = LARGE_BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        *busy -= 1;
        LARGE_FREED.notify_one();
    }
}

fn decode_picture(path: &Path, edge: u32) -> Result<(Image, Option<image::RgbaImage>), Error> {
    use image::ImageDecoder;
    let io = |e: io::Error| Error::Unreadable(e.to_string());
    let fail = |e: image::ImageError| match e {
        // Its end came too soon: damaged, however well it can be read.
        image::ImageError::IoError(e) if e.kind() != io::ErrorKind::UnexpectedEof => io(e),
        e => Error::Decode(e.to_string()),
    };
    let file = open_regular(path).map_err(io)?;
    let len = file.metadata().map_err(io)?.len();
    let mut reader = image::ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .map_err(io)?;
    // This decoder reads the whole file into memory first.
    if reader.format() == Some(image::ImageFormat::Jpeg) && len > MAX_DECODED {
        return Err(Error::Decode("the file is too large".into()));
    }
    // What a decoder needs besides the picture, where it can be limited.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODED);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(fail)?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return Err(Error::Decode(format!("empty picture ({w} x {h})")));
    }
    // Not by its pixels: one takes between 1 and 16 bytes.
    let pixels = w as u64 * h as u64;
    let mut bytes = decoder.total_bytes();
    if decoder.color_type().has_alpha() {
        // It is made RGBA below.
        bytes = bytes.max(pixels * 4);
    }
    if bytes > MAX_DECODED {
        return Err(Error::TooLarge(w, h));
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    // The whole picture is decoded before it is shrunk: a few large ones at
    // a time, so a folder of 45 MP photos never holds a picture per worker.
    let _turn = (pixels > LARGE_PIXELS || bytes > LARGE_BYTES).then(LargeTurn::take);
    let picture = image::DynamicImage::from_decoder(decoder).map_err(fail)?;
    let (tw, th) = thumb_size(w, h, edge);
    let scaled = (tw, th) != (w, h);
    let mut small = if !picture.color().has_alpha() {
        // Opaque: scale first, in the picture's own format (no alpha to
        // premultiply, and a third fewer bytes to average).
        if scaled {
            picture.thumbnail_exact(tw, th)
        } else {
            picture
        }
    } else {
        // Averaging must use premultiplied colour, or the colour of
        // invisible pixels bleeds into the edges.
        let mut rgba = picture.into_rgba8();
        premultiply(&mut rgba);
        let rgba = if scaled {
            image::imageops::thumbnail(&rgba, tw, th)
        } else {
            rgba
        };
        image::DynamicImage::ImageRgba8(rgba)
    };
    small.apply_orientation(orientation);
    let had_alpha = small.color().has_alpha();
    let rgba = small.into_rgba8();
    let straight = scaled.then(|| {
        let mut s = rgba.clone();
        if had_alpha {
            unpremultiply(&mut s);
        }
        s
    });
    let image = Image {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    };
    Ok((image, straight))
}

/// `image` (premultiplied) with its longest side at most `edge`.
fn shrink(image: Image, edge: u32) -> Image {
    let (w, h) = thumb_size(image.width, image.height, edge);
    if (w, h) == (image.width, image.height) {
        return image;
    }
    match image::RgbaImage::from_raw(image.width, image.height, image.rgba) {
        Some(full) => {
            let small = image::imageops::thumbnail(&full, w, h);
            Image {
                width: w,
                height: h,
                rgba: small.into_raw(),
            }
        }
        // Not reachable: an Image's buffer is width * height * 4.
        None => Image {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        },
    }
}

/// A shared-cache picture (straight alpha) as a thumbnail `w` x `h`.
fn premultiply_scale(mut straight: image::RgbaImage, w: u32, h: u32) -> Image {
    premultiply(&mut straight);
    let rgba = if (w, h) == straight.dimensions() {
        straight
    } else {
        image::imageops::thumbnail(&straight, w, h)
    };
    Image {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    }
}

fn premultiply(rgba: &mut image::RgbaImage) {
    for p in rgba.pixels_mut() {
        let a = p[3] as u32;
        if a != 255 {
            for c in &mut p.0[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
    }
}

fn unpremultiply(rgba: &mut image::RgbaImage) {
    for p in rgba.pixels_mut() {
        let a = p[3] as u32;
        if a != 255 && a != 0 {
            for c in &mut p.0[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-fdo-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Held by the tests that take a [`LargeTurn`]: one counts them all.
    static TURNS: Mutex<()> = Mutex::new(());

    #[test]
    fn no_more_than_two_large_pictures_decode_at_once() {
        let _alone = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
        use std::sync::atomic::AtomicUsize;
        static NOW: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        let workers: Vec<_> = (0..6)
            .map(|_| {
                std::thread::spawn(|| {
                    let _turn = LargeTurn::take();
                    let now = NOW.fetch_add(1, Ordering::SeqCst) + 1;
                    MOST.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    NOW.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        assert_eq!(MOST.load(Ordering::SeqCst), LARGE_AT_ONCE);
        assert_eq!(*LARGE_BUSY.lock().unwrap(), 0);
    }

    #[test]
    fn the_standards_own_example_hashes_the_same() {
        // From the Thumbnail Managing Standard.
        let uri = "file:///home/jens/photos/me.png";
        assert_eq!(
            format!("{:x}", md5::compute(uri.as_bytes())),
            "c6ee772d9e49320e97ec29a7eb5b1697"
        );
    }

    #[cfg(unix)]
    #[test]
    fn uris_are_escaped_as_glib_does() {
        assert_eq!(
            file_uri(Path::new("/home/a b/x#1%;é.jpg")).unwrap(),
            "file:///home/a%20b/x%231%25%3B%C3%A9.jpg"
        );
        assert_eq!(
            file_uri(Path::new("/k/!$&'()*+,-.:=@_~")).unwrap(),
            "file:///k/!$&'()*+,-.:=@_~"
        );
        assert_eq!(file_uri(Path::new("relative.png")), None);
    }

    #[test]
    fn only_a_current_thumbnail_counts() {
        let stat = Stat {
            mtime: 1700000000,
            nanos: 0,
            size: 42,
        };
        let t = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>()
        };
        let uri = "file:///a.jpg";
        assert!(is_current(
            &t(&[("Thumb::URI", uri), ("Thumb::MTime", "1700000000")]),
            uri,
            &stat
        ));
        assert!(is_current(
            &t(&[
                ("Thumb::URI", uri),
                ("Thumb::MTime", "1700000000.25"),
                ("Thumb::Size", "42")
            ]),
            uri,
            &stat
        ));
        assert!(!is_current(
            &t(&[("Thumb::URI", uri), ("Thumb::MTime", "1699999999")]),
            uri,
            &stat
        ));
        assert!(!is_current(
            &t(&[
                ("Thumb::URI", uri),
                ("Thumb::MTime", "1700000000"),
                ("Thumb::Size", "41")
            ]),
            uri,
            &stat
        ));
        assert!(!is_current(
            &t(&[
                ("Thumb::URI", "file:///b.jpg"),
                ("Thumb::MTime", "1700000000")
            ]),
            uri,
            &stat
        ));
        assert!(!is_current(&t(&[("Thumb::URI", uri)]), uri, &stat));
    }

    fn save_png(path: &Path, w: u32, h: u32, alpha: u8) {
        let image = image::RgbaImage::from_fn(w, h, |x, _| {
            image::Rgba([if x < w / 2 { 255 } else { 0 }, 0, 255, alpha])
        });
        image.save(path).unwrap();
    }

    #[test]
    fn pictures_are_scaled_premultiplied_and_shared() {
        let dir = scratch("decode");
        let shared = dir.join("thumbnails");
        let picture = dir.join("wide.png");
        save_png(&picture, 1000, 500, 128);
        age(&picture, 60);
        let fdo = Freedesktop::at(Some(shared.clone()), true);

        let image = fdo.decode(&picture, 256).unwrap();
        assert_eq!((image.width, image.height), (256, 128));
        // Premultiplied: red 255 at alpha 128 is about 128.
        assert!((image.rgba[0] as i32 - 128).abs() <= 1, "{}", image.rgba[0]);
        assert_eq!(image.rgba[3], 128);

        // Written to large/, with the keys, and read back as current.
        let uri = file_uri(&picture).unwrap();
        let name = format!("{:x}.png", md5::compute(uri.as_bytes()));
        let written = shared.join("large").join(&name);
        let keys = texts(&fs::read(&written).unwrap());
        for key in ["Thumb::URI", "Thumb::MTime", "Thumb::Size"] {
            assert!(keys.iter().any(|(k, _)| k == key), "{key} in {keys:?}");
        }
        let stat = Stat::of(&picture).unwrap();
        let back = read_shared(&written, &uri, &stat).unwrap();
        assert_eq!(back.dimensions(), (256, 128));
        // Straight alpha in the shared file.
        assert!(back.get_pixel(0, 0)[0] >= 250, "{:?}", back.get_pixel(0, 0));

        // Smaller sizes come from it; larger ones are not taken from it.
        let small = fdo.shared_thumb(&picture, 96, false).unwrap();
        assert_eq!((small.width, small.height), (96, 48));
        assert!(fdo.shared_thumb(&picture, 512, false).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_picture_that_changes_meanwhile_is_not_shared() {
        let dir = scratch("changes");
        let shared = dir.join("thumbnails");
        let picture = dir.join("photo.png");
        save_png(&picture, 1000, 500, 255);
        age(&picture, 60);
        let fdo = Freedesktop::at(Some(shared.clone()), true);
        let before = Stat::of(&picture).unwrap();
        let old = image::RgbaImage::new(256, 128);
        // Saved again while it is decoded, as large and in the same second.
        let open = File::options().append(true).open(&picture).unwrap();
        let time = |nanos| UNIX_EPOCH + std::time::Duration::new(before.mtime, nanos);
        open.set_modified(time((before.nanos + 100) % 1_000_000_000))
            .unwrap();
        fdo.share(&picture, "large", &old, &before);
        assert!(!shared.exists());
        fdo.share(&picture, "large", &old, &Stat::of(&picture).unwrap());
        assert!(shared.join("large").exists());

        // Changed just now, it may be again before the second is over.
        fs::remove_dir_all(&shared).unwrap();
        let soon = SystemTime::now() + std::time::Duration::from_secs(60);
        open.set_modified(soon).unwrap();
        assert!(fdo.decode(&picture, 96).is_ok());
        assert!(!shared.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn small_icons_share_the_desktops_128_px_size() {
        let dir = scratch("normal");
        let shared = dir.join("thumbnails");
        let picture = dir.join("photo.png");
        save_png(&picture, 1000, 500, 255);
        age(&picture, 60);
        let fdo = Freedesktop::at(Some(shared.clone()), true);
        let image = fdo.decode(&picture, 96).unwrap();
        assert_eq!((image.width, image.height), (96, 48));
        let name = format!(
            "{:x}.png",
            md5::compute(file_uri(&picture).unwrap().as_bytes())
        );
        let written = image::open(shared.join("normal").join(&name)).unwrap();
        assert_eq!((written.width(), written.height()), (128, 64));
        assert!(!shared.join("large").exists());
        // Details rows read it back.
        let row = fdo.shared_thumb(&picture, 32, false).unwrap();
        assert_eq!((row.width, row.height), (32, 16));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn exif_orientation_turns_pictures_upright() {
        use image::ImageEncoder;
        let dir = scratch("exif");
        let picture = dir.join("turned.jpg");
        // EXIF (big-endian TIFF): one entry, Orientation (0x0112) = 6, a
        // quarter turn clockwise.
        let exif = [
            b'M', b'M', 0, 42, 0, 0, 0, 8, 0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0,
            0,
        ];
        let pixels = image::RgbImage::from_pixel(400, 200, image::Rgb([20, 40, 200]));
        let mut file = File::create(&picture).unwrap();
        let mut jpeg = image::codecs::jpeg::JpegEncoder::new(&mut file);
        jpeg.set_exif_metadata(exif.to_vec()).unwrap();
        jpeg.write_image(pixels.as_raw(), 400, 200, image::ExtendedColorType::Rgb8)
            .unwrap();
        drop(file);
        let image = Freedesktop::at(None, false).decode(&picture, 96).unwrap();
        assert_eq!((image.width, image.height), (48, 96), "stood upright");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn small_and_opaque_pictures_keep_their_size_and_are_not_shared() {
        let dir = scratch("small");
        let shared = dir.join("thumbnails");
        let picture = dir.join("small.png");
        save_png(&picture, 40, 20, 255);
        let fdo = Freedesktop::at(Some(shared.clone()), true);
        let image = fdo.decode(&picture, 256).unwrap();
        assert_eq!((image.width, image.height), (40, 20));
        assert_eq!(&image.rgba[..4], &[255, 0, 255, 255]);
        assert!(!shared.exists(), "nothing worth sharing");
        assert_eq!(fdo.decode(&picture, 32).map(|i| i.width), Ok(32));
        let _ = fs::remove_dir_all(dir);
    }

    /// Named pipes with the names of pictures and videos: no worker waits
    /// for somebody to write to them.
    #[cfg(target_os = "linux")]
    #[test]
    fn pipes_are_not_waited_for() {
        let dir = scratch("pipes");
        let (photo, video) = (dir.join("photo.jpg"), dir.join("clip.ts"));
        let made = std::process::Command::new("mkfifo")
            .args([&photo, &video])
            .status();
        assert!(made.unwrap().success());
        let mut fdo = Freedesktop::at(None, false);
        // Knows `.ts` as a video type: its first bytes are looked at.
        fs::create_dir_all(dir.join("mime")).unwrap();
        fs::write(dir.join("mime/globs2"), "50:video/mp2t:*.ts\n").unwrap();
        let programs = Programs::bare(std::slice::from_ref(&dir), crate::programs::TIMEOUT);
        fdo.programs = std::sync::OnceLock::from(Some(programs));

        let (done, got) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let made = [&photo, &video].map(|p| fdo.decode(p, 96).is_err());
            let _ = done.send((made, crate::picture_size(&photo)));
        });
        assert_eq!(
            got.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(([true, true], None))
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// The start of a PNG that says it is `w` x `h`: no pixels in it.
    fn png_header(w: u32, h: u32, color: png::ColorType, depth: png::BitDepth) -> Vec<u8> {
        let mut file = Vec::new();
        let mut png = png::Encoder::new(&mut file, w, h);
        png.set_color(color);
        png.set_depth(depth);
        let mut writer = png.write_header().unwrap();
        writer.write_chunk(png::chunk::IDAT, &[]).unwrap();
        drop(writer);
        file
    }

    /// What a picture takes in memory counts, not how many pixels it has.
    #[test]
    fn pictures_too_large_for_memory_are_refused() {
        let _alone = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
        use png::{BitDepth, ColorType};
        let dir = scratch("huge");
        let file = dir.join("a.png");
        let decode = |w, h, color, depth| {
            fs::write(&file, png_header(w, h, color, depth)).unwrap();
            decode_picture(&file, 128).map(|_| ())
        };
        // 144 MP: 1.1 GB with 8 bytes each, 576 MB as RGBA.
        let deep = decode(12_000, 12_000, ColorType::Rgba, BitDepth::Sixteen);
        assert_eq!(deep, Err(Error::TooLarge(12_000, 12_000)));
        // 2 bytes each, but made RGBA to be shrunk.
        let grey = decode(20_000, 10_000, ColorType::GrayscaleAlpha, BitDepth::Eight);
        assert_eq!(grey, Err(Error::TooLarge(20_000, 10_000)));
        // Refused only for want of its pixels.
        let small = decode(300, 200, ColorType::Rgba, BitDepth::Sixteen);
        assert!(matches!(small, Err(Error::Decode(_))), "{small:?}");
        // So is a 200 MP photo: it would fit.
        let photo = decode(16_320, 12_240, ColorType::Rgb, BitDepth::Eight);
        assert!(matches!(photo, Err(Error::Decode(_))), "{photo:?}");

        // A JPEG would be read whole. This one takes no room on the disk.
        let long = dir.join("long.jpg");
        fs::write(&long, b"\xff\xd8\xff\xe0").unwrap();
        let sparse = fs::OpenOptions::new().write(true).open(&long).unwrap();
        sparse.set_len(MAX_DECODED + 1).unwrap();
        assert_eq!(
            decode_picture(&long, 128).map(|_| ()),
            Err(Error::Decode("the file is too large".into()))
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn other_files_use_the_shared_cache_or_nothing() {
        let dir = scratch("other");
        let shared = dir.join("thumbnails");
        let video = dir.join("clip.mp4");
        fs::write(&video, b"not really a video").unwrap();
        let fdo = Freedesktop::at(Some(shared.clone()), false);
        assert_eq!(fdo.decode(&video, 96), Err(Error::Unsupported));

        // Another program's 128 px thumbnail (normal/).
        let stat = Stat::of(&video).unwrap();
        let uri = file_uri(&video).unwrap();
        let name = format!("{:x}.png", md5::compute(uri.as_bytes()));
        let frame = image::RgbaImage::from_pixel(128, 72, image::Rgba([10, 20, 30, 255]));
        write_shared(&shared.join("normal"), &name, &uri, &stat, &frame, None).unwrap();

        let small = fdo.decode(&video, 96).unwrap();
        assert_eq!((small.width, small.height), (96, 54));
        // Larger than any thumbnail there: the 128 px one, not scaled up.
        let large = fdo.decode(&video, 256).unwrap();
        assert_eq!((large.width, large.height), (128, 72));
        assert_eq!(fdo.cached_only(&video, 96).map(|i| i.width), Ok(96));

        // Stale once the file changes.
        fs::write(&video, b"a longer, different video file").unwrap();
        assert_eq!(fdo.decode(&video, 96), Err(Error::Unsupported));
        let _ = fs::remove_dir_all(dir);
    }

    /// Decode time for the pictures in `$CROWBAR_PICTURES`, 256 px, no
    /// shared cache: `cargo test -p crowbar-thumbs --release -- --ignored
    /// decode_speed --nocapture`.
    #[test]
    #[ignore]
    fn decode_speed() {
        let Some(dir) = std::env::var_os("CROWBAR_PICTURES") else {
            return;
        };
        let fdo = Freedesktop::at(None, false);
        let mut times = Vec::new();
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if !is_picture(&path) {
                continue;
            }
            let _ = fs::read(&path); // warm the file cache: decode only
            let start = std::time::Instant::now();
            let image = fdo.decode(&path, 256).unwrap();
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            let header = image::image_dimensions(&path).unwrap();
            println!(
                "{ms:7.1} ms  {:>5}x{:<5} -> {}x{}  {}",
                header.0,
                header.1,
                image.width,
                image.height,
                path.display()
            );
            times.push(ms);
        }
        times.sort_by(f64::total_cmp);
        println!("median {:.1} ms of {}", times[times.len() / 2], times.len());
    }

    #[test]
    fn broken_pictures_are_errors_not_panics() {
        let dir = scratch("broken");
        let picture = dir.join("broken.jpg");
        fs::write(&picture, b"\xff\xd8\xff\xe0 not a real jpeg").unwrap();
        let fdo = Freedesktop::at(None, false);
        assert!(matches!(fdo.decode(&picture, 96), Err(Error::Decode(_))));
        assert!(texts(b"garbage").is_empty());
        assert!(texts(b"\x89PNG\r\n\x1a\n\x00\x00\xff\xfftEXt").is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(unix)]
    fn a_file_that_cannot_be_read_says_so() {
        let dir = scratch("unreadable");
        let fdo = Freedesktop::at(None, false);
        let answer = |path: &Path| fdo.decode(path, 96);
        let unreadable = |path: &Path| matches!(answer(path), Err(Error::Unreadable(_)));
        assert!(unreadable(&dir.join("gone.jpg")));
        // A folder in place of a picture: opened, but not read.
        fs::create_dir(dir.join("folder.png")).unwrap();
        assert!(unreadable(&dir.join("folder.png")));
        // Cut short: that is about the picture.
        save_png(&dir.join("p.png"), 300, 300, 255);
        let whole = fs::read(dir.join("p.png")).unwrap();
        fs::write(dir.join("p.png"), &whole[..whole.len() / 2]).unwrap();
        let cut = answer(&dir.join("p.png"));
        assert!(matches!(cut, Err(Error::Decode(_))), "{cut:?}");
        let _ = fs::remove_dir_all(dir);
    }

    /// A decoder whose only program is a script that notes each run in
    /// `runs`, then does `script` (`$1` input, `$2` output), and a file for it.
    #[cfg(target_os = "linux")]
    fn with_program(dir: &Path, script: &str) -> (Freedesktop, PathBuf) {
        let data = dir.join("data");
        fs::create_dir_all(data.join("mime")).unwrap();
        fs::create_dir_all(data.join("thumbnailers")).unwrap();
        fs::write(data.join("mime/globs2"), "50:application/x-fake:*.fake\n").unwrap();
        let program = dir.join("fake-thumbnailer");
        let runs = dir.join("runs").display().to_string();
        crate::programs::write_script(&program, &format!("#!/bin/sh\necho >> {runs}\n{script}\n"));
        fs::write(
            data.join("thumbnailers/fake.thumbnailer"),
            format!(
                "[Thumbnailer Entry]\nExec={} %i %o\nMimeType=application/x-fake;\n",
                program.display()
            ),
        )
        .unwrap();
        let mut fdo = Freedesktop::at(Some(dir.join("thumbnails")), true);
        let programs = Programs::bare(&[data], std::time::Duration::from_secs(10));
        fdo.programs = std::sync::OnceLock::from(Some(programs));
        let file = dir.join("a.fake");
        save_png(&dir.join("sample.png"), 600, 300, 255);
        fs::rename(dir.join("sample.png"), &file).unwrap();
        age(&file, 60);
        (fdo, file)
    }

    fn age(file: &Path, seconds: u64) {
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
        let open = File::options().append(true).open(file).unwrap();
        open.set_modified(then).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn runs(dir: &Path) -> usize {
        fs::read_to_string(dir.join("runs")).map_or(0, |t| t.lines().count())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn programs_make_thumbnails_that_are_shared() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("program");
        let (fdo, file) = with_program(&dir, r#"cat "$1" > "$2""#);
        assert_eq!(fdo.decode(&file, 96), Err(Error::NeedsProgram));
        let image = fdo.run_program(&file, 96, &|| false).unwrap();
        assert_eq!((image.width, image.height), (96, 48));
        // Shared at 256 px, private, and enough for every size from then on.
        let uri = file_uri(&file).unwrap();
        let name = format!("{:x}.png", md5::compute(uri.as_bytes()));
        let written = dir.join("thumbnails/large").join(name);
        let stat = Stat::of(&file).unwrap();
        let back = read_shared(&written, &uri, &stat).unwrap();
        assert_eq!(back.dimensions(), (256, 128));
        let mode = fs::metadata(&written).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fdo.decode(&file, 256).map(|i| i.width), Ok(256));
        assert_eq!(fdo.decode(&file, 32).map(|i| i.width), Ok(32));
        assert_eq!(runs(&dir), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failure_is_remembered_until_the_file_or_the_program_changes() {
        let dir = scratch("fail");
        let (fdo, file) = with_program(&dir, "exit 1");
        let failed = fdo.run_program(&file, 96, &|| false);
        assert!(matches!(failed, Err(Error::Decode(_))), "{failed:?}");
        for _ in 0..2 {
            assert!(matches!(fdo.decode(&file, 96), Err(Error::Decode(_))));
        }
        assert_eq!(runs(&dir), 1);
        age(&file, 30);
        assert_eq!(fdo.decode(&file, 96), Err(Error::NeedsProgram));
        let _ = fdo.run_program(&file, 96, &|| false);
        assert!(matches!(fdo.decode(&file, 96), Err(Error::Decode(_))));
        age(&dir.join("fake-thumbnailer"), 500);
        assert_eq!(fdo.decode(&file, 96), Err(Error::NeedsProgram));
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn no_program_runs_on_files_being_written_or_in_the_cache_or_as_root() {
        let dir = scratch("skip");
        let (mut fdo, file) = with_program(&dir, r#"cat "$1" > "$2""#);
        // Written to while its last change is waited out.
        age(&file, 0);
        let writer = {
            let file = file.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                File::options()
                    .append(true)
                    .open(file)
                    .unwrap()
                    .write_all(b"more")
                    .unwrap();
            })
        };
        let made = fdo.run_program(&file, 96, &|| false);
        assert!(matches!(made, Err(Error::Skipped(_))), "{made:?}");
        writer.join().unwrap();

        let inside = dir.join("thumbnails/b.fake");
        fs::create_dir_all(dir.join("thumbnails")).unwrap();
        fs::copy(&file, &inside).unwrap();
        assert_eq!(fdo.decode(&inside, 96), Err(Error::Unsupported));

        // What a root window has.
        fdo.programs = std::sync::OnceLock::from(None);
        assert_eq!(fdo.decode(&file, 96), Err(Error::Unsupported));
        assert_eq!(runs(&dir), 0);
        let _ = fs::remove_dir_all(dir);
    }

    /// The real decoder and pool on the files in `$CROWBAR_FILES`, each
    /// file's time, then all at once with their pictures' last answer. Set
    /// `XDG_CACHE_HOME` to a scratch folder:
    /// `cargo test -p crowbar-thumbs --release -- --ignored program_speed --nocapture`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn program_speed() {
        use crate::{Request, Thumbnailer};
        let Some(dir) = std::env::var_os("CROWBAR_FILES") else {
            return;
        };
        let mut files: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        let clear = || {
            let _ = fs::remove_dir_all(shared_dir().unwrap());
        };
        clear();
        let request = |path: &PathBuf| Request {
            path: path.clone(),
            edge: 256,
            size: 0,
            modified: None,
            cloud: false,
        };
        let fdo = std::sync::Arc::new(Freedesktop::new());
        let _ = fdo.decode(Path::new("/none.mp4"), 256);
        for f in &files {
            let start = std::time::Instant::now();
            let quick = fdo.decode(f, 256);
            let first = start.elapsed();
            let result = match quick {
                Err(Error::NeedsProgram) => fdo.run_program(f, 256, &|| false),
                r => r,
            };
            let name = f.file_name().unwrap().display();
            println!(
                "{:8.1} ms ({:.2} ms before the program) {name}: {result:?}",
                start.elapsed().as_secs_f64() * 1e3,
                first.as_secs_f64() * 1e3
            );
        }
        let pictures: Vec<PathBuf> = files.iter().filter(|f| is_picture(f)).cloned().collect();
        for (what, set) in [("pictures alone", &pictures), ("everything", &files)] {
            for _ in 0..3 {
                clear();
                let (pool, answers) =
                    Thumbnailer::new(crate::default_threads(), fdo.clone(), None, || {});
                let start = std::time::Instant::now();
                pool.submit(set.iter().map(request).collect());
                let mut last_picture = start.elapsed();
                for _ in 0..set.len() {
                    let done = answers
                        .recv_timeout(std::time::Duration::from_secs(60))
                        .unwrap();
                    if is_picture(&done.request.path) {
                        last_picture = start.elapsed();
                    }
                }
                println!(
                    "{what}: {} files in {:.0} ms, last picture after {:.0} ms",
                    set.len(),
                    start.elapsed().as_secs_f64() * 1e3,
                    last_picture.as_secs_f64() * 1e3
                );
            }
        }
    }

    /// What BC7 costs and gives for the pictures in each folder of
    /// `$CROWBAR_FILES`: time, quality; then filling `$CROWBAR_FILL` with the
    /// pool, and showing it again from the cache, with BC7 and without.
    /// `cargo test -p crowbar-thumbs --release -- --ignored bc7_worth --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn bc7_worth() {
        use crate::{bc7, cache, Cache, Request, Thumbnailer};
        use std::time::Instant;
        let list = |dir: &Path| {
            let mut files: Vec<PathBuf> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            files.sort();
            files
        };
        let median = |v: &mut Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let time = |f: &mut dyn FnMut()| {
            let mut runs: Vec<f64> = (0..9)
                .map(|_| {
                    let start = Instant::now();
                    f();
                    start.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            median(&mut runs)
        };
        let sets = std::env::var_os("CROWBAR_FILES").map_or(vec![], |d| list(Path::new(&d)));
        for set in sets {
            for edge in [256, 96, 32] {
                let [mut make, mut encode, mut decode, mut quality] = [const { Vec::new() }; 4];
                for file in list(&set) {
                    let start = Instant::now();
                    let Ok((image, _)) = decode_picture(&file, edge) else {
                        continue;
                    };
                    make.push(start.elapsed().as_secs_f64() * 1e3);
                    let (w, h) = (image.width, image.height);
                    let blocks = bc7::encode(&image).unwrap();
                    encode.push(time(&mut || drop(bc7::encode(&image))));
                    decode.push(time(&mut || drop(bc7::decode(w, h, &blocks))));
                    let alpha = image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 255);
                    quality.push(bc7::psnr(&image.rgba, &bc7::decode(w, h, &blocks), alpha));
                }
                let most = encode.iter().copied().fold(0.0, f64::max);
                println!(
                    "{} {edge}: {} pictures, made in {:.2} ms, encode {:.3} ms (most {most:.3}), \
                     decode {:.3} ms, PSNR median {:.1} lowest {:.1}",
                    set.file_name().unwrap().display(),
                    make.len(),
                    median(&mut make),
                    median(&mut encode),
                    median(&mut decode),
                    median(&mut quality),
                    quality[0],
                );
            }
        }
        let Some(dir) = std::env::var_os("CROWBAR_FILL") else {
            return;
        };
        let requests: Vec<Request> = list(Path::new(&dir))
            .into_iter()
            .map(|path| Request {
                path,
                edge: 256,
                size: 1,
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                cloud: false,
            })
            .collect();
        let folder = scratch("worth");
        for run in 0..6 {
            let bc7 = run % 2 == 0;
            let _ = fs::remove_dir_all(&folder);
            for again in [false, true] {
                let cache = Cache::open(&folder, cache::DEFAULT_BYTES).unwrap();
                let cache = std::sync::Arc::new(cache.rgba_only(!bc7));
                let (pool, answers) = Thumbnailer::new(
                    crate::default_threads(),
                    std::sync::Arc::new(Freedesktop::at(None, false)),
                    Some(std::sync::Arc::clone(&cache)),
                    || {},
                );
                let start = Instant::now();
                pool.submit(requests.clone());
                for _ in &requests {
                    answers.recv().unwrap().result.unwrap();
                }
                let shown = start.elapsed().as_secs_f64() * 1e3;
                while !pool.idle() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                println!(
                    "{} {}: {} shown in {shown:.0} ms, all stored after {:.0} ms, cache {:.1} MB",
                    if bc7 { "BC7 " } else { "RGBA" },
                    if again { "from the cache" } else { "made" },
                    requests.len(),
                    start.elapsed().as_secs_f64() * 1e3,
                    cache.bytes() as f64 / 1e6,
                );
            }
        }
        let _ = fs::remove_dir_all(folder);
    }
}
