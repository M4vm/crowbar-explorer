//! `file://` URIs, as the Linux desktop writes them in bookmarks, the
//! clipboard and drag and drop: the absolute path with every byte but
//! letters, digits and ``!$&'()*+,-./:=@_~`` escaped as `%XX` (as GLib's
//! `g_filename_to_uri` does).

use std::path::{Path, PathBuf};

/// `file://` and the absolute `path`, escaped; None for a relative path.
pub fn file_uri(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    // Elsewhere (tests on Windows): the path as `/`-separated UTF-8.
    #[cfg(not(unix))]
    let bytes = path.to_str()?.replace('\\', "/").into_bytes();
    let mut uri = String::from("file://");
    for b in bytes {
        if b.is_ascii_alphanumeric() || b"!$&'()*+,-./:=@_~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    Some(uri)
}

/// The path in a local `file://` URI (`file:///p` or `file://localhost/p`);
/// None for other schemes and hosts.
pub fn path_of(uri: &str) -> Option<PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let escaped = rest.as_bytes();
    let mut bytes = Vec::with_capacity(escaped.len());
    let mut i = 0;
    while i < escaped.len() {
        let hex = escaped
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (escaped[i], hex) {
            (b'%', Some(b)) => {
                bytes.push(b);
                i += 3;
            }
            (b, _) => {
                bytes.push(b);
                i += 1;
            }
        }
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(String::from_utf8(bytes).ok()?);
    Some(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn paths_go_there_and_back() {
        let path = Path::new("/home/me/My Stuff/€ #1.txt");
        let uri = file_uri(path).unwrap();
        assert_eq!(uri, "file:///home/me/My%20Stuff/%E2%82%AC%20%231.txt");
        assert_eq!(path_of(&uri).unwrap(), path);
        assert_eq!(path_of("file://localhost/srv").unwrap(), Path::new("/srv"));
        assert_eq!(path_of("sftp://host/x"), None);
        assert_eq!(path_of("file://host/x"), None);
        assert_eq!(file_uri(Path::new("relative")), None);
    }
}
