//! EXIF orientation: turning a picture upright as the camera meant it.
//!
//! Done on the small, already scaled thumbnail, in plain Rust, so it is cheap
//! and the same on every platform.

use crate::Image;

/// Applies EXIF orientation `tag` (1–8) to `image`. Any other value is
/// treated as 1 (upright), as cameras and viewers do.
///
/// | tag | stored picture is shown after |
/// |---|---|
/// | 1 | nothing |
/// | 2 | a horizontal flip |
/// | 3 | a half turn |
/// | 4 | a vertical flip |
/// | 5 | a transpose (flip over the top-left to bottom-right diagonal) |
/// | 6 | a quarter turn clockwise |
/// | 7 | a transverse (flip over the other diagonal) |
/// | 8 | a quarter turn anticlockwise |
pub fn orient(image: Image, tag: u16) -> Image {
    if !(2..=8).contains(&tag) {
        return image;
    }
    let (w, h) = (image.width as usize, image.height as usize);
    let swap = tag >= 5;
    let (ow, oh) = if swap { (h, w) } else { (w, h) };
    let mut out = vec![0u8; image.rgba.len()];
    for y in 0..oh {
        for x in 0..ow {
            // Where output pixel (x, y) comes from in the stored picture.
            let (sx, sy) = match tag {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                _ => (w - 1 - y, x), // 8
            };
            let from = (sy * w + sx) * 4;
            let to = (y * ow + x) * 4;
            out[to..to + 4].copy_from_slice(&image.rgba[from..from + 4]);
        }
    }
    Image {
        width: ow as u32,
        height: oh as u32,
        rgba: out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 3x2 picture whose pixels are numbered 0..6 in reading order:
    /// ```text
    /// 0 1 2
    /// 3 4 5
    /// ```
    fn numbered() -> Image {
        Image {
            width: 3,
            height: 2,
            rgba: (0..6u8).flat_map(|n| [n, n, n, 255]).collect(),
        }
    }

    /// The picture's numbers in reading order, and its size.
    fn read(image: &Image) -> (u32, u32, Vec<u8>) {
        let n = image.rgba.chunks(4).map(|p| p[0]).collect();
        (image.width, image.height, n)
    }

    #[test]
    fn every_orientation() {
        let cases: [(u16, u32, u32, [u8; 6]); 9] = [
            (1, 3, 2, [0, 1, 2, 3, 4, 5]),
            (2, 3, 2, [2, 1, 0, 5, 4, 3]),
            (3, 3, 2, [5, 4, 3, 2, 1, 0]),
            (4, 3, 2, [3, 4, 5, 0, 1, 2]),
            // transpose: columns become rows
            (5, 2, 3, [0, 3, 1, 4, 2, 5]),
            // quarter turn clockwise: the left column becomes the top row, bottom first
            (6, 2, 3, [3, 0, 4, 1, 5, 2]),
            (7, 2, 3, [5, 2, 4, 1, 3, 0]),
            // quarter turn anticlockwise: the right column becomes the top row
            (8, 2, 3, [2, 5, 1, 4, 0, 3]),
            (0, 3, 2, [0, 1, 2, 3, 4, 5]),
        ];
        for (tag, w, h, want) in cases {
            assert_eq!(
                read(&orient(numbered(), tag)),
                (w, h, want.to_vec()),
                "tag {tag}"
            );
        }
    }

    #[test]
    fn turning_back_restores_the_picture() {
        let once = orient(numbered(), 6);
        assert_eq!(orient(once, 8), numbered());
        let twice = orient(orient(numbered(), 6), 6);
        assert_eq!(twice, orient(numbered(), 3));
    }

    #[test]
    fn one_pixel_and_one_row() {
        let px = Image {
            width: 1,
            height: 1,
            rgba: vec![9, 9, 9, 9],
        };
        assert_eq!(orient(px.clone(), 6), px);
        let row = Image {
            width: 4,
            height: 1,
            rgba: (0..4u8).flat_map(|n| [n, 0, 0, 255]).collect(),
        };
        let col = orient(row, 6);
        assert_eq!((col.width, col.height), (1, 4));
    }
}
