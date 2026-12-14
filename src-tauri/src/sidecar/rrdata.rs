use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::{DefaultHasher, RandomState};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

pub const COLOR_TAG_PREFIX: &str = "color:";
pub const SERIES_TAG_PREFIX: &str = "series:";
pub const VALID_COLORS: &[&str] = &["red", "yellow", "green", "blue", "purple"];
pub const VALID_SERIES_KINDS: &[&str] = &["hdr", "stack", "pano"];
pub const MAX_SIDECAR_BYTES: u64 = 8 * 1024 * 1024;

const LOCK_STRIPE_COUNT: usize = 64;
static LOCK_STRIPES: OnceLock<Vec<Mutex<()>>> = OnceLock::new();
static IMAGE_TX_LOCK_STRIPES: OnceLock<Vec<Mutex<()>>> = OnceLock::new();
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolves a path to a canonical key for lock striping so lexical variants
/// (`./foo`, `sub/../foo`, Windows verbatim prefixes) map to the exact same stripe
/// even when the target file does not yet exist on disk (RS-030).
pub(crate) fn canonical_lock_key(path: &Path) -> PathBuf {
    if let Ok(canon) = crate::path_utils::canonicalize_clean(path) {
        return canon;
    }
    if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
        let effective_parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = crate::path_utils::canonicalize_clean(effective_parent) {
            return crate::path_utils::strip_verbatim_prefix(canon_parent.join(file_name));
        }
    }
    crate::path_utils::strip_verbatim_prefix(path.to_path_buf())
}

fn lock_stripe(stripes: &'static OnceLock<Vec<Mutex<()>>>, path: &Path) -> MutexGuard<'static, ()> {
    let stripes = stripes.get_or_init(|| (0..LOCK_STRIPE_COUNT).map(|_| Mutex::new(())).collect());
    let key = canonical_lock_key(path);
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    let idx = (hasher.finish() as usize) % LOCK_STRIPE_COUNT;
    stripes[idx].lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn lock_path(path: &Path) -> MutexGuard<'static, ()> {
    lock_stripe(&LOCK_STRIPES, path)
}

/// Serializes multi-file sidecar transactions (`.rrdata` + `.xmp` + rollback) per image.
/// Uses a separate stripe table from `LOCK_STRIPES` so holding `lock_image_sidecars` while
/// calling `update_sidecar_with_previous` or `sync_summary_to_xmp` (`lock_path`) follows a
/// strict acyclic lock order (`IMAGE_TX_LOCK_STRIPES` -> `LOCK_STRIPES`) and never deadlocks.
pub(crate) fn lock_image_sidecars(image_path: &Path) -> MutexGuard<'static, ()> {
    lock_stripe(&IMAGE_TX_LOCK_STRIPES, image_path)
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
    let val = Value::deserialize(deserializer)?;
    match val {
        Value::Null => Ok(None),
        Value::String(s) => match s.as_str() {
            "pick" => Ok(Some(ImageFlag::Pick)),
            "reject" => Ok(Some(ImageFlag::Reject)),
            other => Err(serde::de::Error::custom(format!(
                "unknown flag value {other:?}; expected \"pick\", \"reject\", or null"
            ))),
        },
        other => Err(serde::de::Error::custom(format!(
            "invalid flag value {other}; expected \"pick\", \"reject\", or null"
        ))),
    }
}

fn deserialize_rating<'de, D>(deserializer: D) -> std::result::Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    match val {
        Value::Null => Ok(0),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                if u <= 5 {
                    Ok(u as u8)
                } else {
                    Err(serde::de::Error::custom(format!(
                        "rating {u} is out of range; expected integer 0..=5 or null"
                    )))
                }
            } else {
                Err(serde::de::Error::custom(format!(
                    "invalid rating {n}; expected integer 0..=5 or null"
                )))
            }
        }
        other => Err(serde::de::Error::custom(format!(
            "invalid rating {other}; expected integer 0..=5 or null"
        ))),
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
            && crate::path_utils::is_regular_non_symlink(&path)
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

