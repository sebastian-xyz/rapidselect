use anyhow::{Context, Result};
use reqwest::Url;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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

fn write_secret_file_atomic(target: &Path, secret: &str) -> Result<()> {
    let parent = target.parent().context("Invalid secret file directory")?;
    fs::create_dir_all(parent)?;

    let seq = KEY_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".immich-api-key.tmp.{}.{seq}", std::process::id()));

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("Failed to create temp secret file {}", tmp.display()))?;
        file.write_all(secret.as_bytes())?;
        file.sync_all()?;
    }

    #[cfg(not(unix))]
    {
        fs::write(&tmp, secret.as_bytes())
            .with_context(|| format!("Failed to write temp secret file {}", tmp.display()))?;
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

pub fn save_api_key(api_key: &str) -> Result<()> {
    let trimmed = api_key.trim();
    if trimmed.is_empty() {
        return clear_api_key();
    }
    let path = api_key_file_path().context("Could not determine OS config directory")?;
    write_secret_file_atomic(&path, trimmed)
}

pub fn clear_api_key() -> Result<()> {
    let Some(path) = api_key_file_path() else {
        return Ok(());
    };
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("Failed to remove {}", path.display())),
    }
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
}
