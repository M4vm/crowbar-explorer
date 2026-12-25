//! Which volumes can be indexed.

/// Roots (`C:\`) of the fixed local drives formatted as NTFS, the ones
/// [`crate::read_volume`] can read. Network, removable, FAT/exFAT and ReFS
/// drives are left out; so are drives that cannot be queried (BitLocker-locked,
/// until they are unlocked).
pub fn fixed_ntfs_volumes() -> Vec<String> {
    other_fixed_ntfs_volumes(&[])
}

/// Those of [`fixed_ntfs_volumes`] that came while running: not in `known`
/// (which are not even asked), and not on USB. Following a volume keeps it
/// open, and Windows does not let the user remove a disk safely then.
pub fn new_fixed_ntfs_volumes(known: &[String]) -> Vec<String> {
    let new = other_fixed_ntfs_volumes(known).into_iter();
    #[cfg(windows)]
    let new = new.filter(|root| !imp::is_on_usb(root));
    new.collect()
}

fn other_fixed_ntfs_volumes(known: &[String]) -> Vec<String> {
    #[cfg(windows)]
    {
        imp::other_fixed_ntfs_volumes(known)
    }
    #[cfg(not(windows))]
    {
        let _ = known;
        Vec::new()
    }
}

#[cfg(windows)]
mod imp {
    use crate::win::{open_volume_for, Owned};
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        BusTypeUsb, GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
    };
    use windows::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceProperty, IOCTL_STORAGE_QUERY_PROPERTY,
        STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    const DRIVE_FIXED: u32 = 3;

    pub fn other_fixed_ntfs_volumes(known: &[String]) -> Vec<String> {
        let known: Vec<Vec<u16>> = known.iter().map(|k| k.encode_utf16().collect()).collect();
        // 26 drives of "X:\" plus NULs fit easily.
        let mut buf = [0u16; 256];
        // SAFETY: the function writes at most `buf.len()` units into `buf`.
        let n = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
        if n == 0 || n > buf.len() {
            return Vec::new();
        }
        buf[..n]
            .split(|&c| c == 0)
            .filter(|root| !root.is_empty() && !known.iter().any(|k| k == root))
            .filter(|root| is_fixed_ntfs(root))
            .filter_map(|root| String::from_utf16(root).ok())
            .collect()
    }

    /// Whether the disk of `root` is on USB; no if it does not say.
    pub fn is_on_usb(root: &str) -> bool {
        // Neither read nor written: only asked about.
        open_volume_for(root, 0, false).is_ok_and(|v| bus_is_usb(&v))
    }

    fn bus_is_usb(volume: &Owned) -> bool {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            ..Default::default()
        };
        let mut about = STORAGE_DEVICE_DESCRIPTOR::default();
        let mut returned = 0u32;
        // SAFETY: both pointers and sizes describe locals that outlive the
        // synchronous call. The strings after the descriptor do not fit and
        // are left out, which is no error for this request.
        let asked = unsafe {
            DeviceIoControl(
                volume.0,
                IOCTL_STORAGE_QUERY_PROPERTY,
                Some(&query as *const _ as *const c_void),
                size_of_val(&query) as u32,
                Some(&mut about as *mut _ as *mut c_void),
                size_of_val(&about) as u32,
                Some(&mut returned),
                None,
            )
        };
        asked.is_ok() && about.BusType == BusTypeUsb
    }

    fn is_fixed_ntfs(root: &[u16]) -> bool {
        let mut z = root.to_vec();
        z.push(0);
        let root = PCWSTR(z.as_ptr());
        // SAFETY: `root` is a NUL-terminated string that outlives both calls;
        // the file-system name is written into `fs`, within its length.
        let fixed = unsafe { GetDriveTypeW(root) } == DRIVE_FIXED;
        let mut fs = [0u16; 32];
        let ok = fixed
            && unsafe { GetVolumeInformationW(root, None, None, None, None, Some(&mut fs)) }
                .is_ok();
        let end = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
        ok && fs[..end] == *"NTFS".encode_utf16().collect::<Vec<_>>()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(windows)]
    fn the_system_drive_is_listed() {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let volumes = super::fixed_ntfs_volumes();
        assert!(
            volumes
                .iter()
                .any(|v| v.eq_ignore_ascii_case(&format!(r"{system}\"))),
            "{volumes:?}"
        );
        assert!(super::new_fixed_ntfs_volumes(&volumes).is_empty());
    }
}
