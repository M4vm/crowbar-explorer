//! BC7 for the cache: 4x less video memory than RGBA, and a cached
//! thumbnail goes from disk to the GPU with no decoding.
//!
//! Measured in 5a (docs/BENCHMARKS.md, "Thumbnails"): Intel's ISPC encoder on
//! the CPU, "ultra fast", redone at "very fast" when the result is under
//! [`MIN_DB`]. Ultra fast alone smears text in screenshots (24 dB at worst);
//! very fast everywhere is 13x slower. The GPU encoder lost: its shader does
//! not compile on DX12's FXC.

use crate::Image;

/// Below this PSNR an ultra fast encode is redone at "very fast".
pub const MIN_DB: f64 = 38.0;

/// Bytes of BC7 blocks for a `width` x `height` picture (16 bytes per 4x4
/// block; the edges are padded up to whole blocks).
pub fn blocks_len(width: u32, height: u32) -> usize {
    width.div_ceil(4) as usize * height.div_ceil(4) as usize * 16
}

/// BC7 blocks for `image` (premultiplied RGBA), or `None` where no encoder
/// is built in ([`compress`]); the cache then keeps RGBA.
pub fn encode(image: &Image) -> Option<Vec<u8>> {
    if !ENCODES {
        return None;
    }
    let (pw, ph) = (image.width.div_ceil(4) * 4, image.height.div_ceil(4) * 4);
    let padded = pad(&image.rgba, image.width, image.height, pw, ph);
    let alpha = image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 255);
    let blocks = compress(&padded, pw, ph, alpha, false)?;
    if psnr(&padded, &decode_padded(pw, ph, &blocks), alpha) >= MIN_DB {
        Some(blocks)
    } else {
        compress(&padded, pw, ph, alpha, true)
    }
}

/// Whether [`encode`] makes BC7 here: Intel's prebuilt kernels come for
/// Windows and Linux on x86_64, and pick the instruction set when they run
/// (SSE2 to AVX-512).
pub const ENCODES: bool = cfg!(any(
    windows,
    all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )
));

/// One encode of whole blocks: "very fast" if `careful`, else "ultra fast".
#[cfg(any(
    windows,
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
))]
fn compress(rgba: &[u8], width: u32, height: u32, alpha: bool, careful: bool) -> Option<Vec<u8>> {
    use intel_tex_2::bc7;
    let settings = match (alpha, careful) {
        (true, false) => bc7::alpha_ultra_fast_settings(),
        (true, true) => bc7::alpha_very_fast_settings(),
        (false, false) => bc7::opaque_ultra_fast_settings(),
        (false, true) => bc7::opaque_very_fast_settings(),
    };
    let surface = intel_tex_2::RgbaSurface {
        data: rgba,
        width,
        height,
        stride: width * 4,
    };
    Some(bc7::compress_blocks(&settings, &surface))
}

#[cfg(not(any(
    windows,
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")
)))]
fn compress(_: &[u8], _: u32, _: u32, _: bool, _: bool) -> Option<Vec<u8>> {
    None
}

/// Copies `w`x`h` RGBA into `pw`x`ph`, repeating the last row and column, so
/// edge blocks do not mix in black.
fn pad(rgba: &[u8], w: u32, h: u32, pw: u32, ph: u32) -> Vec<u8> {
    if (w, h) == (pw, ph) {
        return rgba.to_vec();
    }
    let mut out = vec![0u8; (pw * ph * 4) as usize];
    for y in 0..ph {
        let sy = y.min(h - 1);
        for x in 0..pw {
            let s = ((sy * w + x.min(w - 1)) * 4) as usize;
            let d = ((y * pw + x) * 4) as usize;
            out[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
        }
    }
    out
}

fn decode_padded(pw: u32, ph: u32, blocks: &[u8]) -> Vec<u8> {
    use block_compression::{BC7Settings, CompressionVariant};
    let mut out = vec![0u8; (pw * ph * 4) as usize];
    // The settings only matter for encoding; any BC7 variant decodes.
    block_compression::decode::decompress_blocks_as_rgba8(
        CompressionVariant::BC7(BC7Settings::opaque_ultra_fast()),
        pw,
        ph,
        blocks,
        &mut out,
    );
    out
}

/// Decodes BC7 blocks back to `width` x `height` RGBA on the CPU: for GPUs
/// without BC textures, and for checks.
pub fn decode(width: u32, height: u32, blocks: &[u8]) -> Vec<u8> {
    let (pw, ph) = (width.div_ceil(4) * 4, height.div_ceil(4) * 4);
    if blocks.len() < blocks_len(width, height) {
        return vec![0; (width * height * 4) as usize];
    }
    let padded = decode_padded(pw, ph, blocks);
    if pw == width {
        let mut padded = padded;
        padded.truncate((width * height * 4) as usize);
        return padded;
    }
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let at = (y * pw * 4) as usize;
        out.extend_from_slice(&padded[at..at + (width * 4) as usize]);
    }
    out
}