/// Validates that a derived sidecar path is never a symlink or directory, and when `active_root`
/// is supplied, that its resolved path (or parent when not yet created) stays strictly inside `active_root`.
/// Returns `Ok(true)` if the sidecar exists as a safe regular file, `Ok(false)` if it does not exist yet.
pub(crate) fn ensure_safe_sidecar_path(
    sidecar_path: &Path,
    active_root: Option<&Path>,
) -> Result<bool> {
    match fs::symlink_metadata(sidecar_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "Refusing to follow symlink sidecar {}",
                    sidecar_path.display()
                );
            }
            if !meta.file_type().is_file() {
                bail!(
                    "Sidecar path is not a regular file: {}",
                    sidecar_path.display()
                );
            }
            if let Some(root) = active_root {
                let canon_root =
                    crate::path_utils::canonicalize_clean(root).with_context(|| {
                        format!("Failed to canonicalize active root {}", root.display())
                    })?;
                let canon_sidecar = crate::path_utils::canonicalize_clean(sidecar_path)
                    .with_context(|| {
                        format!("Failed to canonicalize sidecar {}", sidecar_path.display())
                    })?;
                if !canon_sidecar.starts_with(&canon_root) {
                    bail!(
                        "Sidecar path escapes opened folder: {}",
                        sidecar_path.display()
                    );
                }
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(root) = active_root {
                let parent = sidecar_path.parent().ok_or_else(|| {
                    anyhow::anyhow!("Sidecar path has no parent: {}", sidecar_path.display())
                })?;
                let canon_root =
                    crate::path_utils::canonicalize_clean(root).with_context(|| {
                        format!("Failed to canonicalize active root {}", root.display())
                    })?;
                let canon_parent =
                    crate::path_utils::canonicalize_clean(parent).with_context(|| {
                        format!("Failed to canonicalize sidecar parent {}", parent.display())
                    })?;
                if !canon_parent.starts_with(&canon_root) {
                    bail!(
                        "Sidecar parent escapes opened folder: {}",
                        sidecar_path.display()
                    );
                }
            }
            Ok(false)
        }
        Err(e) => Err(e)
            .with_context(|| format!("Failed to inspect sidecar path {}", sidecar_path.display())),
    }
}

fn read_raw_bounded(sidecar_path: &Path) -> Result<Option<Vec<u8>>> {
    if !ensure_safe_sidecar_path(sidecar_path, None)? {
        return Ok(None);
    }
    let file = match fs::File::open(sidecar_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("Failed to open sidecar {}", sidecar_path.display()));
        }
    };
    let meta_fs = file
        .metadata()
        .with_context(|| format!("Failed to inspect sidecar {}", sidecar_path.display()))?;
    if !meta_fs.is_file() {
        bail!(
            "Sidecar path is not a regular file: {}",
            sidecar_path.display()
        );
    }
    if meta_fs.len() > MAX_SIDECAR_BYTES {
        bail!(
            "Sidecar {} exceeds maximum allowed size of {} bytes ({} bytes)",
            sidecar_path.display(),
            MAX_SIDECAR_BYTES,
            meta_fs.len()
        );
    }

    let mut buf = Vec::new();
    file.take(MAX_SIDECAR_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("Failed to read sidecar {}", sidecar_path.display()))?;
    if buf.len() as u64 > MAX_SIDECAR_BYTES {
        bail!(
            "Sidecar {} exceeds maximum allowed size of {} bytes",
            sidecar_path.display(),
            MAX_SIDECAR_BYTES
        );
    }
    Ok(Some(buf))
}

fn read_sidecar_with_fingerprint(
    sidecar_path: &Path,
) -> Result<(Option<ImageMetadata>, Option<Vec<u8>>)> {
    let Some(buf) = read_raw_bounded(sidecar_path)? else {
        return Ok((None, None));
    };
    let content = std::str::from_utf8(&buf)
        .with_context(|| format!("Sidecar {} is not valid UTF-8", sidecar_path.display()))?;
    let meta: ImageMetadata = serde_json::from_str(content)
        .with_context(|| format!("Failed to parse sidecar {}", sidecar_path.display()))?;
    Ok((Some(meta), Some(buf)))
}

pub fn read_sidecar(sidecar_path: &Path) -> Result<Option<ImageMetadata>> {
    read_sidecar_with_fingerprint(sidecar_path).map(|(meta, _)| meta)
}

pub fn try_load_sidecar_summary(image_path: &Path) -> Result<SidecarSummary> {
    let sidecar_path = get_sidecar_path(image_path);
    match read_sidecar(&sidecar_path)? {
        Some(meta) => Ok(meta.summary()),
        None => Ok(SidecarSummary::default()),
    }
}

