use std::path::{Path, PathBuf};

/// Strips Windows extended-length verbatim prefixes for drive paths (`\\?\C:\...`, `\\?\C:`)
/// and UNC shares (`\\?\UNC\<server>\<share>...`) that `std::fs::canonicalize()` produces on Windows.
///
/// Other verbatim namespace paths (such as `\\?\Volume{GUID}\...`, `\\?\GLOBALROOT\...`,
/// or `\\?\PhysicalDrive0`) are preserved unchanged because stripping `\\?\` from them
/// produces an invalid path.
///
/// Many external apps (including image editors and file pickers) reject `\\?\C:\...` paths,
/// and `notify` emits standard `C:\...` paths without the verbatim prefix.
pub fn strip_windows_verbatim_str(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\")
        && !unc.is_empty()
    {
        return format!(r"\\{unc}");
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return rest.to_string();
        }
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

/// Converts `path` to a UTF-8 `String` strictly, returning an error if it contains invalid UTF-8
/// instead of lossily replacing bytes with U+FFFD (RS-036).
pub fn path_to_utf8_strict(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("Path contains invalid UTF-8: {}", path.display()))
}

/// Returns true only when `path` exists as a regular file and is NOT a symlink or directory.
pub fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// Produces a normalized lookup key for hash maps/sets.
/// Canonicalized paths preserve real on-disk casing on Unix (Linux and macOS, supporting
/// case-sensitive APFS volumes without unsafe blanket case-folding); case-insensitive on Windows.
pub fn path_lookup_key(path: &Path) -> String {
    let clean = canonicalize_or_self(path);
    let s = clean.to_string_lossy();
    #[cfg(target_os = "windows")]
    {
        s.to_lowercase()
    }
    #[cfg(not(target_os = "windows"))]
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

    #[test]
    fn strip_windows_verbatim_preserves_volume_guid_and_device_paths() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Users\Alice\DSC001.ARW"),
            r"C:\Users\Alice\DSC001.ARW"
        );
        assert_eq!(strip_windows_verbatim_str(r"\\?\C:"), r"C:");
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\a.arw"),
            r"\\server\share\a.arw"
        );
        assert_eq!(strip_windows_verbatim_str(r"\\?\UNC\"), r"\\?\UNC\");

        let volume_guid = r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\Photos\a.arw";
        assert_eq!(strip_windows_verbatim_str(volume_guid), volume_guid);

        let globalroot = r"\\?\GLOBALROOT\Device\HarddiskVolume1\a.arw";
        assert_eq!(strip_windows_verbatim_str(globalroot), globalroot);

        let physical_drive = r"\\?\PhysicalDrive0";
        assert_eq!(strip_windows_verbatim_str(physical_drive), physical_drive);
    }

    #[test]
    fn path_to_utf8_strict_accepts_valid_utf8() {
        let p = Path::new("/photos/img_\u{FFFD}.ARW");
        assert_eq!(path_to_utf8_strict(p).unwrap(), "/photos/img_\u{FFFD}.ARW");
    }

    #[cfg(unix)]
    #[test]
    fn path_to_utf8_strict_rejects_invalid_utf8() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let bad = PathBuf::from(OsString::from_vec(b"/photos/img_\xff.ARW".to_vec()));
        let err = path_to_utf8_strict(&bad).unwrap_err();
        assert!(err.contains("invalid UTF-8"));
    }
}
