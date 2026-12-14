//! Reading a whole volume's names from the MFT with `FSCTL_ENUM_USN_DATA`.

use crate::store::VolumeIndex;
use std::io;

/// Output buffer for each `FSCTL_ENUM_USN_DATA` call. Larger buffers are no
/// faster: 64 KB, 256 KB and 1 MB read C: (2.37M records) in 5.1 s each, 88%
/// of it inside the call (docs/BENCHMARKS.md).
pub const DEFAULT_BUFFER: usize = 64 << 10;

/// Reads every file and folder of the NTFS volume at `root` (`C:\`), with
/// `buffer` bytes per call. Needs administrator rights: without them it fails
/// with `PermissionDenied`.
///
/// The index records where the change journal stood, so changes made while
/// it was read can be applied afterwards.
pub fn read_volume(root: &str, buffer: usize) -> io::Result<VolumeIndex> {
    #[cfg(windows)]
    {
        imp::read_volume(root, buffer)
    }
    #[cfg(not(windows))]
    {
        let _ = (root, buffer);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "reading the MFT needs Windows",
        ))
    }
}

/// [`read_volume`] with every file's size filled in (see [`crate::sizes`]).
/// If sizes cannot be read the index is still returned, without them.
pub fn read_volume_sized(root: &str) -> io::Result<VolumeIndex> {
    let mut ix = read_volume(root, DEFAULT_BUFFER)?;
    let _ = crate::sizes::fill(&mut ix);
    Ok(ix)
}

#[cfg(windows)]
mod imp {
    use crate::record::enum_buffer;
    use crate::store::{Builder, JournalPos, VolumeIndex};
    use crate::win::{as_bytes, open_volume, query_journal, win_err, Owned};
    use std::ffi::c_void;
    use std::io;
    use windows::Win32::System::Ioctl::{FSCTL_ENUM_USN_DATA, MFT_ENUM_DATA_V1};
    use windows::Win32::System::IO::DeviceIoControl;

    const ERROR_HANDLE_EOF: i32 = 38;
    const ERROR_JOURNAL_NOT_ACTIVE: i32 = 1179;

    pub fn read_volume(root: &str, buffer: usize) -> io::Result<VolumeIndex> {
        let volume = open_volume(root, false)?;
        let journal = query_journal(&volume).map_err(|e| {
            if e.raw_os_error() == Some(ERROR_JOURNAL_NOT_ACTIVE) {
                io::Error::new(e.kind(), format!("the change journal is off on {root}"))
            } else {
                e
            }
        })?;
        let mut builder = Builder::new(root);
        let mut input = MFT_ENUM_DATA_V1 {
            StartFileReferenceNumber: 0,
            LowUsn: 0,
            HighUsn: journal.NextUsn,
            MinMajorVersion: 2,
            MaxMajorVersion: 3,
        };
        // u64 elements keep the buffer 8-byte aligned, as USN records are.
        let mut buf = vec![0u64; buffer.max(4096) / 8];
        while let Some(bytes) = enum_usn_data(&volume, &input, &mut buf)? {
            let (next, records) = enum_buffer(bytes)?;
            for record in records {
                let r = record?;
                builder.add(r.frn, r.parent, r.attributes, r.name_units())?;
            }
            if next == input.StartFileReferenceNumber {
                break; // No progress: stop rather than loop forever.
            }
            input.StartFileReferenceNumber = next;
        }
        Ok(builder.finish(JournalPos {
            id: journal.UsnJournalID,
            next_usn: journal.NextUsn,
        }))
    }

    /// One `FSCTL_ENUM_USN_DATA` call: the bytes it returned, or `None` at the
    /// end of the MFT.
    fn enum_usn_data<'a>(
        volume: &Owned,
        input: &MFT_ENUM_DATA_V1,
        buf: &'a mut [u64],
    ) -> io::Result<Option<&'a [u8]>> {
        let mut returned = 0u32;
        let size = u32::try_from(size_of_val(buf)).unwrap_or(!7);
        // SAFETY: input and output pointers and sizes describe `input` and
        // `buf`, both alive across the synchronous call.
        let result = unsafe {
            DeviceIoControl(
                volume.0,
                FSCTL_ENUM_USN_DATA,
                Some(input as *const _ as *const c_void),
                size_of::<MFT_ENUM_DATA_V1>() as u32,
                Some(buf.as_mut_ptr() as *mut c_void),
                size,
                Some(&mut returned),
                None,
            )
        };
        match result.map_err(win_err) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF) => return Ok(None),
            Err(e) => return Err(e),
        }
        let bytes = as_bytes(buf);
        Ok(Some(&bytes[..(returned as usize).min(bytes.len())]))
    }
}

#[cfg(test)]
mod tests {
    /// Reads the whole system drive, so it is opt-in:
    /// `cargo test -p crowbar-index -- --ignored` (elevated, or it checks the
    /// error instead).
    #[test]
    #[cfg(windows)]
    #[ignore = "reads the whole system drive"]
    fn reads_the_system_drive() {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let ix = match super::read_volume(&format!(r"{system}\"), super::DEFAULT_BUFFER) {
            Err(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
                return;
            }
            Ok(ix) => ix,
        };
        assert!(ix.len() > 10_000, "{} records", ix.len());
        let windows = std::path::PathBuf::from(format!(r"{system}\Windows"));
        assert!(
            ix.slots()
                .any(|s| ix.path(s).is_some_and(|p| p.eq(&windows))),
            "no {windows:?}"
        );
    }

    #[test]
    fn bad_roots_are_refused() {
        for root in ["", "C", r"\\server\share", r"C:\Windows", "1:"] {
            assert!(super::read_volume(root, 4096).is_err(), "{root:?}");
        }
    }
}