pub fn load_sidecar_summary(image_path: &Path) -> SidecarSummary {
    try_load_sidecar_summary(image_path).unwrap_or_default()
}

fn remove_temp_file_note(tmp_path: &Path) -> String {
    match fs::remove_file(tmp_path) {
        Ok(()) => String::new(),
        Err(ce) if ce.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(ce) => format!(" (cleanup failed for {}: {ce})", tmp_path.display()),
    }
}

fn create_temp_file_with<F>(
    parent: &Path,
    file_name: &str,
    unix_create_mode: Option<u32>,
    mut next_suffix: F,
) -> Result<(PathBuf, fs::File)>
where
    F: FnMut() -> String,
{
    #[cfg(not(unix))]
    let _ = unix_create_mode;

    // `create_new` is the security boundary: even if an attacker predicts a name,
    // an existing file or symlink is never opened or truncated.
    for _ in 0..128 {
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}", next_suffix()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_create_mode {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((tmp_path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed to create temp file {}", tmp_path.display()));
            }
        }
    }

    bail!(
        "Failed to create a unique temp file in {}",
        parent.display()
    )
}

fn write_file_atomic_with<F>(
    target: &Path,
    bytes: &[u8],
    unix_new_mode: Option<u32>,
    next_suffix: F,
) -> Result<()>
where
    F: FnMut() -> String,
{
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sidecar");

    // Capture existing regular-file permissions before creating the temp file so
    // atomic replacement preserves restrictive modes (e.g. 0600) instead of widening
    // them via the default process umask (RS-033).
    let existing_perms = match fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_file() => Some(meta.permissions()),
        _ => None,
    };

    let unix_create_mode = if existing_perms.is_some() {
        Some(0o600)
    } else {
        unix_new_mode
    };

    let (tmp_path, mut tmp_file) =
        create_temp_file_with(parent, file_name, unix_create_mode, next_suffix)?;

    if let Err(e) = tmp_file.write_all(bytes) {
        drop(tmp_file);
        let cleanup_note = remove_temp_file_note(&tmp_path);
        return Err(e).with_context(|| {
            format!(
                "Failed to write temp file {}{cleanup_note}",
                tmp_path.display()
            )
        });
    }

    if let Some(perms) = existing_perms {
        if let Err(e) = tmp_file.set_permissions(perms) {
            drop(tmp_file);
            let cleanup_note = remove_temp_file_note(&tmp_path);
            return Err(e).with_context(|| {
                format!(
                    "Failed to preserve permissions on temp file {}{cleanup_note}",
                    tmp_path.display()
                )
            });
        }
    } else if let Some(mode) = unix_new_mode {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = tmp_file.set_permissions(fs::Permissions::from_mode(mode)) {
                drop(tmp_file);
                let cleanup_note = remove_temp_file_note(&tmp_path);
                return Err(e).with_context(|| {
                    format!(
                        "Failed to set permissions on temp file {}{cleanup_note}",
                        tmp_path.display()
                    )
                });
            }
        }
        #[cfg(not(unix))]
        let _ = mode;
    }

    if let Err(e) = tmp_file.sync_all() {
        drop(tmp_file);
        let cleanup_note = remove_temp_file_note(&tmp_path);
        return Err(e).with_context(|| {
            format!(
                "Failed to sync temp file {}{cleanup_note}",
                tmp_path.display()
            )
        });
    }

    drop(tmp_file);

    // Retry briefly on PermissionDenied (e.g. transient Windows Defender / Explorer read locks)
    let mut last_err = None;
    for attempt in 0..5u32 {
        match fs::rename(&tmp_path, target) {
            Ok(()) => {
                #[cfg(unix)]
                if let Ok(dir) = fs::File::open(parent) {
                    let _ = dir.sync_all();
                }
                return Ok(());
            }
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

    let cleanup_note = remove_temp_file_note(&tmp_path);
    Err(last_err.unwrap()).with_context(|| {
        format!(
            "Failed to atomically replace {}{cleanup_note}",
            target.display()
        )
    })
}

pub(crate) fn write_file_atomic_with_mode(
    target: &Path,
    bytes: &[u8],
    unix_new_mode: Option<u32>,
) -> Result<()> {
    write_file_atomic_with(target, bytes, unix_new_mode, || {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = RandomState::new().hash_one((std::process::id(), seq));
        format!("{}.{seq}.{nonce:016x}", std::process::id())
    })
}

pub(crate) fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    write_file_atomic_with_mode(target, bytes, None)
}

