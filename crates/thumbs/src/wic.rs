//! Images through WIC, Windows' own codecs: JPEG, PNG, GIF, BMP, TIFF, ICO,
//! and whatever else is installed (HEIC, WebP, AVIF, camera RAW).
//!
//! Measured in 5a (docs/BENCHMARKS.md, "Thumbnails"): WIC's scaler, put
//! straight on the decoded frame, lets the JPEG decoder decode at 1/8 size,
//! twice as fast as a full decode. So the scaler always comes first for
//! opaque pictures. Pictures with transparency are premultiplied first, so
//! the scaler does not bleed the colour of invisible pixels into the edges.

use crate::{orient, thumb_size, Decoder, Error, Image, MAX_PIXELS};
use std::cell::OnceCell;
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, INVALID_FILE_ATTRIBUTES,
};
use windows::Win32::System::Com::StructuredStorage::{
    PropVariantClear, PropVariantToUInt16, PROPVARIANT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IStream, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, STGM_READ, STGM_SHARE_DENY_NONE,
};
use windows::Win32::UI::Shell::SHCreateStreamOnFileEx;

/// The WIC decoder. Each worker thread gets its own COM apartment and factory
/// the first time it decodes.
pub struct Wic;

impl Decoder for Wic {
    fn decode(&self, path: &Path, edge: u32) -> Result<Image, Error> {
        with_factory(|factory| {
            let known = EXTENSIONS.get_or_init(|| extensions(factory));
            if !has_extension(path, known) {
                return Err(Error::Unsupported);
            }
            decode(factory, path, edge)
        })
    }
}

/// Whether an installed WIC decoder takes `path`'s extension.
pub(crate) fn is_picture(path: &Path) -> bool {
    match EXTENSIONS.get() {
        Some(known) => has_extension(path, known),
        None => with_factory(|f| {
            Ok(has_extension(
                path,
                EXTENSIONS.get_or_init(|| extensions(f)),
            ))
        })
        .unwrap_or(false),
    }
}

/// Runs `f` with this thread's WIC factory, setting up COM (multithreaded)
/// and the factory the first time.
pub(crate) fn with_factory<R>(
    f: impl FnOnce(&IWICImagingFactory) -> Result<R, Error>,
) -> Result<R, Error> {
    THREAD.with(|t| {
        let t = match t.get() {
            Some(t) => t,
            None => {
                let made = Thread::new()?;
                t.get_or_init(|| made)
            }
        };
        f(&t.factory)
    })
}

thread_local! {
    static THREAD: OnceCell<Thread> = const { OnceCell::new() };
}

/// The file extensions (lower case, no dot) that installed WIC decoders take.
static EXTENSIONS: OnceLock<HashSet<String>> = OnceLock::new();

/// COM and a WIC factory for one thread. Fields drop in order: the factory
/// before COM goes away.
struct Thread {
    factory: IWICImagingFactory,
    _com: Com,
}

impl Thread {
    fn new() -> Result<Self, Error> {
        let com = Com::init()?;
        // SAFETY: plain COM creation on a thread where COM is initialized.
        let factory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| fail("WIC", e))?;
        Ok(Self { factory, _com: com })
    }
}

/// COM for this thread (multithreaded apartment), undone on drop.
struct Com(());

impl Com {
    fn init() -> Result<Self, Error> {
        // SAFETY: no pointers; paired with CoUninitialize in Drop.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|e| fail("COM", e))?;
        Ok(Self(()))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: balances the successful CoInitializeEx in `init`.
        unsafe { CoUninitialize() };
    }
}

pub(crate) fn fail(what: &str, e: windows::core::Error) -> Error {
    let why = format!("{what}: {}", e.message());
    if crate::is_unreadable(e.code().0) {
        Error::Unreadable(why)
    } else {
        Error::Decode(why)
    }
}