/// PSNR of `b` against `a` (RGBA), over RGB, plus alpha when `alpha`.
pub(crate) fn psnr(a: &[u8], b: &[u8], alpha: bool) -> f64 {
    let channels = if alpha { 4 } else { 3 };
    let mut sum = 0f64;
    let mut n = 0usize;
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        for c in 0..channels {
            let d = pa[c] as f64 - pb[c] as f64;
            sum += d * d;
            n += 1;
        }
    }
    let mse = sum / n.max(1) as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> Image {
        Image {
            width: w,
            height: h,
            rgba: (0..h)
                .flat_map(|y| {
                    let f = &f;
                    (0..w).flat_map(move |x| f(x, y))
                })
                .collect(),
        }
    }

    #[test]
    fn sizes_round_up_to_blocks() {
        assert_eq!(blocks_len(256, 192), 64 * 48 * 16);
        assert_eq!(blocks_len(1, 1), 16);
        assert_eq!(blocks_len(5, 3), 2 * 16);
    }

    #[test]
    fn padding_repeats_the_edge() {
        let out = pad(&[1, 2, 3, 4, 5, 6, 7, 8], 2, 1, 4, 4);
        assert_eq!(
            &out[..16],
            &[1, 2, 3, 4, 5, 6, 7, 8, 5, 6, 7, 8, 5, 6, 7, 8]
        );
        assert_eq!(&out[48..], &out[..16]);
    }

    #[test]
    fn psnr_counts_alpha_only_when_asked() {
        let a = [10, 10, 10, 255, 10, 10, 10, 255];
        let b = [10, 10, 10, 0, 10, 10, 10, 0];
        assert_eq!(psnr(&a, &b, false), 99.0);
        assert!(psnr(&a, &b, true) < 10.0);
    }

    #[test]
    fn smooth_pictures_stay_close() {
        let img = image(256, 192, |x, y| [x as u8, y as u8, 128, 255]);
        assert_eq!(encode(&img).is_some(), ENCODES);
        let Some(blocks) = encode(&img) else {
            return;
        };
        assert_eq!(blocks.len(), blocks_len(256, 192));
        let back = decode(256, 192, &blocks);
        assert!(psnr(&img.rgba, &back, false) >= MIN_DB);
    }

    #[test]
    fn sharp_text_gets_the_careful_encoder() {
        // One-pixel stripes in three colours: the kind of detail ultra fast smears.
        let img = image(64, 64, |x, y| match (x + 2 * y) % 3 {
            0 => [255, 255, 255, 255],
            1 => [0, 0, 0, 255],
            _ => [200, 30, 30, 255],
        });
        let (pw, ph) = (64, 64);
        let Some(fast) = compress(&img.rgba, pw, ph, false, false) else {
            return;
        };
        let fast_db = psnr(&img.rgba, &decode(pw, ph, &fast), false);
        let chosen_db = psnr(&img.rgba, &decode(pw, ph, &encode(&img).unwrap()), false);
        assert!(chosen_db >= fast_db, "{chosen_db} < {fast_db}");
        if fast_db < MIN_DB {
            assert!(chosen_db > fast_db, "not redone: {chosen_db}");
        }
    }

    #[test]
    fn odd_sizes_and_transparency() {
        for (w, h) in [(1, 1), (5, 3), (3, 256), (255, 254)] {
            // Premultiplied: half-transparent red fading out to the right.
            let img = image(w, h, |x, _| {
                let a = 255 - (x * 255 / w.max(1)) as u8;
                [a, 0, 0, a]
            });
            let Some(blocks) = encode(&img) else {
                return;
            };
            assert_eq!(blocks.len(), blocks_len(w, h), "{w}x{h}");
            let back = decode(w, h, &blocks);
            assert_eq!(back.len(), (w * h * 4) as usize);
            assert!(psnr(&img.rgba, &back, true) > 30.0, "{w}x{h}");
        }
    }

    #[test]
    fn short_blocks_decode_to_blank() {
        assert_eq!(decode(4, 4, &[1, 2, 3]), vec![0; 64]);
    }
}
