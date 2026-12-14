use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::scanner::ViewMode;
use crate::series::config::{SeriesOverrides, ShootingProfile};

const MAX_RECENT_FOLDERS: usize = 8;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecentFolder {
    pub path: String,
    pub last_stem: Option<String>,
    pub last_opened_ms: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct AppSettings {
    pub rapidraw_command: Option<String>,
    pub default_view_mode: ViewMode,
    pub sync_jpg_sidecar: bool,
    pub enable_xmp_sync: bool,
    pub auto_advance: bool,
    pub confirm_delete: bool,
    pub include_subfolders: bool,
    pub language: String,
    pub theme: String,
    pub recent_folders: Vec<RecentFolder>,
    pub immich_url: Option<String>,
    pub immich_allow_invalid_certs: bool,
    pub series_enabled: bool,
    pub shooting_profile: ShootingProfile,
    pub series_overrides: SeriesOverrides,
    pub filmstrip_stack_mode: String,
    pub shooting_profile_asked: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            rapidraw_command: None,
            default_view_mode: ViewMode::SmartPair,
            sync_jpg_sidecar: false,
            enable_xmp_sync: false,
            auto_advance: false,
            confirm_delete: true,
            include_subfolders: false,
            language: "auto".to_string(),
            theme: "dark".to_string(),
            recent_folders: Vec::new(),
            immich_url: None,
            immich_allow_invalid_certs: false,
            series_enabled: true,
            shooting_profile: ShootingProfile::General,
            series_overrides: SeriesOverrides::default(),
            filmstrip_stack_mode: "collapsed".to_string(),
            shooting_profile_asked: false,
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl AppSettings {
    pub fn touch_recent_folder(&mut self, folder_path: &str, last_stem: Option<String>) {
        let existing_stem = self
            .recent_folders
            .iter()
            .find(|r| r.path == folder_path)
            .and_then(|r| r.last_stem.clone());

        self.recent_folders.retain(|r| r.path != folder_path);
        self.recent_folders.insert(
            0,
            RecentFolder {
                path: folder_path.to_string(),
                last_stem: last_stem.or(existing_stem),
                last_opened_ms: now_ms(),
            },
        );
        self.recent_folders.truncate(MAX_RECENT_FOLDERS);
    }
}

fn settings_file_path() -> Option<PathBuf> {
    Some(
        dirs::config_dir()?
            .join("rapidselect")
            .join("settings.json"),
    )
}

fn corrupt_backup_path(path: &Path, unix_secs: u64, attempt: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    if attempt == 0 {
        name.push(format!(".corrupt.{unix_secs}"));
    } else {
        name.push(format!(".corrupt.{unix_secs}.{attempt}"));
    }
    PathBuf::from(name)
}

fn preserve_corrupt_settings_backup(path: &Path, raw_bytes: &[u8]) -> Option<PathBuf> {
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    for attempt in 0..100u32 {
        let candidate = corrupt_backup_path(path, unix_secs, attempt);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(mut file) => {
                if file.write_all(raw_bytes).is_ok() {
                    let _ = file.sync_all();
                    return Some(candidate);
                }
                let _ = fs::remove_file(&candidate);
                return None;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Loads `AppSettings` from `path`, returning `(settings, warning)`.
///
/// - Missing file (`ErrorKind::NotFound`): returns `(AppSettings::default(), None)`.
/// - Unparseable / corrupt file: preserves the original bytes in a non-clobbering
///   `.corrupt.<unix_secs>` backup copy alongside `path`, logs a diagnostic to stderr,
///   and returns `(AppSettings::default(), Some(warning))`.
pub fn load_settings_from_path(path: &Path) -> (AppSettings, Option<String>) {
    let raw_bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (AppSettings::default(), None);
        }
        Err(e) => {
            let warning = format!(
                "Failed to read settings file {} ({e}); loaded defaults.",
                path.display()
            );
            eprintln!("[settings] {warning}");
            return (AppSettings::default(), Some(warning));
        }
    };

    match serde_json::from_slice::<AppSettings>(&raw_bytes) {
        Ok(settings) => (settings, None),
        Err(parse_err) => {
            let warning = match preserve_corrupt_settings_backup(path, &raw_bytes) {
                Some(backup_path) => format!(
                    "Settings file {} is corrupt ({parse_err}); preserved backup at {} and loaded defaults.",
                    path.display(),
                    backup_path.display()
                ),
                None => format!(
                    "Settings file {} is corrupt ({parse_err}); failed to write backup copy and loaded defaults.",
                    path.display()
                ),
            };
            eprintln!("[settings] {warning}");
            (AppSettings::default(), Some(warning))
        }
    }
}

pub fn load_settings() -> AppSettings {
    let Some(path) = settings_file_path() else {
        return AppSettings::default();
    };
    let (settings, _warning) = load_settings_from_path(&path);
    settings
}

pub(crate) fn write_settings_file(path: &Path, settings: &AppSettings) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(settings)?;
    crate::sidecar::rrdata::write_file_atomic_with_mode(path, json.as_bytes(), Some(0o600))?;
    Ok(())
}

pub fn save_settings(settings: &AppSettings) -> Result<()> {
    let path = settings_file_path().context("Could not determine OS config directory")?;
    write_settings_file(&path, settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_recent_folder_deduplicates_preserves_last_stem_and_caps_at_max() {
        let mut settings = AppSettings::default();
        for i in 0..10 {
            settings.touch_recent_folder(&format!("/photos/set_{i}"), Some(format!("IMG_{i}")));
        }
        assert_eq!(settings.recent_folders.len(), MAX_RECENT_FOLDERS);
        assert_eq!(settings.recent_folders[0].path, "/photos/set_9");
        assert_eq!(
            settings.recent_folders[0].last_stem.as_deref(),
            Some("IMG_9")
        );

        // Re-opening an older folder without a new stem moves it to front and keeps previous stem
        settings.touch_recent_folder("/photos/set_5", None);
        assert_eq!(settings.recent_folders.len(), MAX_RECENT_FOLDERS);
        assert_eq!(settings.recent_folders[0].path, "/photos/set_5");
        assert_eq!(
            settings.recent_folders[0].last_stem.as_deref(),
            Some("IMG_5")
        );

        // Updating stem replaces existing stem without duplicating the folder entry
        settings.touch_recent_folder("/photos/set_5", Some("IMG_5_NEW".to_string()));
        assert_eq!(
            settings
                .recent_folders
                .iter()
                .filter(|r| r.path == "/photos/set_5")
                .count(),
            1
        );
        assert_eq!(
            settings.recent_folders[0].last_stem.as_deref(),
            Some("IMG_5_NEW")
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_settings_file_enforces_and_preserves_0600_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SETTINGS_TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_settings_perms_{}_{}",
            std::process::id(),
            SETTINGS_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("settings.json");

        // Brand-new settings.json must be created with 0600 permissions
        let mut settings = AppSettings {
            theme: "light".to_string(),
            ..AppSettings::default()
        };
        write_settings_file(&path, &settings).unwrap();
        let initial_mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            initial_mode, 0o600,
            "new settings.json must be created with 0600 permissions"
        );

        // Overwriting an existing 0600 settings.json must preserve 0600 permissions
        settings.auto_advance = true;
        write_settings_file(&path, &settings).unwrap();
        let replaced_mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            replaced_mode, 0o600,
            "atomic replacement of settings.json must preserve 0600 permissions"
        );

        let loaded: AppSettings =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.theme, "light");
        assert!(loaded.auto_advance);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_settings_from_path_preserves_corrupt_file_and_returns_defaults() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static CORRUPT_TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_settings_corrupt_{}_{}",
            std::process::id(),
            CORRUPT_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        // Missing file returns defaults with no warning and creates no backups
        let (missing_settings, missing_warn) = load_settings_from_path(&path);
        assert!(missing_warn.is_none());
        assert_eq!(missing_settings.theme, AppSettings::default().theme);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

        // Corrupt JSON returns defaults + warning and writes a non-clobbering .corrupt backup
        let corrupt_payload = "{not valid json";
        fs::write(&path, corrupt_payload).unwrap();

        let (loaded, warning) = load_settings_from_path(&path);
        let warning_msg = warning.expect("corrupt settings must return a warning");
        assert!(
            warning_msg.contains("corrupt") && warning_msg.contains(".corrupt."),
            "unexpected warning message: {warning_msg}"
        );
        assert_eq!(loaded.theme, AppSettings::default().theme);
        assert_eq!(loaded.confirm_delete, AppSettings::default().confirm_delete);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            corrupt_payload,
            "original corrupt settings file must not be silently overwritten"
        );

        let backups: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("settings.json.corrupt."))
            })
            .collect();
        assert_eq!(
            backups.len(),
            1,
            "expected exactly one .corrupt backup file"
        );
        assert_eq!(fs::read_to_string(&backups[0]).unwrap(), corrupt_payload);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&backups[0])
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "corrupt settings backup must have 0600 permissions"
            );
        }

        // Loading a second time must not clobber the first backup
        let (_loaded2, warning2) = load_settings_from_path(&path);
        assert!(warning2.is_some());
        let backups_after_second: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("settings.json.corrupt."))
            })
            .collect();
        assert_eq!(
            backups_after_second.len(),
            2,
            "repeated corrupt loads must preserve previous backups without clobbering"
        );
        for backup in &backups_after_second {
            assert_eq!(fs::read_to_string(backup).unwrap(), corrupt_payload);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
