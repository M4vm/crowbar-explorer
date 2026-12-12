//! Which volumes can be indexed.

/// Roots (`C:\`) of the fixed local drives formatted as NTFS, the ones
/// [`crate::read_volume`] can read. Network, removable, FAT/exFAT and ReFS
/// drives are left out; so are drives that cannot be queried (BitLocker-locked).
pub fn fixed_ntfs_volumes() -> Vec<String> {
    #[cfg(windows)]
    {
        imp::fixed_ntfs_volumes()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(windows)]
mod imp {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
    };

    const DRIVE_FIXED: u32 = 3;

    pub fn fixed_ntfs_volumes() -> Vec<String> {
        // 26 drives of "X:\" plus NULs fit easily.
        let mut buf = [0u16; 256];
        // SAFETY: the function writes at most `buf.len()` units into `buf`.
        let n = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
        if n == 0 || n > buf.len() {
            return Vec::new();
        }
        buf[..n]
            .split(|&c| c == 0)
            .filter(|root| !root.is_empty())
            .filter(|root| is_fixed_ntfs(root))
            .filter_map(|root| String::from_utf16(root).ok())
            .collect()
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
    }
}
