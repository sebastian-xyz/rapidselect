use std::path::{Path, PathBuf};

/// Strips Windows extended-length verbatim path prefixes (`\\?\` and `\\?\UNC\`)
/// that `std::fs::canonicalize()` produces on Windows.
///
/// Many external apps (including image editors and file pickers) reject `\\?\C:\...` paths,
/// and `notify` emits standard `C:\...` paths without the verbatim prefix.
pub fn strip_windows_verbatim_str(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    raw.to_string()
}

pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            let cleaned = strip_windows_verbatim_str(s);
            if cleaned.len() != s.len() {
                return PathBuf::from(cleaned);
            }
        }
    }
    path
}

/// Canonicalizes `path` and removes Windows `\\?\` verbatim prefixes so paths stay
/// uniform across scanner, watcher, UI, and external tool launches.
pub fn canonicalize_clean(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize().map(strip_verbatim_prefix)
}

pub fn canonicalize_or_self(path: &Path) -> PathBuf {
    canonicalize_clean(path).unwrap_or_else(|_| strip_verbatim_prefix(path.to_path_buf()))
}

/// Produces a normalized lookup key for hash maps/sets.
/// Case-insensitive on Windows and macOS (NTFS / default APFS); exact on Linux.
pub fn path_lookup_key(path: &Path) -> String {
    let clean = canonicalize_or_self(path);
    let s = clean.to_string_lossy();
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        s.to_lowercase()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        s.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_prefixes_cleanly() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Users\Alice\Photos\DSC001.ARW"),
            r"C:\Users\Alice\Photos\DSC001.ARW"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\nas\photos\DSC001.ARW"),
            r"\\nas\photos\DSC001.ARW"
        );
        assert_eq!(
            strip_windows_verbatim_str("/home/alice/Photos/DSC001.ARW"),
            "/home/alice/Photos/DSC001.ARW"
        );
    }
}