const MAX_EXTERNAL_EDIT_RETRIES: usize = 3;

fn update_sidecar_with_previous_and_hook<F, H>(
    image_path: &Path,
    mut mutate: F,
    mut on_before_write: H,
) -> Result<(SidecarSummary, SidecarSummary)>
where
    F: FnMut(&mut ImageMetadata),
    H: FnMut(usize, &Path),
{
    let sidecar_path = get_sidecar_path(image_path);
    let _guard = lock_path(&sidecar_path);

    for attempt in 0..MAX_EXTERNAL_EDIT_RETRIES {
        // Guard against creating orphan sidecars for deleted/moved images or symlink swaps (RS-010, RS-013)
        if !crate::path_utils::is_regular_non_symlink(image_path) {
            bail!(
                "Target image file does not exist or is not a regular file: {}",
                image_path.display()
            );
        }
        ensure_safe_sidecar_path(&sidecar_path, None)?;

        let (existing_meta, initial_bytes) = read_sidecar_with_fingerprint(&sidecar_path)?;
        let existed = existing_meta.is_some();
        let mut meta = existing_meta.unwrap_or_default();
        let previous = meta.summary();

        mutate(&mut meta);

        // Avoid creating a brand-new empty file on disk.
        // Never delete a pre-existing sidecar unless it has strictly default/null fields (no edits, no {}, no [], no version>1).
        if meta.is_strictly_empty() {
            on_before_write(attempt, &sidecar_path);
            let current_bytes = read_raw_bounded(&sidecar_path)?;
            if current_bytes != initial_bytes {
                continue;
            }
            if !existed {
                return Ok((previous, meta.summary()));
            }
            match fs::remove_file(&sidecar_path) {
                Ok(()) => {
                    #[cfg(unix)]
                    if let Some(parent) = sidecar_path.parent()
                        && !parent.as_os_str().is_empty()
                        && let Ok(dir) = fs::File::open(parent)
                    {
                        let _ = dir.sync_all();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "Failed to remove emptied sidecar {}",
                            sidecar_path.display()
                        )
                    });
                }
            }
            return Ok((previous, meta.summary()));
        }

        let json =
            serde_json::to_string_pretty(&meta).context("Failed to serialize .rrdata JSON")?;

        on_before_write(attempt, &sidecar_path);

        // Re-verify immediately before write so a racing deletion/symlink-swap cannot create an orphan sidecar
        if !crate::path_utils::is_regular_non_symlink(image_path) {
            bail!(
                "Target image file disappeared before sidecar write: {}",
                image_path.display()
            );
        }
        // Detect external editor writes between read and write and re-apply mutation on the latest state (RS-030)
        let current_bytes = read_raw_bounded(&sidecar_path)?;
        if current_bytes != initial_bytes {
            continue;
        }

        write_file_atomic(&sidecar_path, json.as_bytes())?;
        return Ok((previous, meta.summary()));
    }

    bail!(
        "External modification conflict while updating sidecar {}",
        sidecar_path.display()
    )
}

pub fn update_sidecar_with_previous<F>(
    image_path: &Path,
    mutate: F,
) -> Result<(SidecarSummary, SidecarSummary)>
where
    F: FnMut(&mut ImageMetadata),
{
    update_sidecar_with_previous_and_hook(image_path, mutate, |_, _| {})
}

