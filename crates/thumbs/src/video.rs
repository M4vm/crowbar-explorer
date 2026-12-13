//! Video thumbnails: one frame through Media Foundation's source reader.
//!
//! The frame comes from 10% into the video, past black openings and
//! fade-ins. The reader converts it to RGB32 itself (its video processor),
//! and the frame is turned upright when the file says it was recorded
//! rotated (phones).

use crate::wic::{fail, from_bgra, open_shared, wide, with_factory};
use crate::{orient, Error, Image};
use std::path::Path;
use std::sync::OnceLock;
use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSample, IMFSourceReader, MFCreateAttributes,
    MFCreateMFByteStreamOnStream, MFCreateMediaType, MFCreateSourceReaderFromByteStream,
    MFMediaType_Video, MFStartup, MFVideoArea, MFVideoFormat_RGB32, MFSTARTUP_LITE,
    MF_BYTESTREAM_ORIGIN_NAME, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_MT_VIDEO_ROTATION, MF_PD_DURATION,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_VERSION,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::VT_I8;

/// Video containers Media Foundation reads on Windows 10 and later (with
/// the codecs installed). Others go to the shell.
pub const EXTENSIONS: &[&str] = &[
    "3g2", "3gp", "3gp2", "3gpp", "asf", "avi", "m2ts", "m4v", "mkv", "mov", "mp4", "mts", "webm",
    "wmv",
];

/// Samples read past the seek point before giving up on a frame.
const MAX_READS: usize = 30;

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|v| e.eq_ignore_ascii_case(v)))
}

/// Media Foundation, started once for the process (never shut down: the
/// workers can use it until the process ends).
fn started() -> Result<(), Error> {
    static STARTED: OnceLock<Result<(), Error>> = OnceLock::new();
    STARTED
        // SAFETY: no pointers; process-wide startup, done once.
        .get_or_init(|| {
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
                .map_err(|e| fail("Media Foundation", e))
        })
        .clone()
}

/// A thumbnail of the frame 10% into `path`, longest side `edge`.
pub fn decode(path: &Path, edge: u32) -> Result<Image, Error> {
    with_factory(|factory| {
        started()?;
        let reader = open(path)?;
        let frame = frame(&reader)?;
        let image = from_bgra(
            factory,
            frame.width,
            frame.height,
            frame.width * 4,
            &frame.bgra,
            edge,
        )?;
        Ok(orient(image, frame.orientation))
    })
}

fn open(path: &Path) -> Result<IMFSourceReader, Error> {
    let stream = open_shared(path)?;
    // SAFETY: plain COM and Media Foundation calls on objects made here; the
    // file name is NUL-terminated and alive across SetString.
    unsafe {
        let bytes = MFCreateMFByteStreamOnStream(&stream).map_err(|e| fail("open", e))?;
        // The name tells the reader which container it is.
        if let Ok(attrs) = bytes.cast::<IMFAttributes>() {
            let name = wide(path);
            let _ = attrs.SetString(&MF_BYTESTREAM_ORIGIN_NAME, PCWSTR(name.as_ptr()));
        }
        let mut config: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut config, 1).map_err(|e| fail("open", e))?;
        let config = config.ok_or_else(|| Error::Decode("no attributes".into()))?;
        // Lets the reader convert to RGB32 itself.
        config
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|e| fail("open", e))?;
        let reader =
            MFCreateSourceReaderFromByteStream(&bytes, &config).map_err(|_| Error::Unsupported)?;
        let all = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
        let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader
            .SetStreamSelection(all, false)
            .map_err(|e| fail("open", e))?;
        // No video stream (an audio-only .mp4): no thumbnail from here.
        reader
            .SetStreamSelection(video, true)
            .map_err(|_| Error::Unsupported)?;
        let rgb: IMFMediaType = MFCreateMediaType().map_err(|e| fail("open", e))?;
        rgb.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .and_then(|()| rgb.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32))
            .map_err(|e| fail("open", e))?;
        reader
            .SetCurrentMediaType(video, None, &rgb)
            .map_err(|_| Error::Unsupported)?;
        Ok(reader)
    }
}

struct Frame {
    width: u32,
    height: u32,
    /// Rows packed, top first; alpha 255.
    bgra: Vec<u8>,
    /// EXIF-style orientation that makes it upright.
    orientation: u16,
}