fn has_extension(path: &Path, known: &HashSet<String>) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| known.contains(&e.to_ascii_lowercase()))
}

/// Asks every installed WIC decoder which extensions it takes.
fn extensions(factory: &IWICImagingFactory) -> HashSet<String> {
    let mut out = HashSet::new();
    // SAFETY: plain COM calls.
    let Ok(list) = (unsafe {
        factory
            .CreateComponentEnumerator(WICDecoder.0 as u32, WICComponentEnumerateDefault.0 as u32)
    }) else {
        return out;
    };
    loop {
        let mut item = [None];
        let mut fetched = 0u32;
        // SAFETY: one slot for one interface pointer, and a count to fill.
        let hr = unsafe { list.Next(&mut item, Some(&mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(info) = item[0]
            .take()
            .and_then(|u| u.cast::<IWICBitmapCodecInfo>().ok())
        else {
            continue;
        };
        let mut buf = vec![0u16; 512];
        let mut len = 0u32;
        // SAFETY: the buffer's length goes with it; `len` gets the length needed.
        if unsafe { info.GetFileExtensions(&mut buf, &mut len) }.is_err()
            && len as usize > buf.len()
        {
            buf = vec![0u16; len as usize];
            // SAFETY: as above, with the size WIC asked for.
            if unsafe { info.GetFileExtensions(&mut buf, &mut len) }.is_err() {
                continue;
            }
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        // ".jpeg,.jpe,.jpg,.jfif,.exif"
        for ext in String::from_utf16_lossy(&buf[..end]).split(',') {
            let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if !ext.is_empty() {
                out.insert(ext);
            }
        }
    }
    out
}

/// `path` as a NUL-terminated wide string, with the `\\?\` prefix when it is
/// too long for the classic limit.
pub(crate) fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    const MAX_PATH: usize = 260;
    let slash = |c: u16| c == b'\\' as u16;
    let mut out = if raw.len() < MAX_PATH || raw.starts_with(&[92, 92, 63, 92]) {
        raw
    } else if raw.len() > 2 && slash(raw[0]) && slash(raw[1]) {
        // \\server\share\... -> \\?\UNC\server\share\...
        let mut p: Vec<u16> = r"\\?\UNC".encode_utf16().collect();
        p.extend_from_slice(&raw[1..]);
        p
    } else {
        let mut p: Vec<u16> = r"\\?\".encode_utf16().collect();
        p.extend_from_slice(&raw);
        p
    };
    out.push(0);
    out
}

/// Opens `path` for reading its contents, after checking it may be read:
/// - The listing's cloud flag can be stale (the file may have been freed up
///   since); asking for attributes never downloads anything.
/// - Shared for reading, writing and deleting: making a thumbnail must never
///   stop the user's own programs from saving or removing the file.
pub(crate) fn open_shared(path: &Path) -> Result<IStream, Error> {
    check(path)?;
    let name = wide(path);
    // SAFETY: a NUL-terminated path alive across the call.
    unsafe {
        SHCreateStreamOnFileEx(
            PCWSTR(name.as_ptr()),
            STGM_READ.0 | STGM_SHARE_DENY_NONE.0,
            0,
            false,
            None,
        )
    }
    .map_err(|e| fail("open", e))
}

/// Whether `path` is a file whose contents are on this disk now.
pub(crate) fn check(path: &Path) -> Result<(), Error> {
    let name = wide(path);
    // SAFETY: a NUL-terminated path alive across the call.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(name.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(Error::Unreadable(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    if crowbar_fs_engine::is_cloud(attrs) {
        return Err(Error::Cloud);
    }
    if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        return Err(Error::Unsupported);
    }
    Ok(())
}

/// Scales `width` x `height` BGRA pixels (rows `stride` bytes apart) to a
/// thumbnail with longest side `edge`: premultiplied RGBA.
pub(crate) fn from_bgra(
    factory: &IWICImagingFactory,
    width: u32,
    height: u32,
    stride: u32,
    bgra: &[u8],
    edge: u32,
) -> Result<Image, Error> {
    // SAFETY: the bitmap copies `bgra`, which holds stride * height bytes.
    let bitmap = unsafe {
        factory.CreateBitmapFromMemory(width, height, &GUID_WICPixelFormat32bppBGRA, stride, bgra)
    }
    .map_err(|e| fail("bitmap", e))?;
    let source: IWICBitmapSource = bitmap.cast().map_err(|e| fail("bitmap", e))?;
    let (tw, th) = thumb_size(width, height, edge);
    let source = if (tw, th) == (width, height) {
        source
    } else {
        scale(factory, &premultiplied(factory, &source)?, tw, th)?
    };
    copy_rgba(factory, &source, tw, th)
}

/// `source` (already `w` x `h`) as premultiplied RGBA.
fn copy_rgba(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    w: u32,
    h: u32,
) -> Result<Image, Error> {
    let mut rgba = vec![0u8; w as usize * h as usize * 4];
    let pixels = premultiplied(factory, source)?;
    // SAFETY: the buffer holds exactly stride * height bytes.
    unsafe { pixels.CopyPixels(std::ptr::null(), w * 4, &mut rgba) }
        .map_err(|e| fail("decode", e))?;
    // BGRA to RGBA.
    for p in rgba.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    Ok(Image {
        width: w,
        height: h,
        rgba,
    })
}

fn decode(factory: &IWICImagingFactory, path: &Path, edge: u32) -> Result<Image, Error> {
    let stream = open_shared(path)?;
    // SAFETY: plain COM calls on objects this function owns.
    let frame = unsafe {
        factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .and_then(|d| d.GetFrame(0))
    }
    .map_err(|e| fail("decode", e))?;
    let (mut w, mut h) = (0, 0);
    // SAFETY: two out-parameters.
    unsafe { frame.GetSize(&mut w, &mut h) }.map_err(|e| fail("size", e))?;
    if w == 0 || h == 0 {
        return Err(Error::Decode(format!("empty picture ({w} x {h})")));
    }
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err(Error::TooLarge(w, h));
    }
    let tag = orientation(&frame);
    let (tw, th) = thumb_size(w, h, edge);
    let frame: IWICBitmapSource = frame.cast().map_err(|e| fail("frame", e))?;
    let source = if (tw, th) == (w, h) {
        frame
    } else if has_alpha(factory, &frame) {
        scale(factory, &premultiplied(factory, &frame)?, tw, th)?
    } else {
        // Straight on the frame: JPEG then decodes at a reduced size.
        scale(factory, &frame, tw, th)?
    };
    Ok(orient(copy_rgba(factory, &source, tw, th)?, tag))
}

