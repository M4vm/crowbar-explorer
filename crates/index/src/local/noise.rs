//! What is left out of "Recent changes" on Linux, and which folders are not
//! worth an inotify watch.

/// Folders at the top of the disk that hold the system's files, not the
/// user's.
const SYSTEM: [&[u8]; 21] = [
    b"afs",
    b"bin",
    b"boot",
    b"dev",
    b"efi",
    b"etc",
    b"lib",
    b"lib64",
    b"lost+found",
    b"nix",
    b"opt",
    b"ostree",
    b"proc",
    b"root",
    b"sbin",
    b"snap",
    b"sys",
    b"sysroot",
    b"tmp",
    b"usr",
    b"var",
];

/// Whether `path` is a system folder or in one. `/run` is one but for
/// `/run/media`, where disks are mounted; `/var/home` holds the users' homes
/// on image-based systems.
pub fn is_system(path: &[u8]) -> bool {
    let mut parts = path.split(|&b| b == b'/').filter(|p| !p.is_empty());
    match (parts.next(), parts.next()) {
        (Some(b"run"), second) => second.is_some_and(|s| s != b"media"),
        (Some(b"var"), Some(b"home")) => false,
        (Some(top), _) => SYSTEM.contains(&top),
        (None, _) => false,
    }
}

/// Folders programs write to all the time, and build output: changes there
/// are not the user's own, and there are very many of them.
pub fn is_busy_folder(name: &[u8]) -> bool {
    const BUSY: [&[u8]; 21] = [
        b".cache",
        b".git",
        b".hg",
        b".svn",
        b".mozilla",
        b".thunderbird",
        b".cargo",
        b".rustup",
        b".npm",
        b".gradle",
        b".m2",
        b".venv",
        b"google-chrome",
        b"chromium",
        b"BraveSoftware",
        b"Cache",
        b"Code Cache",
        b"node_modules",
        b"target",
        b"obj",
        b"__pycache__",
    ];
    BUSY.contains(&name)
}

/// Whether changes in the folder `path` are left out: system folders,
/// folders whose name starts with a dot or `snap` (programs' own data), and
/// build output.
pub fn is_noise_folder(path: &[u8]) -> bool {
    is_system(path)
        || path
            .split(|&b| b == b'/')
            .any(|p| p.starts_with(b".") || p == b"snap" || is_busy_folder(p))
}

/// Whether the file name is one of a hidden, temporary, lock, log or backup
/// file.
pub fn is_noise_name(name: &[u8]) -> bool {
    const ENDINGS: [&[u8]; 17] = [
        b"~",
        b".tmp",
        b".temp",
        b".log",
        b".lock",
        b".lck",
        b".pid",
        b".swp",
        b".swx",
        b".db-journal",
        b".db-wal",
        b".db-shm",
        b".sqlite-wal",
        b".sqlite-shm",
        b".ldb",
        b".crdownload",
        b".part",
    ];
    if name.starts_with(b".") || name.starts_with(b"~") || name.starts_with(b"#") {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    ENDINGS.iter().any(|e| lower.ends_with(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(path: &str) -> bool {
        let (folder, name) = path.rsplit_once('/').unwrap();
        is_noise_folder(folder.as_bytes()) || is_noise_name(name.as_bytes())
    }

    #[test]
    fn programs_own_changes_are_noise() {
        for path in [
            "/usr/lib/x.so",
            "/var/log/messages",
            "/etc/fstab",
            "/run/user/1000/x",
            "/home/me/.cache/thumbnails/a.png",
            "/home/me/.mozilla/firefox/p/places.sqlite",
            "/home/me/.config/app/settings.json",
            "/home/me/snap/firefox/common/x",
            "/home/me/src/app/.git/index",
            "/home/me/src/app/target/release/app",
            "/home/me/src/site/node_modules/a/index.js",
            "/home/me/notes.txt~",
            "/home/me/.notes.txt.swp",
            "/home/me/film.mkv.part",
            "/home/me/server.LOG",
        ] {
            assert!(noise(path), "{path}");
        }
        for path in [
            "/home/me/Documents/report.odt",
            "/var/home/me/report.odt",
            "/home/me/src/app/src/main.rs",
            "/home/me/targets/list.txt",
            "/run/media/me/Disk/film.mkv",
            "/mnt/data/usr/list.txt",
            "/data/x.txt",
        ] {
            assert!(!noise(path), "{path}");
        }
    }
}
