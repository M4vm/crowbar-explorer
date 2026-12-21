//! Which drives are spinning hard disks: they want one reader or writer at
//! a time, not several seeking against each other.

#[cfg(windows)]
use std::path::Component;
use std::path::Path;

/// Whether `root` (a path; only its drive counts) is a drive letter on a disk that
/// reports a seek penalty: a spinning hard disk. False when it cannot be
/// asked (shares, volume GUID paths, other systems).
pub fn is_spinning_root(root: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        match root.components().next() {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => drive_seeks(d),
                _ => false,
            },
            _ => false,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        false
    }
}

/// Asks the volume `\\.\X:` whether its disk incurs a seek penalty. A
/// storage property query needs no access rights, so the volume is opened
/// with none: no admin needed.
#[cfg(windows)]
fn drive_seeks(letter: u8) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
        IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_PROPERTY_QUERY,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    let volume: Vec<u16> = [b'\\', b'\\', b'.', b'\\', letter, b':', 0]
        .iter()
        .map(|&c| u16::from(c))
        .collect();
    // SAFETY: a NUL-terminated path alive across the call; no security
    // attributes or template.
    let opened = unsafe {
        CreateFileW(
            PCWSTR(volume.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    let Ok(handle) = opened else {
        return false;
    };
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut answer = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut returned = 0u32;
    // SAFETY: both buffers are locals of the sizes given, alive across the
    // call; the handle is open and the call is synchronous (no OVERLAPPED).
    let asked = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(std::ptr::from_ref(&query).cast()),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(std::ptr::from_mut(&mut answer).cast()),
            size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            Some(&mut returned),
            None,
        )
    };
    // SAFETY: the handle came from CreateFileW above and is closed once.
    let _ = unsafe { CloseHandle(handle) };
    asked.is_ok()
        && returned as usize >= size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>()
        && answer.IncursSeekPenalty != 0
}

/// The size of the filesystem holding `path` and what this user may still
/// fill (as `df` says it), in bytes. Can hang on a network mount: call it
/// from a background thread.
#[cfg(target_os = "linux")]
pub fn disk_space(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: a NUL-terminated path, and room for the one struct it fills.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: filled in, as the call succeeded.
    let stat = unsafe { stat.assume_init() };
    let block = stat.f_frsize;
    Ok((
        stat.f_blocks.saturating_mul(block),
        stat.f_bavail.saturating_mul(block),
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod space_tests {
    use std::path::Path;

    #[test]
    fn the_root_disk_has_a_size() {
        let (total, free) = super::disk_space(Path::new("/")).unwrap();
        assert!(total > 0 && free <= total, "{free} of {total}");
        assert!(super::disk_space(Path::new("/no/such/crowbar")).is_err());
    }
}
