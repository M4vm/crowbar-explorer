//! Thumbnails off Windows: the desktop's shared thumbnail cache, then
//! pictures decoded in plain Rust.
//!
//! The shared cache is the freedesktop.org Thumbnail Managing Standard:
//! `$XDG_CACHE_HOME/thumbnails/{normal,large,x-large,xx-large}/<md5 of the
//! file's URI>.png` (128, 256, 512 and 1024 px), written by GNOME Files,
//! Dolphin, Thunar and others. A PNG there is used only while its
//! `Thumb::MTime` (and `Thumb::Size`, when given) match the file, so a
//! changed file never shows its old picture. That is how videos, PDFs and
//! documents get thumbnails here: from the programs that made them.
//!
//! Pictures (JPEG, PNG, GIF, WebP, BMP, TIFF, ICO) are decoded with the
//! `image` crate, scaled, turned upright (EXIF), and the 256 px ones are
//! written back to the shared cache (`large`) for the other programs.

use crate::{thumb_size, Decoder, Error, Image, MAX_PIXELS};
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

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

/// The decoder used off Windows.
pub struct Freedesktop {
    /// `…/thumbnails`; `None` when there is no home to find it in.
    shared: Option<PathBuf>,
    /// Whether pictures decoded here are written to the shared cache.
    write: bool,
}

impl Freedesktop {
    /// The user's shared cache, written to.
    pub fn new() -> Self {
        Self {
            shared: shared_dir(),
            write: true,
        }
    }

    /// A decoder with its shared cache at `shared` (tests).
    #[cfg(test)]
    fn at(shared: Option<PathBuf>, write: bool) -> Self {
        Self { shared, write }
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
    /// `folder`. Failures are ignored: it is a courtesy.
    fn share(&self, path: &Path, folder: &str, straight: &image::RgbaImage) {
        let Some(shared) = self.shared.as_ref().filter(|_| self.write) else {
            return;
        };
        // The standard: never thumbnail the thumbnails.
        if path.starts_with(shared) {
            return;
        }
        let (Some(stat), Some(uri)) = (Stat::of(path), file_uri(path)) else {
            return;
        };
        let folder = shared.join(folder);
        let name = format!("{:x}.png", md5::compute(uri.as_bytes()));
        let _ = write_shared(&folder, &name, &uri, &stat, straight);
    }
}

impl Default for Freedesktop {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder for Freedesktop {
    fn decode(&self, path: &Path, edge: u32) -> Result<Image, Error> {
        if !is_picture(path) {
            return self
                .shared_thumb(path, edge, true)
                .ok_or(Error::Unsupported);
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
        let (image, straight) = decode_picture(path, decode_at)?;
        if let (Some(folder), Some(straight)) = (folder, straight) {
            self.share(path, folder, &straight);
        }
        Ok(shrink(image, edge))
    }

    fn cached_only(&self, path: &Path, edge: u32) -> Result<Image, Error> {
        self.shared_thumb(path, edge, true).ok_or(Error::Cloud)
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
    /// Modified time, whole seconds since 1970.
    mtime: u64,
    size: u64,
}

impl Stat {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let mtime = meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs();
        Some(Self {
            mtime,
            size: meta.len(),
        })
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
    let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).ok()?;
    Some(image.into_rgba8())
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
fn write_shared(
    folder: &Path,
    name: &str,
    uri: &str,
    stat: &Stat,
    straight: &image::RgbaImage,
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
/// Pictures over this many pixels (about 80 MB decoded) take a turn.
const LARGE_PIXELS: u64 = 20_000_000;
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
    let fail = |e: image::ImageError| Error::Decode(e.to_string());
    let file = File::open(path).map_err(|e| Error::Decode(e.to_string()))?;
    let reader = image::ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .map_err(|e| Error::Decode(e.to_string()))?;
    let mut decoder = reader.into_decoder().map_err(fail)?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return Err(Error::Decode(format!("empty picture ({w} x {h})")));
    }
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err(Error::TooLarge(w, h));
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    // The whole picture is decoded before it is shrunk: a few large ones at
    // a time, so a folder of 45 MP photos never holds a picture per worker.
    let _turn = (w as u64 * h as u64 > LARGE_PIXELS).then(LargeTurn::take);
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

    #[test]
    fn no_more_than_two_large_pictures_decode_at_once() {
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
    fn small_icons_share_the_desktops_128_px_size() {
        let dir = scratch("normal");
        let shared = dir.join("thumbnails");
        let picture = dir.join("photo.png");
        save_png(&picture, 1000, 500, 255);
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
        write_shared(&shared.join("normal"), &name, &uri, &stat, &frame).unwrap();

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
}
