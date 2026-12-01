use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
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

pub fn load_settings() -> AppSettings {
    let Some(path) = settings_file_path() else {
        return AppSettings::default();
    };
    let Ok(content) = fs::read_to_string(&path) else {
        return AppSettings::default();
    };
    serde_json::from_str(&content).unwrap_or_default()
}

pub fn save_settings(settings: &AppSettings) -> Result<()> {
    let path = settings_file_path().context("Could not determine OS config directory")?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(settings)?;
    crate::sidecar::rrdata::write_file_atomic(&path, json.as_bytes())?;
    Ok(())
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
}