/// `source` as premultiplied BGRA, 8 bits a channel.
fn premultiplied(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
) -> Result<IWICBitmapSource, Error> {
    // SAFETY: plain COM calls.
    unsafe {
        let conv = factory
            .CreateFormatConverter()
            .map_err(|e| fail("convert", e))?;
        conv.Initialize(
            source,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .map_err(|e| fail("convert", e))?;
        conv.cast().map_err(|e| fail("convert", e))
    }
}

fn scale(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    w: u32,
    h: u32,
) -> Result<IWICBitmapSource, Error> {
    // SAFETY: plain COM calls.
    unsafe {
        let scaler = factory.CreateBitmapScaler().map_err(|e| fail("scale", e))?;
        scaler
            .Initialize(source, w, h, WICBitmapInterpolationModeFant)
            .map_err(|e| fail("scale", e))?;
        scaler.cast().map_err(|e| fail("scale", e))
    }
}

/// Whether the picture's pixel format can hold transparency.
fn has_alpha(factory: &IWICImagingFactory, source: &IWICBitmapSource) -> bool {
    // SAFETY: plain COM calls; a failure means "no alpha".
    unsafe {
        source
            .GetPixelFormat()
            .and_then(|f| factory.CreateComponentInfo(&f))
            .and_then(|i| i.cast::<IWICPixelFormatInfo2>())
            .and_then(|i| i.SupportsTransparency())
            .is_ok_and(|b| b.as_bool())
    }
}

/// The EXIF orientation tag (1–8), or 1 when the picture has none.
fn orientation(frame: &IWICBitmapFrameDecode) -> u16 {
    // SAFETY: plain COM call; formats without metadata fail, meaning upright.
    let Ok(reader) = (unsafe { frame.GetMetadataQueryReader() }) else {
        return 1;
    };
    // The photo policy name covers JPEG, TIFF and HEIF; the paths are the
    // same tag for codecs that do not map the policy.
    for name in [
        w!("System.Photo.Orientation"),
        w!("/app1/ifd/{ushort=274}"),
        w!("/ifd/{ushort=274}"),
    ] {
        let mut value = PROPVARIANT::default();
        // SAFETY: `value` is a valid, empty PROPVARIANT that the reader fills
        // and that is cleared below.
        if unsafe { reader.GetMetadataByName(name, &mut value) }.is_ok() {
            // SAFETY: reads and then frees the value the reader wrote.
            let tag = unsafe { PropVariantToUInt16(&value) }.unwrap_or(1);
            // SAFETY: as above.
            let _ = unsafe { PropVariantClear(&mut value) };
            return tag;
        }
    }
    1
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;
    use windows::core::GUID;
    use windows::Win32::Foundation::GENERIC_WRITE;
    use windows::Win32::System::Variant::VT_UI2;

    /// A folder of its own for one test, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("crowbar-thumbs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// BGRA pixels: the left half red, the right half blue, opaque.
    fn halves(w: u32, h: u32) -> Vec<u8> {
        (0..h)
            .flat_map(|_| 0..w)
            .flat_map(|x| {
                if x < w / 2 {
                    [0, 0, 255, 255]
                } else {
                    [255, 0, 0, 255]
                }
            })
            .collect()
    }

    /// Writes BGRA pixels as a PNG.
    pub(crate) fn write_png(path: &Path, w: u32, h: u32, bgra: &[u8]) {
        write(path, GUID_ContainerFormatPng, w, h, bgra, None);
    }

    /// Writes BGRA pixels as `container`, optionally with an EXIF orientation.
    fn write(path: &Path, container: GUID, w: u32, h: u32, bgra: &[u8], tag: Option<u16>) {
        let t = Thread::new().unwrap();
        let name = wide(path);
        // SAFETY: test-only COM calls; the path and pixels outlive them.
        unsafe {
            let stream = t.factory.CreateStream().unwrap();
            stream
                .InitializeFromFilename(PCWSTR(name.as_ptr()), GENERIC_WRITE.0)
                .unwrap();
            let encoder = t
                .factory
                .CreateEncoder(&container, std::ptr::null())
                .unwrap();
            encoder
                .Initialize(&stream, WICBitmapEncoderNoCache)
                .unwrap();
            let mut frame = None;
            let mut options = None;
            encoder.CreateNewFrame(&mut frame, &mut options).unwrap();
            let frame = frame.unwrap();
            frame.Initialize(options.as_ref()).unwrap();
            frame.SetSize(w, h).unwrap();
            if let Some(tag) = tag {
                let mut value = PROPVARIANT::default();
                let inner = &mut value.Anonymous.Anonymous;
                inner.vt = VT_UI2;
                inner.Anonymous.uiVal = tag;
                frame
                    .GetMetadataQueryWriter()
                    .unwrap()
                    .SetMetadataByName(w!("/app1/ifd/{ushort=274}"), &value)
                    .unwrap();
            }
            // Through a bitmap: WIC converts to whatever the encoder takes.
            let bitmap = t
                .factory
                .CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppBGRA, w * 4, bgra)
                .unwrap();
            frame.WriteSource(&bitmap, std::ptr::null()).unwrap();
            frame.Commit().unwrap();
            encoder.Commit().unwrap();
        }
    }

    fn red(p: &[u8]) -> bool {
        p[0] > 200 && p[2] < 60
    }

    fn blue(p: &[u8]) -> bool {
        p[2] > 200 && p[0] < 60
    }

    fn pixel(img: &Image, x: u32, y: u32) -> &[u8] {
        let at = ((y * img.width + x) * 4) as usize;
        &img.rgba[at..at + 4]
    }

    #[test]
    fn installed_decoders_cover_the_usual_types() {
        let t = Thread::new().unwrap();
        let known = extensions(&t.factory);
        for ext in ["jpg", "jpeg", "png", "gif", "bmp", "tif", "tiff", "ico"] {
            assert!(known.contains(ext), "{ext} missing from {known:?}");
        }
        assert!(has_extension(Path::new("A.JPG"), &known));
        assert!(!has_extension(Path::new("notes.txt"), &known));
        assert!(!has_extension(Path::new("README"), &known));
    }

    #[test]
    fn each_format_decodes_to_size() {
        let dir = Scratch::new("formats");
        let px = halves(300, 200);
        for (name, container) in [
            ("a.png", GUID_ContainerFormatPng),
            ("a.jpg", GUID_ContainerFormatJpeg),
            ("a.bmp", GUID_ContainerFormatBmp),
            ("a.tif", GUID_ContainerFormatTiff),
        ] {
            let path = dir.path(name);
            write(&path, container, 300, 200, &px, None);
            let img = Wic.decode(&path, 96).unwrap();
            assert_eq!((img.width, img.height), (96, 64), "{name}");
            assert!(
                red(pixel(&img, 5, 32)),
                "{name} left {:?}",
                pixel(&img, 5, 32)
            );
            assert!(
                blue(pixel(&img, 90, 32)),
                "{name} right {:?}",
                pixel(&img, 90, 32)
            );
            assert_eq!(pixel(&img, 5, 32)[3], 255, "{name} opaque");
        }
    }

    #[test]
    fn gif_with_transparency() {
        const GIF: [u8; 42] = [
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00,
            0x00, 0x00, 0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c,
            0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x01, 0x44, 0x00, 0x3b,
        ];
        let dir = Scratch::new("gif");
        let path = dir.path("dot.gif");
        std::fs::write(&path, GIF).unwrap();
        let img = Wic.decode(&path, 96).unwrap();
        assert_eq!((img.width, img.height), (1, 1));
        // Fully transparent, premultiplied: nothing left.
        assert_eq!(img.rgba, [0, 0, 0, 0]);
    }

    #[test]
    fn colours_come_out_rgba_and_premultiplied() {
        let dir = Scratch::new("alpha");
        let path = dir.path("half.png");
        // Straight BGRA: pure red at half opacity.
        let px: Vec<u8> = (0..16).flat_map(|_| [0, 0, 255, 128]).collect();
        write(&path, GUID_ContainerFormatPng, 4, 4, &px, None);
        let img = Wic.decode(&path, 256).unwrap();
        let p = pixel(&img, 1, 1);
        assert!((127..=129).contains(&p[0]), "{p:?}");
        assert_eq!((p[1], p[2], p[3]), (0, 0, 128), "{p:?}");
    }

    #[test]
    fn transparent_edges_do_not_bleed_when_scaled() {
        let dir = Scratch::new("bleed");
        let path = dir.path("edge.png");
        // Opaque red on the left; on the right, invisible pixels that are green.
        let (w, h) = (400u32, 100u32);
        let px: Vec<u8> = (0..h)
            .flat_map(|_| 0..w)
            .flat_map(|x| {
                if x < w / 2 {
                    [0, 0, 255, 255]
                } else {
                    [0, 255, 0, 0]
                }
            })
            .collect();
        write(&path, GUID_ContainerFormatPng, w, h, &px, None);
        let img = Wic.decode(&path, 100).unwrap();
        assert_eq!((img.width, img.height), (100, 25));
        // Premultiplied: green can never exceed alpha, and stays near zero.
        for p in img.rgba.as_chunks::<4>().0 {
            assert!(p[1] <= p[3] && p[1] < 8, "{p:?}");
        }
    }

    #[test]
    fn odd_sizes() {
        let dir = Scratch::new("sizes");
        for (w, h, edge, want) in [
            (1, 1, 256, (1, 1)),
            (3, 1000, 256, (1, 256)),
            (257, 255, 256, (256, 254)),
            (49, 47, 256, (49, 47)),
            (1000, 1, 96, (96, 1)),
        ] {
            let path = dir.path(&format!("{w}x{h}.png"));
            write(&path, GUID_ContainerFormatPng, w, h, &halves(w, h), None);
            let img = Wic.decode(&path, edge).unwrap();
            assert_eq!((img.width, img.height), want, "{w}x{h} at {edge}");
            assert_eq!(img.rgba.len(), (want.0 * want.1 * 4) as usize);
        }
    }

    #[test]
    fn exif_orientation_is_applied() {
        let dir = Scratch::new("exif");
        // Stored: left red, right blue, 80 x 40.
        let px = halves(80, 40);
        for (tag, size, first, last) in [
            // upright: left red, right blue
            (1, (80, 40), (5, 20), (75, 20)),
            // quarter turn clockwise: the left (red) becomes the top
            (6, (40, 80), (20, 5), (20, 75)),
            // half turn: blue on the left now, so red is on the right
            (3, (80, 40), (75, 20), (5, 20)),
            // quarter turn anticlockwise: the left (red) becomes the bottom
            (8, (40, 80), (20, 75), (20, 5)),
        ] {
            let path = dir.path(&format!("o{tag}.jpg"));
            write(&path, GUID_ContainerFormatJpeg, 80, 40, &px, Some(tag));
            let img = Wic.decode(&path, 256).unwrap();
            assert_eq!((img.width, img.height), size, "tag {tag}");
            assert!(red(pixel(&img, first.0, first.1)), "tag {tag} red");
            assert!(blue(pixel(&img, last.0, last.1)), "tag {tag} blue");
        }
    }

    /// A PNG claiming `w` x `h`, with correct checksums but no real pixels.
    fn png_header(w: u32, h: u32) -> Vec<u8> {
        fn crc(bytes: &[u8]) -> u32 {
            let mut c = !0u32;
            for &b in bytes {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xEDB8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        }
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend(w.to_be_bytes());
        ihdr.extend(h.to_be_bytes());
        ihdr.extend([8, 6, 0, 0, 0]);
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        out.extend(13u32.to_be_bytes());
        out.extend(&ihdr);
        out.extend(crc(&ihdr).to_be_bytes());
        // An image data chunk (an empty zlib stream): without one WIC does not
        // take the file for a PNG at all.
        let mut idat = b"IDAT".to_vec();
        idat.extend([0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        out.extend(8u32.to_be_bytes());
        out.extend(&idat);
        out.extend(crc(&idat).to_be_bytes());
        out.extend(0u32.to_be_bytes());
        out.extend(b"IEND");
        out.extend(crc(b"IEND").to_be_bytes());
        out
    }

    #[test]
    fn damaged_and_wrong_files_fail_cleanly() {
        let dir = Scratch::new("damaged");
        let junk = dir.path("junk.png");
        std::fs::write(&junk, b"this is not a picture at all, just text").unwrap();
        assert!(matches!(Wic.decode(&junk, 96), Err(Error::Decode(_))));

        let empty = dir.path("empty.jpg");
        std::fs::write(&empty, b"").unwrap();
        assert!(matches!(Wic.decode(&empty, 96), Err(Error::Decode(_))));

        let huge = dir.path("huge.png");
        std::fs::write(&huge, png_header(100_000, 100_000)).unwrap();
        assert_eq!(
            Wic.decode(&huge, 96),
            Err(Error::TooLarge(100_000, 100_000))
        );

        // A real JPEG cut off a third of the way: an error or a partial
        // picture, but never a panic or a hang.
        let whole = dir.path("whole.jpg");
        write(
            &whole,
            GUID_ContainerFormatJpeg,
            300,
            200,
            &halves(300, 200),
            None,
        );
        let bytes = std::fs::read(&whole).unwrap();
        let cut = dir.path("cut.jpg");
        std::fs::write(&cut, &bytes[..bytes.len() / 3]).unwrap();
        if let Ok(img) = Wic.decode(&cut, 96) {
            assert_eq!((img.width, img.height), (96, 64));
        }

        let text = dir.path("notes.txt");
        std::fs::write(&text, b"hello").unwrap();
        assert_eq!(Wic.decode(&text, 96), Err(Error::Unsupported));

        let folder = dir.path("album.jpg");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(Wic.decode(&folder, 96), Err(Error::Unsupported));

        assert!(matches!(
            Wic.decode(&dir.path("missing.png"), 96),
            Err(Error::Unreadable(_))
        ));
    }

    #[test]
    fn long_paths() {
        let dir = Scratch::new("long");
        let mut deep = dir.0.clone();
        while deep.as_os_str().len() < 300 {
            deep.push("a_rather_long_folder_name_for_testing");
        }
        std::fs::create_dir_all(&deep).unwrap();
        let short = dir.path("s.png");
        write(
            &short,
            GUID_ContainerFormatPng,
            10,
            10,
            &halves(10, 10),
            None,
        );
        let long = deep.join("picture.png");
        std::fs::copy(&short, &long).unwrap();
        assert!(long.as_os_str().len() > 300);
        let img = Wic.decode(&long, 96).unwrap();
        assert_eq!((img.width, img.height), (10, 10));
    }

    #[test]
    fn the_file_stays_free_while_decoding() {
        let dir = Scratch::new("shared");
        let path = dir.path("p.png");
        write(
            &path,
            GUID_ContainerFormatPng,
            50,
            50,
            &halves(50, 50),
            None,
        );
        let t = Thread::new().unwrap();
        let name = wide(&path);
        // SAFETY: test-only; the stream is held open as a decode would.
        let stream = unsafe {
            SHCreateStreamOnFileEx(
                PCWSTR(name.as_ptr()),
                STGM_READ.0 | STGM_SHARE_DENY_NONE.0,
                0,
                false,
                None,
            )
        }
        .unwrap();
        // Another program can still write and rename it.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let moved = dir.path("q.png");
        std::fs::rename(&path, &moved).unwrap();
        drop((stream, t));
    }

    #[test]
    fn workers_decode_through_the_thumbnailer() {
        let dir = Scratch::new("pool");
        let paths: Vec<PathBuf> = (0..8)
            .map(|i| {
                let p = dir.path(&format!("{i}.png"));
                write(&p, GUID_ContainerFormatPng, 64, 32, &halves(64, 32), None);
                p
            })
            .collect();
        let (t, answers) = crate::Thumbnailer::new(4, crate::default_decoder(), None, || {});
        t.submit(
            paths
                .iter()
                .map(|p| crate::Request {
                    path: p.clone(),
                    edge: 32,
                    size: 0,
                    modified: None,
                    cloud: false,
                })
                .collect(),
        );
        for _ in 0..8 {
            let done = answers
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
            let img = done.result.unwrap();
            assert_eq!((img.width, img.height), (32, 16));
            assert!(matches!(img.pixels, crate::Pixels::Rgba(_)));
        }
    }
}
