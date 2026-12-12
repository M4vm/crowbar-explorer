//! File names as WTF-8 bytes.
//!
//! NTFS names are UTF-16 and may hold unpaired surrogates, which are not valid
//! Unicode. WTF-8 is UTF-8 that also encodes a lone surrogate in its 3-byte form,
//! so every name survives the round trip; it is also how Rust's `OsStr` stores
//! names on Windows. Valid names are plain UTF-8, half the size of UTF-16 for the
//! usual mostly-ASCII names.

/// Appends the WTF-8 encoding of the UTF-16 `units` to `out`.
pub fn push_utf16(out: &mut Vec<u8>, units: impl IntoIterator<Item = u16>) {
    for unit in char::decode_utf16(units) {
        match unit {
            Ok(c) => push_char(out, c),
            Err(e) => push_surrogate(out, e.unpaired_surrogate()),
        }
    }
}

/// Appends the case-folded WTF-8 form of the UTF-16 `units` to `out`: every
/// character lowercased one by one (as [`fold_str`] does for a query), lone
/// surrogates kept as they are.
pub fn push_folded_utf16(out: &mut Vec<u8>, units: impl IntoIterator<Item = u16>) {
    for unit in char::decode_utf16(units) {
        match unit {
            Ok(c) if c.is_ascii() => out.push(c.to_ascii_lowercase() as u8),
            Ok(c) => c.to_lowercase().for_each(|l| push_char(out, l)),
            Err(e) => push_surrogate(out, e.unpaired_surrogate()),
        }
    }
}

/// Appends the case-folded form of a WTF-8 name to `out`: ASCII names (most
/// of them) by a byte-wise lowercase, others through UTF-16 like
/// [`push_folded_utf16`].
pub fn fold_wtf8(name: &[u8], out: &mut Vec<u8>) {
    if name.is_ascii() {
        out.extend(name.iter().map(u8::to_ascii_lowercase));
    } else {
        push_folded_utf16(out, to_utf16(name));
    }
}

/// Case-folds a query the same way names are folded, character by character.
/// (`str::to_lowercase` differs: it turns a final Σ into ς.)
pub fn fold_str(s: &str) -> String {
    s.chars().flat_map(char::to_lowercase).collect()
}

fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

fn push_surrogate(out: &mut Vec<u8>, unit: u16) {
    out.extend_from_slice(&[
        0xE0 | (unit >> 12) as u8,
        0x80 | ((unit >> 6) & 0x3F) as u8,
        0x80 | (unit & 0x3F) as u8,
    ]);
}

/// Decodes WTF-8 back to UTF-16. Bytes that are not WTF-8 (only possible from a
/// damaged file) become U+FFFD rather than an error: a wrong name, not a crash.
pub fn to_utf16(bytes: &[u8]) -> Vec<u16> {
    const REPLACEMENT: u16 = 0xFFFD;
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let (len, init) = match b {
            0x00..=0x7F => (1, u32::from(b)),
            0xC2..=0xDF => (2, u32::from(b & 0x1F)),
            0xE0..=0xEF => (3, u32::from(b & 0x0F)),
            0xF0..=0xF4 => (4, u32::from(b & 0x07)),
            _ => {
                out.push(REPLACEMENT);
                i += 1;
                continue;
            }
        };
        let tail = bytes.get(i + 1..i + len);
        let valid = tail.is_some_and(|t| t.iter().all(|&c| c & 0xC0 == 0x80));
        let Some(tail) = tail.filter(|_| valid) else {
            out.push(REPLACEMENT);
            i += 1;
            continue;
        };
        let cp = tail
            .iter()
            .fold(init, |acc, &c| (acc << 6) | u32::from(c & 0x3F));
        let shortest = match len {
            1 => true,
            2 => cp >= 0x80,
            3 => cp >= 0x800,
            _ => (0x1_0000..=0x10_FFFF).contains(&cp),
        };
        if !shortest {
            out.push(REPLACEMENT);
        } else if cp >= 0x1_0000 {
            let v = cp - 0x1_0000;
            out.push(0xD800 | (v >> 10) as u16);
            out.push(0xDC00 | (v & 0x3FF) as u16);
        } else {
            // Includes lone surrogates (0xD800..=0xDFFF), which WTF-8 allows.
            out.push(cp as u16);
        }
        i += len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wtf8(units: &[u16]) -> Vec<u8> {
        let mut v = Vec::new();
        push_utf16(&mut v, units.iter().copied());
        v
    }

    #[test]
    fn valid_names_are_plain_utf8() {
        let name = "Résumé 🎉.txt";
        let units: Vec<u16> = name.encode_utf16().collect();
        assert_eq!(wtf8(&units), name.as_bytes());
        assert_eq!(to_utf16(name.as_bytes()), units);
    }

    #[test]
    fn lone_surrogates_round_trip() {
        // A lone high surrogate, a lone low one, and a valid pair between them.
        let units = [b'a' as u16, 0xD800, b'b' as u16, 0xD83C, 0xDF89, 0xDC00];
        let bytes = wtf8(&units);
        assert_eq!(&bytes[1..4], &[0xED, 0xA0, 0x80]);
        assert_eq!(to_utf16(&bytes), units);
    }

    #[test]
    #[cfg(windows)]
    fn matches_how_osstr_stores_names() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let units = [b'x' as u16, 0xDBFF, 0x00E9, 0xD83D, 0xDE00];
        let os = OsString::from_wide(&units);
        assert_eq!(wtf8(&units), os.as_encoded_bytes());
    }

    #[test]
    fn damaged_bytes_become_replacement_characters() {
        assert_eq!(to_utf16(&[b'a', 0xFF, b'b']), [0x61, 0xFFFD, 0x62]);
        assert_eq!(to_utf16(&[0xE2, 0x82]), [0xFFFD, 0xFFFD]);
        // An overlong '/' must not decode to '/'.
        assert_eq!(to_utf16(&[0xE0, 0x80, 0xAF]), [0xFFFD]);
    }

    #[test]
    fn folding_matches_queries() {
        let mut folded = Vec::new();
        push_folded_utf16(&mut folded, "ÄBC Σ.TXT".encode_utf16());
        assert_eq!(folded, fold_str("ÄBC Σ.TXT").as_bytes());
        assert_eq!(fold_str("ÄBC Σ.TXT"), "äbc σ.txt");
        let mut folded = Vec::new();
        push_folded_utf16(&mut folded, [b'A' as u16, 0xDC00]);
        assert_eq!(folded, [b'a', 0xED, 0xB0, 0x80]);
        // From WTF-8: the ASCII fast path and the general path agree.
        for name in ["Mixed.Case.TXT", "ÄBC Σ.TXT"] {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            fold_wtf8(name.as_bytes(), &mut a);
            push_folded_utf16(&mut b, name.encode_utf16());
            assert_eq!(a, b);
        }
        let mut lone = Vec::new();
        fold_wtf8(&[b'X', 0xED, 0xB0, 0x80], &mut lone);
        assert_eq!(lone, [b'x', 0xED, 0xB0, 0x80]);
    }
}
