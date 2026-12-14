use anyhow::{Context, Result};
use reqwest::Url;
use serde::Serialize;
use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const KEY_TMP_PREFIX: &str = ".immich-api-key.tmp.";
static KEY_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichConfigStatus {
    pub server_url: String,
    pub allow_invalid_certs: bool,
    pub has_api_key: bool,
    pub api_key_preview: Option<String>,
    pub configured: bool,
}

fn api_key_file_path() -> Option<PathBuf> {
    Some(
        dirs::config_dir()?
            .join("rapidselect")
            .join("immich-api-key"),
    )
}

/// Strictly parses and normalizes an Immich server base URL via `reqwest::Url`.
/// Rejects non-http(s) schemes, embedded credentials, query strings, fragments, and missing hosts,
/// and strips accidental trailing `/` or `/api` suffixes.
pub fn normalize_server_url(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Please enter an Immich server URL.".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        "Invalid Immich server URL (format: https://host or http://ip:2283).".to_string()
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Immich server URL must start with http:// or https://.".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("Invalid Immich server URL (missing host).".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Server URL must not contain embedded credentials.".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Server URL must not contain query parameters or fragments.".to_string());
    }

    let cleaned = parsed.as_str().trim_end_matches('/');
    let base = cleaned
        .strip_suffix("/api")
        .unwrap_or(cleaned)
        .trim_end_matches('/');
    Ok(base.to_string())
}

fn is_loopback_host(url: &Url) -> bool {
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// Returns `true` when `url` targets loopback, a `.local`/`.lan` host, or an RFC 1918 / ULA /
/// link-local private network address (RS-081).
pub fn is_local_or_private_host(url: &Url) -> bool {
    if is_loopback_host(url) {
        return true;
    }
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let lower = host.to_ascii_lowercase();
    if lower.ends_with(".local") || lower.ends_with(".lan") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_private() || v4.is_link_local() || v4.is_loopback();
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
            let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
            v6.is_loopback() || is_ula || is_link_local
        }
        Err(_) => false,
    }
}

/// Returns `true` when `raw` uses plaintext `http://` to any non-loopback host (RS-081).
pub fn is_insecure_http_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    parsed.scheme() == "http" && !is_loopback_host(&parsed)
}

/// Returns `true` when `raw` uses plaintext `http://` to a remote (non-local, non-private) host
/// where sending the Immich API key unencrypted traverses untrusted networks (RS-081).
pub fn is_plaintext_remote_http(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    parsed.scheme() == "http" && !is_local_or_private_host(&parsed)
}

pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() >= 8 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("••••{tail}")
    } else {
        "••••".to_string()
    }
}

pub fn load_api_key() -> Option<String> {
    let path = api_key_file_path()?;
    let content = fs::read_to_string(path).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn write_secret_file_atomic_with<F>(target: &Path, write_body: F) -> Result<()>
where
    F: FnOnce(&mut fs::File) -> std::io::Result<()>,
{
    let parent = target.parent().context("Invalid secret file directory")?;
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }

    if let Ok(meta) = fs::symlink_metadata(target)
        && meta.file_type().is_symlink()
    {
        anyhow::bail!(
            "Refusing to overwrite symlink secret file at {}",
            target.display()
        );
    }

    let seq = KEY_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!("{KEY_TMP_PREFIX}{}.{seq}", std::process::id()));

    let mut open_opts = fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }

    let mut file = open_opts
        .open(&tmp)
        .with_context(|| format!("Failed to create temp secret file {}", tmp.display()))?;

    let write_res = write_body(&mut file).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| {
            format!("Failed to write or sync temp secret file {}", tmp.display())
        });
    }

    if let Ok(meta) = fs::symlink_metadata(target)
        && meta.file_type().is_symlink()
    {
        let _ = fs::remove_file(&tmp);
        anyhow::bail!(
            "Refusing to overwrite symlink secret file at {}",
            target.display()
        );
    }

    // Retry briefly on PermissionDenied (e.g. transient Windows Defender read locks)
    let mut last_err = None;
    for attempt in 0..5u32 {
        match fs::rename(&tmp, target) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 4 => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(10u64 << attempt));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }

    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap()).with_context(|| format!("Failed to replace {}", target.display()))
}

fn write_secret_file_atomic(target: &Path, secret: &str) -> Result<()> {
    write_secret_file_atomic_with(target, |file| file.write_all(secret.as_bytes()))
}

pub fn save_api_key(api_key: &str) -> Result<()> {
    let trimmed = api_key.trim();
    if trimmed.is_empty() {
        return clear_api_key();
    }
    let path = api_key_file_path().context("Could not determine OS config directory")?;
    write_secret_file_atomic(&path, trimmed)
}

/// Removes the API key file at `target` and sweeps any orphaned `.immich-api-key.tmp.*` temp files
/// in the same directory so no secret fragments survive clearing (RS-081).
pub fn clear_api_key_at(target: &Path) -> Result<()> {
    let remove_target_res = match fs::remove_file(target) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("Failed to remove {}", target.display())),
    };

    if let Some(parent) = target.parent()
        && let Ok(entries) = fs::read_dir(parent)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(KEY_TMP_PREFIX) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    remove_target_res
}

pub fn clear_api_key() -> Result<()> {
    let Some(path) = api_key_file_path() else {
        return Ok(());
    };
    clear_api_key_at(&path)
}