fn frame(reader: &IMFSourceReader) -> Result<Frame, Error> {
    let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    // Seeking may fail (streams that cannot seek): then the first frame.
    let target = duration(reader)
        .map(|d| d / 10)
        .filter(|&t| seek(reader, t).is_ok())
        .unwrap_or(0);
    let sample = match read(reader, target)? {
        Some(sample) => sample,
        // Nothing after the seek: start over from the beginning.
        None => {
            seek(reader, 0)?;
            read(reader, 0)?.ok_or_else(|| Error::Decode("the video has no frames".into()))?
        }
    };
    // SAFETY: plain Media Foundation calls on objects this function owns.
    let kind = unsafe { reader.GetCurrentMediaType(video) }.map_err(|e| fail("frame", e))?;
    // SAFETY: as above.
    let size = unsafe { kind.GetUINT64(&MF_MT_FRAME_SIZE) }.map_err(|e| fail("frame", e))?;
    let (width, height) = ((size >> 32) as u32, size as u32);
    // Bottom-up RGB has a negative stride; packed rows when it is missing.
    // SAFETY: as above.
    let stride =
        unsafe { kind.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.map_or(width as i32 * 4, |s| s as i32);
    // Coded frames are often taller than shown (1088 for 1080): crop.
    let (x, y, w, h) = aperture(&kind).unwrap_or((0, 0, width, height));
    // SAFETY: as above.
    let rotation = unsafe { kind.GetUINT32(&MF_MT_VIDEO_ROTATION) }.unwrap_or(0);
    if w == 0 || h == 0 || x + w > width || y + h > height || stride.unsigned_abs() < width * 4 {
        return Err(Error::Decode(format!(
            "odd video frame ({width} x {height})"
        )));
    }
    let bgra = copy(&sample, stride, height, (x, y, w, h))?;
    Ok(Frame {
        width: w,
        height: h,
        bgra,
        orientation: match rotation {
            90 => 6,
            180 => 3,
            270 => 8,
            _ => 1,
        },
    })
}

/// The video's length in 100 ns units.
fn duration(reader: &IMFSourceReader) -> Option<u64> {
    let source = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
    // SAFETY: a plain call; the value is a VT_UI8 PROPVARIANT, read as such.
    unsafe {
        let value = reader
            .GetPresentationAttribute(source, &MF_PD_DURATION)
            .ok()?;
        Some(value.Anonymous.Anonymous.Anonymous.uhVal)
    }
}

fn seek(reader: &IMFSourceReader, at: u64) -> Result<(), Error> {
    let mut position = PROPVARIANT::default();
    // SAFETY: fills in a VT_I8 PROPVARIANT, as SetCurrentPosition takes for
    // the default (100 ns) time format; GUID_NULL is that format.
    unsafe {
        let inner = &mut position.Anonymous.Anonymous;
        inner.vt = VT_I8;
        inner.Anonymous.hVal = at.min(i64::MAX as u64) as i64;
        reader
            .SetCurrentPosition(&GUID::zeroed(), &position)
            .map_err(|e| fail("seek", e))
    }
}

/// The first frame at or after `target` (100 ns units). A seek lands on the
/// key frame before it, so frames are decoded forward from there, at most
/// [`MAX_READS`] of them (then the last one read). `None` when the stream
/// ended before any frame.
fn read(reader: &IMFSourceReader, target: u64) -> Result<Option<IMFSample>, Error> {
    let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut last = None;
    for _ in 0..MAX_READS {
        let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
        // SAFETY: out-parameters this function owns.
        unsafe {
            reader.ReadSample(
                video,
                0,
                None,
                Some(&mut flags),
                Some(&mut time),
                Some(&mut sample),
            )
        }
        .map_err(|e| fail("read", e))?;
        if let Some(sample) = sample {
            if time >= 0 && time as u64 >= target {
                return Ok(Some(sample));
            }
            last = Some(sample);
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        // Otherwise a stream tick or a format change: no sample yet.
    }
    Ok(last)
}

fn aperture(kind: &IMFMediaType) -> Option<(u32, u32, u32, u32)> {
    let mut area = MFVideoArea::default();
    let bytes = std::mem::size_of::<MFVideoArea>();
    // SAFETY: the blob is an MFVideoArea, copied into one of that size.
    let got = unsafe {
        kind.GetBlob(
            &MF_MT_MINIMUM_DISPLAY_APERTURE,
            std::slice::from_raw_parts_mut(&mut area as *mut MFVideoArea as *mut u8, bytes),
            None,
        )
    };
    got.ok()?;
    let (x, y) = (area.OffsetX.value, area.OffsetY.value);
    let (w, h) = (area.Area.cx, area.Area.cy);
    (x >= 0 && y >= 0 && w > 0 && h > 0).then_some((x as u32, y as u32, w as u32, h as u32))
}

/// Copies the `(x, y, w, h)` part of an RGB32 sample, top row first, alpha
/// set to 255 (RGB32 leaves it undefined).
fn copy(
    sample: &IMFSample,
    stride: i32,
    height: u32,
    (x, y, w, h): (u32, u32, u32, u32),
) -> Result<Vec<u8>, Error> {
    // SAFETY: plain call on a sample this module owns.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| fail("frame", e))?;
    let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
    // SAFETY: Lock hands out `len` readable bytes at `data` until Unlock.
    unsafe { buffer.Lock(&mut data, None, Some(&mut len)) }.map_err(|e| fail("frame", e))?;
    let pitch = stride.unsigned_abs() as usize;
    let result = if data.is_null() || (len as usize) < pitch * height as usize {
        Err(Error::Decode("short video frame".into()))
    } else {
        // SAFETY: checked above: `len` bytes, at least pitch * height.
        let bytes = unsafe { std::slice::from_raw_parts(data, len as usize) };
        let mut out = Vec::with_capacity(w as usize * h as usize * 4);
        for row in y..y + h {
            // Bottom-up when the stride is negative.
            let line = if stride < 0 { height - 1 - row } else { row } as usize;
            let start = line * pitch + x as usize * 4;
            out.extend_from_slice(&bytes[start..start + w as usize * 4]);
        }
        for p in out.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
        Ok(out)
    };
    // SAFETY: balances the successful Lock above.
    let _ = unsafe { buffer.Unlock() };
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use windows::Win32::Media::MediaFoundation::{
        IMFSinkWriter, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL,
        MFVideoFormat_H264, MFVideoInterlace_Progressive, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
        MF_MT_INTERLACE_MODE, MF_MT_PIXEL_ASPECT_RATIO,
    };

    /// Writes a 4 s, 10 fps H.264 MP4 of `w` x `h`: frames 0–2 black, the
    /// rest `bgr` (one colour); 10% in is frame 4. `None` when this Windows has no H.264
    /// encoder (N editions without the Media Feature Pack).
    pub(crate) fn write_mp4(path: &Path, w: u32, h: u32, bgr: [u8; 3]) -> Option<()> {
        started().ok()?;
        let name = wide(path);
        let _ = std::fs::remove_file(path);
        // SAFETY: test-only Media Foundation calls; buffers outlive them.
        unsafe {
            let writer: IMFSinkWriter =
                MFCreateSinkWriterFromURL(PCWSTR(name.as_ptr()), None, None).ok()?;
            let out = MFCreateMediaType().ok()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).ok()?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, 800_000).ok()?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ok()?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)
                .ok()?;
            out.SetUINT64(&MF_MT_FRAME_RATE, 10 << 32 | 1).ok()?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1).ok()?;
            let stream = writer.AddStream(&out).ok()?;
            let input = MFCreateMediaType().ok()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).ok()?;
            input
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ok()?;
            input
                .SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)
                .ok()?;
            input.SetUINT64(&MF_MT_FRAME_RATE, 10 << 32 | 1).ok()?;
            input
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)
                .ok()?;
            // Top row first.
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, w * 4).ok()?;
            writer.SetInputMediaType(stream, &input, None).ok()?;
            writer.BeginWriting().ok()?;
            let len = w * h * 4;
            for i in 0..40i64 {
                let colour = if i < 3 { [0, 0, 0] } else { bgr };
                let buffer = MFCreateMemoryBuffer(len).ok()?;
                let mut data = std::ptr::null_mut();
                buffer.Lock(&mut data, None, None).ok()?;
                let pixels = std::slice::from_raw_parts_mut(data, len as usize);
                for p in pixels.as_chunks_mut::<4>().0 {
                    *p = [colour[0], colour[1], colour[2], 255];
                }
                buffer.Unlock().ok()?;
                buffer.SetCurrentLength(len).ok()?;
                let sample = MFCreateSample().ok()?;
                sample.AddBuffer(&buffer).ok()?;
                sample.SetSampleTime(i * 1_000_000).ok()?;
                sample.SetSampleDuration(1_000_000).ok()?;
                writer.WriteSample(stream, &sample).ok()?;
            }
            writer.Finalize().ok()?;
        }
        Some(())
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("crowbar-video-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_frame_from_past_the_black_opening() {
        let dir = scratch("frame");
        let path = dir.join("clip.mp4");
        if write_mp4(&path, 320, 180, [0, 160, 255]).is_none() {
            eprintln!("no H.264 encoder on this Windows: skipped");
            return;
        }
        let img = decode(&path, 96).unwrap();
        assert_eq!((img.width, img.height), (96, 54), "{img:?}");
        // Orange (RGB 255, 160, 0) at 10% in, not the black first frames.
        let mid = ((img.height / 2 * img.width + img.width / 2) * 4) as usize;
        let p = &img.rgba[mid..mid + 4];
        assert!(
            p[0] > 220 && (120..200).contains(&p[1]) && p[2] < 40 && p[3] == 255,
            "{p:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn not_a_video_is_refused() {
        let dir = scratch("junk");
        let path = dir.join("junk.mp4");
        std::fs::write(&path, vec![7u8; 4096]).unwrap();
        assert!(decode(&path, 96).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_extensions() {
        assert!(is_video(Path::new(r"C:\a\b.MP4")));
        assert!(is_video(Path::new("x.mkv")));
        assert!(!is_video(Path::new("x.mp3")));
        assert!(!is_video(Path::new("mp4")));
    }
}
