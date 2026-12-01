use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

pub const COLOR_TAG_PREFIX: &str = "color:";
pub const SERIES_TAG_PREFIX: &str = "series:";
pub const VALID_COLORS: &[&str] = &["red", "yellow", "green", "blue", "purple"];
pub const VALID_SERIES_KINDS: &[&str] = &["hdr", "stack", "pano"];

const LOCK_STRIPE_COUNT: usize = 64;
static LOCK_STRIPES: OnceLock<Vec<Mutex<()>>> = OnceLock::new();
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn lock_path(path: &Path) -> MutexGuard<'static, ()> {
    let stripes =
        LOCK_STRIPES.get_or_init(|| (0..LOCK_STRIPE_COUNT).map(|_| Mutex::new(())).collect());
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    let idx = (hasher.finish() as usize) % LOCK_STRIPE_COUNT;
    stripes[idx].lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageFlag {
    Pick,
    Reject,
}

fn deserialize_image_flag<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<ImageFlag>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).unwrap_or(None))
}

fn deserialize_rating<'de, D>(deserializer: D) -> std::result::Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    match val {
        Value::Number(n) => Ok(n.as_u64().unwrap_or(0).min(5) as u8),
        _ => Ok(0),
    }
}

/// RapidRAW-compatible `.rrdata` sidecar structure.
///
/// Unknown fields (such as RapidReady editorial/date fields) are preserved verbatim
/// through `extra`, and existing `adjustments`/`exif`/`tags` are never dropped.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct ImageMetadata {
    pub version: u32,
    #[serde(default, deserialize_with = "deserialize_rating")]
    pub rating: u8,
    #[serde(
        default,
        deserialize_with = "deserialize_image_flag",
        skip_serializing_if = "Option::is_none"
    )]
    pub flag: Option<ImageFlag>,
    pub adjustments: Value,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exif: Option<HashMap<String, String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for ImageMetadata {
    fn default() -> Self {
        Self {
            version: 1,
            rating: 0,
            flag: None,
            adjustments: Value::Null,
            tags: None,
            exif: None,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SidecarSummary {
    pub flag: Option<ImageFlag>,
    pub rating: u8,
    pub color_label: Option<String>,
    pub has_edits: bool,
    #[serde(default)]
    pub series_tags: Vec<String>,
}

impl ImageMetadata {
    pub fn has_edits(&self) -> bool {
        match &self.adjustments {
            Value::Null => false,
            Value::Object(map) => !map.is_empty(),
            _ => true,
        }
    }

    /// True only when the metadata contains strictly zero data beyond default culling fields.
    /// Pre-existing fields like `"adjustments": {}`, `"tags": []`, `"exif": {}`, or `version != 1`
    /// return `false` so external sidecars are never mistakenly treated as empty.
    pub fn is_strictly_empty(&self) -> bool {
        self.version == 1
            && self.rating == 0
            && self.flag.is_none()
            && self.adjustments.is_null()
            && self.tags.is_none()
            && self.exif.is_none()
            && self.extra.is_empty()
    }

    pub fn summary(&self) -> SidecarSummary {
        SidecarSummary {
            flag: self.flag,
            rating: self.rating.min(5),
            color_label: get_color_label(self),
            has_edits: self.has_edits(),
            series_tags: get_series_tags(self),
        }
    }
}

/// Returns RapidRAW's canonical sidecar path: `<filename>.<ext>.rrdata`.
pub fn get_sidecar_path(image_path: &Path) -> PathBuf {
    let mut name = image_path.file_name().unwrap_or_default().to_os_string();
    name.push(".rrdata");
    image_path.with_file_name(name)
}

/// Parses a `.rrdata` filename into `(image_file_name, Option<virtual_copy_hex_id>)`,
/// matching RapidRAW's `parse_sidecar_name` convention.
pub fn parse_sidecar_name(file_name: &str) -> Option<(&str, Option<&str>)> {
    let base = file_name.strip_suffix(".rrdata")?;
    if base.len() >= 7 && base.as_bytes()[base.len() - 7] == b'.' {
        let id = &base[base.len() - 6..];
        if id.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            return Some((&base[..base.len() - 7], Some(id)));
        }
    }
    Some((base, None))
}

/// Finds all RapidRAW virtual-copy sidecars (`<filename>.<ext>.<6-hex>.rrdata`) for `image_path`.
pub fn find_virtual_copy_sidecars(image_path: &Path) -> Vec<(PathBuf, String)> {
    let Some(parent) = image_path.parent() else {
        return Vec::new();
    };
    let Some(target_name) = image_path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(parent) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some((base, Some(vc_id))) = parse_sidecar_name(name)
            && base == target_name
            && path.is_file()
        {
            let vc_owned = vc_id.to_string();
            out.push((path, vc_owned));
        }
    }
    out
}

pub fn get_color_label(meta: &ImageMetadata) -> Option<String> {
    meta.tags.as_ref()?.iter().find_map(|tag| {
        tag.strip_prefix(COLOR_TAG_PREFIX)
            .map(|c| c.to_ascii_lowercase())
    })
}

pub fn set_color_label(meta: &mut ImageMetadata, color: Option<&str>) {
    let normalized = color
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| VALID_COLORS.contains(&c.as_str()));

    if normalized.is_none() {
        if let Some(tags) = meta.tags.as_mut() {
            let had_color = tags.iter().any(|t| t.starts_with(COLOR_TAG_PREFIX));
            if !had_color {
                return;
            }
            tags.retain(|t| !t.starts_with(COLOR_TAG_PREFIX));
            if tags.is_empty() {
                meta.tags = None;
            }
        }
        return;
    }

    let mut tags = meta.tags.take().unwrap_or_default();
    tags.retain(|t| !t.starts_with(COLOR_TAG_PREFIX));
    if let Some(c) = normalized {
        tags.push(format!("{COLOR_TAG_PREFIX}{c}"));
    }
    meta.tags = Some(tags);
}