pub fn config_status(server_url: Option<&str>, allow_invalid_certs: bool) -> ImmichConfigStatus {
    let url = server_url.unwrap_or_default().trim().to_string();
    let key = load_api_key();
    let has_api_key = key.is_some();
    let api_key_preview = key.as_deref().map(mask_api_key);
    let configured = !url.is_empty() && has_api_key && normalize_server_url(&url).is_ok();
    ImmichConfigStatus {
        server_url: url,
        allow_invalid_certs,
        has_api_key,
        api_key_preview,
        configured,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_valid_immich_urls_and_rejects_malformed() {
        assert_eq!(
            normalize_server_url("https://photos.example.com/").unwrap(),
            "https://photos.example.com"
        );
        assert_eq!(
            normalize_server_url("http://192.168.1.10:2283/api/").unwrap(),
            "http://192.168.1.10:2283"
        );
        assert_eq!(
            normalize_server_url("https://nas.local/immich/api").unwrap(),
            "https://nas.local/immich"
        );
        assert!(normalize_server_url("photos.example.com").is_err());
        assert!(normalize_server_url("ftp://photos.example.com").is_err());
        assert!(normalize_server_url("https://user:pass@photos.example.com").is_err());
        assert!(normalize_server_url("https://photos.example.com?foo=1").is_err());
        assert!(normalize_server_url("https://photos.example.com#frag").is_err());
        assert!(normalize_server_url("https://").is_err());
        assert!(normalize_server_url("   ").is_err());
    }

    #[test]
    fn masks_api_keys_safely() {
        assert_eq!(mask_api_key("immich_secret_key_9f2a"), "••••9f2a");
        assert_eq!(mask_api_key("short"), "••••");
    }

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_config_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_immich_cfg_{tag}_{}_{}",
            std::process::id(),
            TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_secret_file_atomic_enforces_restrictive_mode_and_rejects_symlinks() {
        let dir = temp_config_dir("mode_symlink");
        let target = dir.join("immich-api-key");

        write_secret_file_atomic(&target, "super-secret-token").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "super-secret-token");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                file_mode, 0o600,
                "secret file must be owner read/write only"
            );
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "secret parent directory should be 0o700");

            // Symlink target must be rejected without modifying the linked file
            let outside = dir.join("outside.txt");
            fs::write(&outside, "untouched").unwrap();
            let symlink_target = dir.join("symlink-key");
            std::os::unix::fs::symlink(&outside, &symlink_target).unwrap();
            assert!(write_secret_file_atomic(&symlink_target, "overwrite").is_err());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_secret_file_atomic_removes_temp_file_on_write_failure() {
        let dir = temp_config_dir("write_fail");
        let target = dir.join("immich-api-key");

        let err = write_secret_file_atomic_with(&target, |file| {
            file.write_all(b"partial-secret")?;
            Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "simulated disk full",
            ))
        })
        .unwrap_err();
        assert!(err.to_string().contains("Failed to write or sync"));
        assert!(!target.exists());

        let leftovers: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(KEY_TMP_PREFIX))
            .collect();
        assert!(
            leftovers.is_empty(),
            "failed write must not leave secret temp files behind: {leftovers:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_api_key_at_removes_target_and_stale_temp_files() {
        let dir = temp_config_dir("clear_sweep");
        let target = dir.join("immich-api-key");
        let stale_1 = dir.join(format!("{KEY_TMP_PREFIX}12345.0"));
        let stale_2 = dir.join(format!("{KEY_TMP_PREFIX}99999.7"));
        let unrelated = dir.join("settings.json");

        fs::write(&target, "secret").unwrap();
        fs::write(&stale_1, "orphan-1").unwrap();
        fs::write(&stale_2, "orphan-2").unwrap();
        fs::write(&unrelated, "{}").unwrap();

        clear_api_key_at(&target).unwrap();

        assert!(!target.exists());
        assert!(!stale_1.exists());
        assert!(!stale_2.exists());
        assert!(unrelated.exists(), "unrelated files must remain untouched");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_insecure_http_and_plaintext_remote_urls() {
        assert!(!is_insecure_http_url("https://immich.example.com"));
        assert!(!is_plaintext_remote_http("https://immich.example.com"));

        assert!(!is_insecure_http_url("http://localhost:2283"));
        assert!(!is_plaintext_remote_http("http://localhost:2283"));
        assert!(!is_insecure_http_url("http://127.0.0.1:2283"));
        assert!(!is_plaintext_remote_http("http://127.0.0.1:2283"));
        assert!(!is_insecure_http_url("http://[::1]:2283"));
        assert!(!is_plaintext_remote_http("http://[::1]:2283"));

        // Private LAN HTTP: insecure (unencrypted on LAN) but local/private
        assert!(is_insecure_http_url("http://192.168.1.5:2283"));
        assert!(!is_plaintext_remote_http("http://192.168.1.5:2283"));
        assert!(is_insecure_http_url("http://10.0.0.8:2283"));
        assert!(!is_plaintext_remote_http("http://10.0.0.8:2283"));
        assert!(is_insecure_http_url("http://nas.local:2283"));
        assert!(!is_plaintext_remote_http("http://nas.local:2283"));
        assert!(is_insecure_http_url("http://[fc00::1]:2283"));
        assert!(!is_plaintext_remote_http("http://[fc00::1]:2283"));

        // Public / remote plaintext HTTP: both insecure and remote plaintext
        assert!(is_insecure_http_url("http://immich.example.com"));
        assert!(is_plaintext_remote_http("http://immich.example.com"));
        assert!(is_insecure_http_url("http://[2001:db8::1]:2283"));
        assert!(is_plaintext_remote_http("http://[2001:db8::1]:2283"));
    }
}