pub fn update_sidecar<F>(image_path: &Path, mutate: F) -> Result<SidecarSummary>
where
    F: FnMut(&mut ImageMetadata),
{
    update_sidecar_with_previous(image_path, mutate).map(|(_, next)| next)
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

    #[cfg(unix)]
    #[test]
    fn temp_file_collision_does_not_follow_symlink() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("temp_symlink");
        let parent = dir.join("parent");
        fs::create_dir_all(&parent).unwrap();
        let outside = dir.join("outside.txt");
        fs::write(&outside, b"sentinel").unwrap();
        let link = parent.join(".settings.json.tmp.fixed");
        symlink(&outside, &link).unwrap();

        let target = parent.join("settings.json");
        fs::write(&target, b"old").unwrap();
        let mut suffixes = ["fixed", "fallback"].into_iter();
        write_file_atomic_with(&target, b"replacement", None, || {
            suffixes.next().unwrap().to_string()
        })
        .unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "replacement");
        assert!(!parent.join(".settings.json.tmp.fallback").exists());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "sentinel");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let _ = fs::remove_dir_all(&dir);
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
        fs::write(&img, b"raw").unwrap();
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
        fs::write(&img, b"raw").unwrap();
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
        fs::write(&img, b"raw").unwrap();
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
        fs::write(&img, b"raw").unwrap();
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

    #[test]
    fn update_sidecar_rejects_missing_or_non_regular_image_to_prevent_orphan_sidecars() {
        let dir = temp_dir("no_orphan");
        let missing_img = dir.join("MISSING.ARW");
        let err = update_flag(&missing_img, Some(ImageFlag::Pick)).unwrap_err();
        assert!(err.to_string().contains("does not exist"));
        assert!(!get_sidecar_path(&missing_img).exists());

        let fake_dir_img = dir.join("Album.ARW");
        fs::create_dir(&fake_dir_img).unwrap();
        assert!(update_flag(&fake_dir_img, Some(ImageFlag::Pick)).is_err());
        assert!(!get_sidecar_path(&fake_dir_img).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_rejects_symlink_and_temp_writer_handles_dangling_symlink_and_rename_failure() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink_and_rename_fail");
        let outside = dir.join("outside.json");
        fs::write(&outside, br#"{"version":1,"rating":5}"#).unwrap();

        let album = dir.join("album");
        fs::create_dir_all(&album).unwrap();
        let img = album.join("DSC0009.ARW");
        fs::write(&img, b"raw").unwrap();

        // 1. Symlinked .rrdata pointing outside album must never be read or overwritten (RS-008)
        let sc = get_sidecar_path(&img);
        symlink(&outside, &sc).unwrap();
        assert!(read_sidecar(&sc).is_err());
        assert!(update_flag(&img, Some(ImageFlag::Reject)).is_err());
        assert_eq!(
            fs::read_to_string(&outside).unwrap(),
            r#"{"version":1,"rating":5}"#
        );

        // 2. Dangling symlink at predicted temp name must not be opened or followed (RS-009)
        let dangling_target = dir.join("should_never_be_created.txt");
        let dangling_tmp = album.join(".target.json.tmp.dangling");
        symlink(&dangling_target, &dangling_tmp).unwrap();
        let target = album.join("target.json");
        let mut suffixes = ["dangling", "clean"].into_iter();
        write_file_atomic_with(&target, b"ok", None, || {
            suffixes.next().unwrap().to_string()
        })
        .unwrap();
        assert!(!dangling_target.exists());
        assert_eq!(fs::read_to_string(&target).unwrap(), "ok");

        // 3. Rename failure (target is a directory) must error visibly and clean up temp file (RS-009)
        let dir_target = album.join("dir_target");
        fs::create_dir(&dir_target).unwrap();
        let rename_err =
            write_file_atomic_with(&dir_target, b"data", None, || "errtmp".to_string())
                .unwrap_err();
        assert!(
            rename_err
                .to_string()
                .contains("Failed to atomically replace")
        );
        assert!(!album.join(".dir_target.tmp.errtmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_lock_key_normalizes_dot_and_parent_segments_and_tx_lock_is_acyclic() {
        let dir = temp_dir("canonical_lock_key");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let existing = dir.join("DSC0010.ARW");
        fs::write(&existing, b"raw").unwrap();

        // Existing file variants normalize to the exact same lock key
        let k_direct = canonical_lock_key(&existing);
        let k_dot = canonical_lock_key(&dir.join(".").join("DSC0010.ARW"));
        let k_parent = canonical_lock_key(&sub.join("..").join("DSC0010.ARW"));
        assert_eq!(k_direct, k_dot);
        assert_eq!(k_direct, k_parent);

        // Non-existent sidecar variants also normalize to the exact same lock key
        let sc_direct = canonical_lock_key(&dir.join("DSC0010.ARW.rrdata"));
        let sc_dot = canonical_lock_key(&dir.join(".").join("DSC0010.ARW.rrdata"));
        let sc_parent = canonical_lock_key(&sub.join("..").join("DSC0010.ARW.rrdata"));
        assert_eq!(sc_direct, sc_dot);
        assert_eq!(sc_direct, sc_parent);

        // Acquiring lock_image_sidecars followed by lock_path on the same path must never deadlock
        let _tx_guard = lock_image_sidecars(&existing);
        let _path_guard = lock_path(&existing);
        let _sc_guard = lock_path(&get_sidecar_path(&existing));
        drop(_sc_guard);
        drop(_path_guard);
        drop(_tx_guard);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_known_flag_and_rating_fields_without_modifying_sidecar() {
        let dir = temp_dir("strict_known_fields");
        let img = dir.join("DSC0020.ARW");
        fs::write(&img, b"raw").unwrap();
        let sc = get_sidecar_path(&img);

        let invalid_cases = [
            r#"{"version":1,"flag":"future_flag","rating":3,"adjustments":{"exposure":0.2}}"#,
            r#"{"version":1,"flag":123,"rating":3}"#,
            r#"{"version":1,"flag":"pick","rating":"five"}"#,
            r#"{"version":1,"flag":"pick","rating":9}"#,
            r#"{"version":1,"flag":"pick","rating":-1}"#,
            r#"{"version":1,"flag":"pick","rating":3.5}"#,
            r#"{"version":1,"flag":"pick","rating":true}"#,
        ];

        for raw_json in invalid_cases {
            fs::write(&sc, raw_json).unwrap();
            assert!(
                read_sidecar(&sc).is_err(),
                "expected read_sidecar to reject: {raw_json}"
            );
            assert!(
                try_load_sidecar_summary(&img).is_err(),
                "expected try_load_sidecar_summary to reject: {raw_json}"
            );
            assert!(
                update_color_label(&img, Some("green")).is_err(),
                "expected update_color_label to fail on: {raw_json}"
            );
            assert_eq!(
                fs::read_to_string(&sc).unwrap(),
                raw_json,
                "original sidecar bytes must remain 100% untouched for: {raw_json}"
            );
        }

        // Valid null and boundary values remain accepted
        fs::write(&sc, r#"{"version":1,"flag":null,"rating":null}"#).unwrap();
        let summary = try_load_sidecar_summary(&img).unwrap();
        assert_eq!(summary.flag, None);
        assert_eq!(summary.rating, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_sidecar_replacement_preserves_restrictive_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("preserve_perms");
        let img = dir.join("DSC0030.ARW");
        fs::write(&img, b"raw").unwrap();
        let sc = get_sidecar_path(&img);
        fs::write(&sc, r#"{"version":1,"rating":2}"#).unwrap();
        fs::set_permissions(&sc, fs::Permissions::from_mode(0o600)).unwrap();

        update_flag(&img, Some(ImageFlag::Pick)).unwrap();

        let mode = fs::symlink_metadata(&sc).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "atomic replacement must preserve 0600 permissions and never widen to umask default"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn propagates_error_when_emptied_sidecar_cannot_be_removed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("remove_err");
        let img = dir.join("DSC0040.ARW");
        fs::write(&img, b"raw").unwrap();
        let sc = get_sidecar_path(&img);

        update_flag(&img, Some(ImageFlag::Pick)).unwrap();
        assert!(sc.exists());

        // Lock down directory permissions so unlinking the emptied sidecar fails
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();

        // Skip if running with root privileges that bypass directory write restrictions
        let probe = dir.join(".root_probe");
        if fs::write(&probe, b"x").is_ok() {
            let _ = fs::remove_file(&probe);
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let res = update_flag(&img, None);
        let still_exists = sc.exists();

        // Restore directory permissions before asserting so cleanup always succeeds
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            res.is_err(),
            "clearing the last field must error when removing the emptied sidecar fails"
        );
        assert!(
            still_exists,
            "sidecar should still exist on disk when unlink failed"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_oversized_rrdata_sidecar_cleanly() {
        let dir = temp_dir("oversized_rrdata");
        let img = dir.join("DSC0050.ARW");
        fs::write(&img, b"raw").unwrap();
        let sc = get_sidecar_path(&img);

        let f = fs::File::create(&sc).unwrap();
        f.set_len(MAX_SIDECAR_BYTES + 1).unwrap();
        drop(f);

        let read_err = read_sidecar(&sc).unwrap_err();
        assert!(
            read_err
                .to_string()
                .contains("exceeds maximum allowed size"),
            "unexpected error: {read_err}"
        );
        assert!(try_load_sidecar_summary(&img).is_err());
        assert_eq!(load_sidecar_summary(&img), SidecarSummary::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_sidecar_merges_external_edit_between_read_and_write() {
        let dir = temp_dir("external_edit_merge");
        let img = dir.join("DSC0060.ARW");
        fs::write(&img, b"raw").unwrap();
        let sc = get_sidecar_path(&img);
        fs::write(&sc, r#"{"version":1,"rating":3}"#).unwrap();

        let mut observed_attempts = 0usize;
        let (prev, next) = update_sidecar_with_previous_and_hook(
            &img,
            |meta| {
                meta.flag = Some(ImageFlag::Pick);
            },
            |attempt, sidecar_path| {
                observed_attempts += 1;
                if attempt == 0 {
                    // Simulate an external RapidRAW save between read and write
                    let external = json!({
                        "version": 1,
                        "rating": 3,
                        "adjustments": { "exposure": 1.25 }
                    });
                    fs::write(
                        sidecar_path,
                        serde_json::to_string_pretty(&external).unwrap(),
                    )
                    .unwrap();
                }
            },
        )
        .unwrap();

        assert_eq!(observed_attempts, 2);
        assert_eq!(prev.flag, None);
        assert!(prev.has_edits);
        assert_eq!(next.flag, Some(ImageFlag::Pick));
        assert_eq!(next.rating, 3);
        assert!(next.has_edits);

        let saved: Value = serde_json::from_str(&fs::read_to_string(&sc).unwrap()).unwrap();
        assert_eq!(saved["flag"], "pick");
        assert_eq!(saved["rating"], 3);
        assert_eq!(saved["adjustments"]["exposure"], 1.25);

        // Exhausting all retry attempts under persistent external contention must return an explicit conflict error
        let conflict_err = update_sidecar_with_previous_and_hook(
            &img,
            |meta| {
                meta.rating = 5;
            },
            |attempt, sidecar_path| {
                let external = json!({
                    "version": 1,
                    "rating": 3,
                    "flag": "pick",
                    "adjustments": { "exposure": 2.0 + (attempt as f64) }
                });
                fs::write(
                    sidecar_path,
                    serde_json::to_string_pretty(&external).unwrap(),
                )
                .unwrap();
            },
        )
        .unwrap_err();
        assert!(
            conflict_err
                .to_string()
                .contains("External modification conflict"),
            "unexpected error: {conflict_err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_rrdata_and_xmp_mutations_converge_under_image_lock() {
        use std::sync::{Arc, Barrier};

        let dir = temp_dir("parallel_rrdata_xmp");
        let img = dir.join("DSC0070.ARW");
        fs::write(&img, b"raw").unwrap();

        let barrier = Arc::new(Barrier::new(2));

        let img_a = img.clone();
        let barrier_a = Arc::clone(&barrier);
        let thread_a = std::thread::spawn(move || {
            barrier_a.wait();
            for step in 0..8u8 {
                let flag = if step % 2 == 0 {
                    Some(ImageFlag::Reject)
                } else {
                    Some(ImageFlag::Pick)
                };
                let _tx_guard = lock_image_sidecars(&img_a);
                let summary = update_flag(&img_a, flag).unwrap();
                crate::sidecar::xmp::sync_summary_to_xmp(&img_a, &summary).unwrap();
            }
        });

        let img_b = img.clone();
        let barrier_b = Arc::clone(&barrier);
        let thread_b = std::thread::spawn(move || {
            barrier_b.wait();
            for rating in 1..=5u8 {
                let _tx_guard = lock_image_sidecars(&img_b);
                let summary = update_rating(&img_b, rating).unwrap();
                crate::sidecar::xmp::sync_summary_to_xmp(&img_b, &summary).unwrap();
            }
        });

        thread_a.join().unwrap();
        thread_b.join().unwrap();

        let rrdata_summary = try_load_sidecar_summary(&img).unwrap();
        let xmp_summary = crate::sidecar::xmp::read_xmp_summary(&img).expect("XMP should exist");
        assert_eq!(rrdata_summary.flag, Some(ImageFlag::Pick));
        assert_eq!(rrdata_summary.rating, 5);
        assert_eq!(
            xmp_summary, rrdata_summary,
            ".rrdata and .xmp must converge to the exact same final state"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