/// Parses a RapidSelect/RapidRAW series tag (`series:<kind>:<id>`).
pub fn parse_series_tag(tag: &str) -> Option<(&str, &str)> {
    let rest = tag.strip_prefix(SERIES_TAG_PREFIX)?;
    let (kind, id) = rest.split_once(':')?;
    if !VALID_SERIES_KINDS.contains(&kind) || id.is_empty() {
        return None;
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some((kind, id))
}

/// Extracts all valid `series:*` tags from an `.rrdata` sidecar (sorted, deduplicated).
pub fn get_series_tags(meta: &ImageMetadata) -> Vec<String> {
    let Some(tags) = meta.tags.as_ref() else {
        return Vec::new();
    };
    let mut out: Vec<String> = tags
        .iter()
        .filter(|t| parse_series_tag(t).is_some())
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Adds a `series:<kind>:<id>` tag to `meta`, enforcing at most one tag per `kind`
/// while allowing different kinds (e.g. `hdr` + `pano`) to coexist on the same image.
pub fn set_series_tag(meta: &mut ImageMetadata, tag: &str) -> bool {
    let Some((kind, _id)) = parse_series_tag(tag) else {
        return false;
    };
    let kind_prefix = format!("{SERIES_TAG_PREFIX}{kind}:");
    let mut tags = meta.tags.take().unwrap_or_default();
    tags.retain(|t| !t.starts_with(&kind_prefix));
    tags.push(tag.to_string());
    meta.tags = Some(tags);
    true
}

/// Removes a specific `series:<kind>:<id>` tag from `meta` without disturbing unrelated tags
/// or pre-existing empty tag arrays when the tag was absent.
pub fn remove_series_tag(meta: &mut ImageMetadata, tag: &str) {
    if let Some(tags) = meta.tags.as_mut() {
        let before = tags.len();
        tags.retain(|t| t != tag);
        if tags.len() != before && tags.is_empty() {
            meta.tags = None;
        }
    }
}

pub fn read_sidecar(sidecar_path: &Path) -> Result<Option<ImageMetadata>> {
    match fs::read_to_string(sidecar_path) {
        Ok(content) => {
            let meta: ImageMetadata = serde_json::from_str(&content)
                .with_context(|| format!("Failed to parse sidecar {}", sidecar_path.display()))?;
            Ok(Some(meta))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            Err(e).with_context(|| format!("Failed to read sidecar {}", sidecar_path.display()))
        }
    }
}

pub fn load_sidecar_summary(image_path: &Path) -> SidecarSummary {
    let sidecar_path = get_sidecar_path(image_path);
    match read_sidecar(&sidecar_path) {
        Ok(Some(meta)) => meta.summary(),
        _ => SidecarSummary::default(),
    }
}

pub(crate) fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sidecar");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    fs::write(&tmp_path, bytes)
        .with_context(|| format!("Failed to write temp file {}", tmp_path.display()))?;

    // Retry briefly on PermissionDenied (e.g. transient Windows Defender / Explorer read locks)
    let mut last_err = None;
    for attempt in 0..5u32 {
        match fs::rename(&tmp_path, target) {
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

    let _ = fs::remove_file(&tmp_path);
    Err(last_err.unwrap())
        .with_context(|| format!("Failed to atomically replace {}", target.display()))
}

pub fn update_sidecar<F>(image_path: &Path, mutate: F) -> Result<SidecarSummary>
where
    F: FnOnce(&mut ImageMetadata),
{
    let sidecar_path = get_sidecar_path(image_path);
    let _guard = lock_path(&sidecar_path);

    let existing_meta = read_sidecar(&sidecar_path)?;
    let existed = existing_meta.is_some();
    let mut meta = existing_meta.unwrap_or_default();

    mutate(&mut meta);

    // Avoid creating a brand-new empty file on disk.
    // Never delete a pre-existing sidecar unless it has strictly default/null fields (no edits, no {}, no [], no version>1).
    if meta.is_strictly_empty() {
        if !existed {
            return Ok(meta.summary());
        }
        let _ = fs::remove_file(&sidecar_path);
        return Ok(meta.summary());
    }

    let json = serde_json::to_string_pretty(&meta).context("Failed to serialize .rrdata JSON")?;
    write_file_atomic(&sidecar_path, json.as_bytes())?;
    Ok(meta.summary())
}

pub fn update_flag(image_path: &Path, flag: Option<ImageFlag>) -> Result<SidecarSummary> {
    update_sidecar(image_path, |meta| {
        meta.flag = flag;
    })
}

pub fn update_rating(image_path: &Path, rating: u8) -> Result<SidecarSummary> {
    update_sidecar(image_path, |meta| {
        meta.rating = rating.min(5);
    })
}

pub fn update_color_label(image_path: &Path, color: Option<&str>) -> Result<SidecarSummary> {
    update_sidecar(image_path, |meta| {
        set_color_label(meta, color);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_test_{name}_{}_{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sidecar_path_matches_rapidraw_convention() {
        let p = PathBuf::from("/photos/DSC04512.ARW");
        assert_eq!(
            get_sidecar_path(&p),
            PathBuf::from("/photos/DSC04512.ARW.rrdata")
        );
    }

    #[test]
    fn preserves_rapidraw_edits_and_rapidready_extra_fields() {
        let dir = temp_dir("preserve");
        let img = dir.join("DSC00001.ARW");
        let sidecar = get_sidecar_path(&img);

        let initial = json!({
            "version": 1,
            "rating": 3,
            "adjustments": {
                "exposure": 0.45,
                "contrast": 12,
                "masks": [{"id": "m1", "type": "subject"}]
            },
            "tags": ["user:portrait", "color:red"],
            "exif": {"Model": "ILCE-7M4"},
            "title": "Evening Shoot",
            "artist": "Jane Doe",
            "dateOverride": "2026-08-14"
        });
        fs::write(&sidecar, serde_json::to_string_pretty(&initial).unwrap()).unwrap();

        let s1 = update_flag(&img, Some(ImageFlag::Pick)).unwrap();
        assert_eq!(s1.flag, Some(ImageFlag::Pick));
        assert_eq!(s1.rating, 3);
        assert_eq!(s1.color_label.as_deref(), Some("red"));
        assert!(s1.has_edits);

        let s2 = update_color_label(&img, Some("green")).unwrap();
        assert_eq!(s2.color_label.as_deref(), Some("green"));

        let saved: Value = serde_json::from_str(&fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(saved["flag"], "pick");
        assert_eq!(saved["rating"], 3);
        assert_eq!(saved["adjustments"]["exposure"], 0.45);
        assert_eq!(saved["adjustments"]["masks"][0]["type"], "subject");
        assert_eq!(saved["exif"]["Model"], "ILCE-7M4");
        assert_eq!(saved["title"], "Evening Shoot");
        assert_eq!(saved["artist"], "Jane Doe");
        assert_eq!(saved["dateOverride"], "2026-08-14");
        let tags = saved["tags"].as_array().unwrap();
        assert!(tags.iter().any(|t| t == "user:portrait"));
        assert!(tags.iter().any(|t| t == "color:green"));
        assert!(!tags.iter().any(|t| t == "color:red"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn never_deletes_preexisting_sidecar_with_empty_adjustments_object() {
        let dir = temp_dir("keep_existing_obj");
        let img = dir.join("DSC00002.ARW");
        let sidecar = get_sidecar_path(&img);

        fs::write(
            &sidecar,
            r#"{"version": 1, "rating": null, "adjustments": {}, "tags": []}"#,
        )
        .unwrap();

        // Flagging and then clearing must NOT delete the pre-existing sidecar
        update_flag(&img, Some(ImageFlag::Pick)).unwrap();
        update_flag(&img, None).unwrap();
        assert!(sidecar.exists());

        let saved: Value = serde_json::from_str(&fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(saved["rating"], 0);
        assert!(saved["adjustments"].is_object());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleans_up_empty_sidecar_and_avoids_creating_one() {
        let dir = temp_dir("empty_cleanup");
        let img = dir.join("IMG_1001.CR3");
        let sidecar = get_sidecar_path(&img);

        let s = update_flag(&img, None).unwrap();
        assert_eq!(s.flag, None);
        assert!(!sidecar.exists());

        update_flag(&img, Some(ImageFlag::Pick)).unwrap();
        assert!(sidecar.exists());

        update_flag(&img, None).unwrap();
        assert!(!sidecar.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_virtual_copy_sidecar_names() {
        assert_eq!(
            parse_sidecar_name("DSC001.ARW.rrdata"),
            Some(("DSC001.ARW", None))
        );
        assert_eq!(
            parse_sidecar_name("DSC001.ARW.a1b2c3.rrdata"),
            Some(("DSC001.ARW", Some("a1b2c3")))
        );
    }

    #[test]
    fn preserves_preexisting_empty_tags_array_when_clearing_color() {
        let dir = temp_dir("keep_empty_tags");
        let img = dir.join("DSC00003.ARW");
        let sidecar = get_sidecar_path(&img);
        fs::write(
            &sidecar,
            r#"{"version": 1, "rating": 0, "adjustments": null, "tags": []}"#,
        )
        .unwrap();

        update_color_label(&img, None).unwrap();
        assert!(sidecar.exists());
        let saved: Value = serde_json::from_str(&fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(saved["tags"], json!([]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manages_series_tags_with_per_kind_uniqueness_and_overlay_support() {
        let mut meta = ImageMetadata {
            adjustments: json!({"exposure": 0.4}),
            tags: Some(vec!["color:green".to_string(), "user:alps".to_string()]),
            ..Default::default()
        };

        assert!(set_series_tag(
            &mut meta,
            "series:hdr:20261130-140000-000-1111"
        ));
        // Replacing same kind overwrites previous HDR tag while keeping color/user tags
        assert!(set_series_tag(
            &mut meta,
            "series:hdr:20261130-140005-100-2222"
        ));
        // Different kind (pano) coexists cleanly for HDR panoramas
        assert!(set_series_tag(
            &mut meta,
            "series:pano:20261130-140000-000-1111"
        ));
        // Invalid tag rejected
        assert!(!set_series_tag(&mut meta, "series:bad:123"));

        let summary = meta.summary();
        assert_eq!(summary.color_label.as_deref(), Some("green"));
        assert_eq!(
            summary.series_tags,
            vec![
                "series:hdr:20261130-140005-100-2222".to_string(),
                "series:pano:20261130-140000-000-1111".to_string()
            ]
        );

        remove_series_tag(&mut meta, "series:hdr:20261130-140005-100-2222");
        assert_eq!(
            meta.summary().series_tags,
            vec!["series:pano:20261130-140000-000-1111".to_string()]
        );
    }
}
