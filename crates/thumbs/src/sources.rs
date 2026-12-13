//! Every thumbnail source on Windows, tried in order:
//! 1. WIC, for the picture formats its installed decoders take.
//! 2. Media Foundation, for video.
//! 3. The shell's thumbnail providers (PDFs, Office files, fonts, and
//!    videos Media Foundation could not open), on STA threads with a timeout.
//!
//! Cloud-only files only get what Windows' own thumbnail cache already has.

use crate::shell::Shell;
use crate::{video, wic, Decoder, Error, Image};
use std::path::Path;

#[derive(Default)]
pub struct Sources {
    shell: Shell,
}

impl Decoder for Sources {
    fn decode(&self, path: &Path, edge: u32) -> Result<Image, Error> {
        match wic::Wic.decode(path, edge) {
            Err(Error::Unsupported) => {}
            answer => return answer,
        }
        if video::is_video(path) {
            match video::decode(path, edge) {
                Ok(image) => return Ok(image),
                Err(Error::Cloud) => return Err(Error::Cloud),
                // A codec Media Foundation lacks: the shell may have one.
                Err(_) => {}
            }
        }
        // Checked again here: freed up since the listing, it must not be
        // handed to a provider that would download it.
        wic::check(path)?;
        self.shell.thumbnail(path, edge, false)
    }

    fn cached_only(&self, path: &Path, edge: u32) -> Result<Image, Error> {
        self.shell.thumbnail(path, edge, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        SetFileAttributesW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE,
    };

    fn set_attributes(path: &Path, attrs: u32) {
        let name = wic::wide(path);
        // SAFETY: a NUL-terminated path alive across the call.
        unsafe {
            SetFileAttributesW(
                PCWSTR(name.as_ptr()),
                windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(attrs),
            )
        }
        .unwrap();
    }

    /// Files marked offline after the listing (freed up meanwhile) are not
    /// read by any source, whatever the listing said.
    #[test]
    fn files_freed_up_since_the_listing_are_not_read() {
        let dir = std::env::temp_dir().join(format!("crowbar-sources-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("p.png");
        let px: Vec<u8> = (0..16 * 16).flat_map(|_| [0u8, 0, 255, 255]).collect();
        wic::tests::write_png(&png, 16, 16, &px);
        let clip = dir.join("clip.mp4");
        let has_video = video::tests::write_mp4(&clip, 64, 48, [0, 0, 255]).is_some();
        let doc = dir.join("notes.txt");
        std::fs::write(&doc, b"hello").unwrap();
        let sources = Sources::default();
        assert!(sources.decode(&png, 96).is_ok());
        if has_video {
            assert!(sources.decode(&clip, 96).is_ok());
        }
        for path in [&png, &clip, &doc] {
            if path.exists() {
                set_attributes(path, FILE_ATTRIBUTE_OFFLINE.0);
                assert_eq!(
                    sources.decode(path, 96),
                    Err(Error::Cloud),
                    "{}",
                    path.display()
                );
                set_attributes(path, FILE_ATTRIBUTE_NORMAL.0);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn types_with_no_source_say_so() {
        let dir = std::env::temp_dir().join(format!("crowbar-sources-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.crowbar-unknown");
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(
            Sources::default().decode(&path, 96),
            Err(Error::Unsupported)
        );
        assert_eq!(Sources::default().decode(&dir, 96), Err(Error::Unsupported));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
