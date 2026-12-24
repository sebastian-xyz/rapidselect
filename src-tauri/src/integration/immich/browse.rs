use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tokio::sync::Semaphore;

use crate::preview::ExifInfo;
use crate::preview::exif::{format_aperture, format_camera, format_focal_length};
use crate::scanner::pairing::{jpg_priority, sort_shots};
use crate::scanner::{MediaFile, MediaKind, Shot, SortBy, ViewMode, classify_extension};
use crate::sidecar::{ImageMetadata, SidecarSummary};

use super::client::{
    ImmichAsset, ImmichClient, ImmichExifInfo, ImmichStack, RAPIDRAW_METADATA_KEY, is_valid_uuid,
};
use super::{ActiveImmichListing, ImmichSession, ImmichState, immich_path};

const METADATA_FETCH_CONCURRENCY: usize = 12;
const METADATA_BATCH_SIZE: usize = 16;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ImmichSourceFilter {
    Album {
        #[serde(rename = "albumId")]
        album_id: String,
        #[serde(rename = "albumName")]
        album_name: String,
    },
    TimelineMonth {
        #[serde(rename = "timeBucket")]
        time_bucket: String,
        label: String,
    },
    NotInAlbum {
        #[serde(default)]
        label: Option<String>,
    },
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OpenImmichResponse {
    pub source_label: String,
    pub album_id: Option<String>,
    pub shots: Vec<Shot>,
    pub generation: u64,
    pub source_generation: u64,
    pub total_metadata_targets: usize,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichMetadataUpdate {
    pub path: String,
    pub summary: SidecarSummary,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichMetadataBatchEvent {
    pub generation: u64,
    pub updates: Vec<ImmichMetadataUpdate>,
    pub done: bool,
    #[serde(default)]
    pub failed_count: usize,
}

enum MetadataFetchItem {
    Found(ImmichMetadataUpdate),
    Missing,
    Failed,
}

#[derive(Clone, Debug)]
pub struct ImmichEntry {
    pub source: MediaFile,
    pub companion_std: Option<MediaFile>,
    pub listed_asset_id: String,
    pub stack_member_ids: Vec<String>,
    pub day_bucket: String,
    pub camera_key: Option<String>,
    pub original_dir: Option<String>,
}

fn asset_camera_key(asset: &ImmichAsset) -> Option<String> {
    let exif = asset.exif_info.as_ref()?;
    let make = exif.make.as_deref().map(str::trim).unwrap_or_default();
    let model = exif.model.as_deref().map(str::trim).unwrap_or_default();
    if make.is_empty() && model.is_empty() {
        return None;
    }
    Some(format!("{make}|{model}").to_ascii_lowercase())
}

fn asset_original_dir(asset: &ImmichAsset) -> Option<String> {
    let raw = asset.original_path.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.replace('\\', "/");
    let (parent, _) = normalized.rsplit_once('/')?;
    if parent.is_empty() {
        None
    } else {
        Some(parent.to_string())
    }
}

/// Checks whether an unstacked Immich RAW and Standard asset share strong enough metadata
/// evidence to be safely treated as a RAW+JPG pair (prevents cross-camera/cross-shoot co-delete).
fn unstacked_pair_compatible(raw: &ImmichEntry, std_entry: &ImmichEntry) -> bool {
    if raw.day_bucket.is_empty() || raw.day_bucket != std_entry.day_bucket {
        return false;
    }
    if raw.source.stem != std_entry.source.stem {
        return false;
    }
    if raw.source.modified_ms <= 0 || std_entry.source.modified_ms <= 0 {
        return false;
    }
    // Simultaneous camera RAW+JPG writes share capture timestamps within <= 5 seconds
    if raw
        .source
        .modified_ms
        .abs_diff(std_entry.source.modified_ms)
        > 5_000
    {
        return false;
    }
    // Camera identity must agree (do not pair if cameras differ or only one has EXIF camera info)
    if raw.camera_key != std_entry.camera_key {
        return false;
    }
    // Original source folder must agree when present on both assets
    if let (Some(a), Some(b)) = (&raw.original_dir, &std_entry.original_dir)
        && a != b
    {
        return false;
    }
    true
}

const TIMELINE_TZ_PAD_MS: i64 = 14 * 3_600 * 1_000;

fn parse_timeline_bucket_ym(time_bucket: &str) -> Result<(i32, u32), String> {
    let date_part = time_bucket
        .trim()
        .split('T')
        .next()
        .ok_or_else(|| "Invalid timeline bucket.".to_string())?;
    let mut parts = date_part.split('-');
    let year: i32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "Invalid year in timeline bucket.".to_string())?;
    let month: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .filter(|m| (1..=12).contains(m))
        .ok_or_else(|| "Invalid month in timeline bucket.".to_string())?;
    Ok((year, month))
}

fn format_utc_iso_ms(t_ms: i64) -> String {
    let secs = t_ms.div_euclid(1_000);
    let ms = t_ms.rem_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days inverse algorithm
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{ms:03}Z")
}

/// Computes inclusive `[takenAfter, takenBefore]` ISO bounds for an Immich timeline month bucket
/// (e.g. `"2026-11-01T00:00:00.000Z"` -> `("2026-11-01T00:00:00.000Z", "2026-11-30T23:59:59.999Z")`).
/// Immich v2.5.0's `POST /search/metadata` evaluates `takenBefore` inclusively (`<=`), so exact
/// end-of-month avoids pulling in assets captured at midnight of the following month (RS-043).
pub fn timeline_month_bounds(time_bucket: &str) -> Result<(String, String), String> {
    let (year, month) = parse_timeline_bucket_ym(time_bucket)?;
    let last_day = crate::series::capture::days_in_month(i64::from(year), month)
        .ok_or_else(|| "Invalid month in timeline bucket.".to_string())?;

    Ok((
        format!("{year:04}-{month:02}-01T00:00:00.000Z"),
        format!("{year:04}-{month:02}-{last_day:02}T23:59:59.999Z"),
    ))
}

/// Computes a `±14h`-padded UTC `(takenAfter, takenBefore)` query window for Immich's
/// `POST /search/metadata` so assets captured near month boundaries in non-UTC timezones
/// (`UTC-12`..`UTC+14`) are returned and then filtered strictly by local calendar month (RS-043).
pub fn timeline_month_query_window(time_bucket: &str) -> Result<(String, String), String> {
    let (start_iso, end_iso) = timeline_month_bounds(time_bucket)?;
    let start_ms = parse_rfc3339_ms(&start_iso)
        .ok_or_else(|| "Invalid start bound in timeline bucket.".to_string())?;
    let end_ms = parse_rfc3339_ms(&end_iso)
        .ok_or_else(|| "Invalid end bound in timeline bucket.".to_string())?;
    Ok((
        format_utc_iso_ms(start_ms - TIMELINE_TZ_PAD_MS),
        format_utc_iso_ms(end_ms + TIMELINE_TZ_PAD_MS),
    ))
}

fn extract_local_ymd(raw: &str) -> Option<(i32, u32, u32)> {
    let s = raw.trim();
    if !s.is_ascii() || s.len() < 10 {
        return None;
    }
    let b = s.as_bytes();
    if !((b[4] == b'-' && b[7] == b'-') || (b[4] == b':' && b[7] == b':')) {
        return None;
    }
    if !b[0..4].iter().all(u8::is_ascii_digit)
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || !b[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let year: i32 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let max_day = crate::series::capture::days_in_month(i64::from(year), month)?;
    if !(1..=max_day).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

fn extract_local_ym(raw: &str) -> Option<(i32, u32)> {
    extract_local_ymd(raw).map(|(y, m, _)| (y, m))
}

fn extract_day_bucket(raw: &str) -> Option<String> {
    let (year, month, day) = extract_local_ymd(raw)?;
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// Returns `true` when `asset`'s local calendar `YYYY-MM` matches `(year, month)`,
/// preferring `asset.local_date_time`, then `exif_info.date_time_original`, then `file_created_at` (RS-043).
pub fn asset_matches_timeline_month(asset: &ImmichAsset, year: i32, month: u32) -> bool {
    let local_ym = asset
        .local_date_time
        .as_deref()
        .and_then(extract_local_ym)
        .or_else(|| {
            asset
                .exif_info
                .as_ref()
                .and_then(|e| e.date_time_original.as_deref())
                .and_then(extract_local_ym)
        })
        .or_else(|| asset.file_created_at.as_deref().and_then(extract_local_ym));
    local_ym == Some((year, month))
}

/// Strictly parses an RFC 3339 timestamp (with optional fractional seconds and timezone offset)
/// into Unix epoch milliseconds (RS-045).
pub fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    crate::series::capture::parse_rfc3339_ms(input)
}

fn asset_ext_and_kind(asset: &ImmichAsset) -> Option<(String, String, MediaKind)> {
    let p = Path::new(&asset.original_file_name);
    let ext = p.extension()?.to_str()?;
    let kind = classify_extension(ext)?;
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&asset.original_file_name)
        .to_string();
    Some((stem, ext.to_ascii_uppercase(), kind))
}

fn is_raw_asset(asset: &ImmichAsset) -> bool {
    asset_ext_and_kind(asset).is_some_and(|(_, _, kind)| kind == MediaKind::Raw)
}

fn is_standard_asset(asset: &ImmichAsset) -> bool {
    asset_ext_and_kind(asset).is_some_and(|(_, _, kind)| kind == MediaKind::Standard)
}

fn is_supported_image_asset(asset: &ImmichAsset) -> bool {
    asset.kind == "IMAGE" && !asset.is_trashed && asset_ext_and_kind(asset).is_some()
}

fn asset_to_media_file(asset: &ImmichAsset) -> Option<MediaFile> {
    let (stem, ext, kind) = asset_ext_and_kind(asset)?;
    let size_bytes = asset
        .exif_info
        .as_ref()
        .and_then(|e| e.file_size_in_byte)
        .unwrap_or(0);
    let modified_ms = asset
        .file_created_at
        .as_deref()
        .and_then(parse_rfc3339_ms)
        .or_else(|| {
            asset
                .exif_info
                .as_ref()
                .and_then(|e| e.date_time_original.as_deref())
                .and_then(|dt| crate::series::capture::parse_capture_timestamp_ms(dt, None))
        })
        .or_else(|| asset.file_modified_at.as_deref().and_then(parse_rfc3339_ms))
        .or_else(|| asset.created_at.as_deref().and_then(parse_rfc3339_ms))
        .unwrap_or(0);

    Some(MediaFile {
        path: immich_path(&asset.id),
        file_name: asset.original_file_name.clone(),
        stem,
        ext,
        kind,
        size_bytes,
        modified_ms,
    })
}

fn asset_day_bucket(asset: &ImmichAsset) -> String {
    asset
        .local_date_time
        .as_deref()
        .and_then(extract_day_bucket)
        .or_else(|| {
            asset
                .exif_info
                .as_ref()
                .and_then(|e| e.date_time_original.as_deref())
                .and_then(extract_day_bucket)
        })
        .or_else(|| {
            asset
                .file_created_at
                .as_deref()
                .and_then(extract_day_bucket)
        })
        .or_else(|| {
            asset
                .file_modified_at
                .as_deref()
                .and_then(extract_day_bucket)
        })
        .unwrap_or_default()
}

/// Maps Immich's server-extracted EXIF payload into RapidSelect's `ExifInfo`.
pub fn map_immich_exif(info: Option<&ImmichExifInfo>) -> ExifInfo {
    let Some(e) = info else {
        return ExifInfo {
            orientation: 1,
            ..Default::default()
        };
    };

    let orientation = e
        .orientation
        .as_deref()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|v| (1..=8).contains(v))
        .unwrap_or(1);

    let camera = format_camera(e.make.as_deref(), e.model.as_deref());

    let lens = e
        .lens_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let focal_length = e.focal_length.and_then(format_focal_length);
    let aperture = e.f_number.and_then(format_aperture);

    let shutter_speed = e
        .exposure_time
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.ends_with('s') {
                s.to_string()
            } else {
                format!("{s} s")
            }
        });

    let iso = e.iso.filter(|&v| v > 0).map(|v| format!("ISO {v}"));

    let date_taken = e
        .date_time_original
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if let (Some(date), Some(time)) = (s.get(0..10), s.get(11..19)) {
                format!("{date} {time}")
            } else {
                s.to_string()
            }
        });

    ExifInfo {
        orientation,
        camera,
        lens,
        focal_length,
        aperture,
        shutter_speed,
        iso,
        date_taken,
        width: e.exif_image_width,
        height: e.exif_image_height,
    }
}

struct StackIndex {
    stacks: Vec<ImmichStack>,
    by_asset: HashMap<String, usize>,
}

impl StackIndex {
    fn new(stacks: Vec<ImmichStack>) -> Self {
        let by_asset = stacks
            .iter()
            .enumerate()
            .flat_map(|(i, s)| s.assets.iter().map(move |a| (a.id.clone(), i)))
            .collect();
        Self { stacks, by_asset }
    }

    fn primary_of(&self, asset: &ImmichAsset) -> Option<&str> {
        let stack = &self.stacks[*self.by_asset.get(&asset.id)?];
        (stack.primary_asset_id != asset.id).then_some(stack.primary_asset_id.as_str())
    }

    fn companions<'a>(&'a self, asset: &'a ImmichAsset) -> impl Iterator<Item = &'a ImmichAsset> {
        self.by_asset
            .get(&asset.id)
            .map(|&i| self.stacks[i].assets.as_slice())
            .unwrap_or_default()
            .iter()
            .filter(move |a| a.id != asset.id && !a.is_trashed)
    }

    fn stack_member_assets<'a>(&'a self, asset: &'a ImmichAsset) -> Vec<&'a ImmichAsset> {
        self.by_asset
            .get(&asset.id)
            .map(|&i| {
                self.stacks[i]
                    .assets
                    .iter()
                    .filter(|a| !a.is_trashed)
                    .collect()
            })
            .unwrap_or_else(|| vec![asset])
    }

    fn stack_members(&self, asset: &ImmichAsset) -> Vec<String> {
        self.stack_member_assets(asset)
            .into_iter()
            .map(|a| a.id.clone())
            .collect()
    }

    /// Selects the deterministic metadata target asset for a stack so RapidRAW's `"rapidraw"`
    /// metadata key always lands on the exact same Immich asset ID regardless of API array order
    /// (RS-041). Unlike upstream RapidRAW (which prefers a locally cached RAW via `max_by_key`),
    /// RapidSelect does not inspect RapidRAW's private disk cache and therefore uses deterministic
    /// primary/timestamp/UUID ordering:
    /// 1. If `listed` is RAW, return `listed`.
    /// 2. Otherwise collect all non-trashed RAW companions in the stack and prefer:
    ///    (a) the stack's `primary_asset_id` if it is RAW, else
    ///    (b) the earliest capture timestamp (`file_created_at`, falling back to `created_at`), else
    ///    (c) the lexicographically smallest `id`.
    /// 3. If no RAW members exist in the stack, prefer the earliest-uploaded companion sharing
    ///    the same `file_created_at` (breaking ties by `id`), or fall back to `listed`.
    fn source<'a>(&'a self, listed: &'a ImmichAsset) -> &'a ImmichAsset {
        if is_raw_asset(listed) {
            return listed;
        }
        let primary_id = self
            .by_asset
            .get(&listed.id)
            .map(|&i| self.stacks[i].primary_asset_id.as_str());
        let raw_companions: Vec<&ImmichAsset> = self
            .companions(listed)
            .filter(|a| is_raw_asset(a))
            .collect();
        if !raw_companions.is_empty() {
            if let Some(pid) = primary_id
                && let Some(&primary_raw) = raw_companions.iter().find(|a| a.id == pid)
            {
                return primary_raw;
            }
            return raw_companions
                .into_iter()
                .min_by(|a, b| {
                    let ts = |asset: &ImmichAsset| {
                        asset
                            .file_created_at
                            .as_deref()
                            .and_then(parse_rfc3339_ms)
                            .or_else(|| asset.created_at.as_deref().and_then(parse_rfc3339_ms))
                            .unwrap_or(i64::MAX)
                    };
                    ts(a).cmp(&ts(b)).then_with(|| a.id.cmp(&b.id))
                })
                .unwrap_or(listed);
        }
        let taken = listed.file_created_at.as_deref().and_then(parse_rfc3339_ms);
        let uploaded = listed.created_at.as_deref().and_then(parse_rfc3339_ms);
        self.companions(listed)
            .filter(|a| {
                taken.is_some()
                    && a.file_created_at.as_deref().and_then(parse_rfc3339_ms) == taken
                    && matches!(
                        (a.created_at.as_deref().and_then(parse_rfc3339_ms), uploaded),
                        (Some(a_up), Some(u)) if a_up < u
                    )
            })
            .min_by(|a, b| {
                let ua = a
                    .created_at
                    .as_deref()
                    .and_then(parse_rfc3339_ms)
                    .unwrap_or(i64::MAX);
                let ub = b
                    .created_at
                    .as_deref()
                    .and_then(parse_rfc3339_ms)
                    .unwrap_or(i64::MAX);
                ua.cmp(&ub).then_with(|| a.id.cmp(&b.id))
            })
            .unwrap_or(listed)
    }

    fn companion_standard<'a>(
        &'a self,
        listed: &'a ImmichAsset,
        source: &'a ImmichAsset,
    ) -> Option<&'a ImmichAsset> {
        if source.id != listed.id && is_standard_asset(listed) {
            return Some(listed);
        }
        self.companions(source)
            .find(|a| a.id != source.id && is_standard_asset(a))
    }
}

fn without_sorted_stacks(assets: Vec<ImmichAsset>, stacks: &StackIndex) -> Vec<ImmichAsset> {
    let unsorted: HashSet<&str> = assets.iter().map(|a| a.id.as_str()).collect();
    let sorted: HashSet<String> = assets
        .iter()
        .filter(|a| {
            stacks
                .companions(a)
                .any(|c| !unsorted.contains(c.id.as_str()))
        })
        .map(|a| a.id.clone())
        .collect();
    assets
        .into_iter()
        .filter(|a| !sorted.contains(&a.id))
        .collect()
}

pub fn resolve_assets_with_stacks(
    assets: Vec<ImmichAsset>,
    stacks_raw: Vec<ImmichStack>,
    not_in_album: bool,
) -> (Vec<ImmichEntry>, HashMap<String, ImmichAsset>) {
    let stacks = StackIndex::new(stacks_raw);
    let filtered: Vec<ImmichAsset> = assets
        .into_iter()
        .filter(is_supported_image_asset)
        .collect();
    let filtered = if not_in_album {
        without_sorted_stacks(filtered, &stacks)
    } else {
        filtered
    };

    let listed_ids: HashSet<String> = filtered.iter().map(|a| a.id.clone()).collect();
    let filtered_by_id: HashMap<&str, &ImmichAsset> =
        filtered.iter().map(|a| (a.id.as_str(), a)).collect();
    let mut seen_sources: HashSet<String> = HashSet::new();
    let mut entries = Vec::with_capacity(filtered.len());
    let mut assets_by_id: HashMap<String, ImmichAsset> = HashMap::new();

    for listed in &filtered {
        if stacks
            .primary_of(listed)
            .is_some_and(|primary| listed_ids.contains(primary))
        {
            continue;
        }
        let source = stacks.source(listed);
        let Some(source_mf) = asset_to_media_file(source) else {
            continue;
        };
        if !seen_sources.insert(source.id.clone()) {
            continue;
        }

        let companion_asset = stacks.companion_standard(listed, source);
        let companion_mf = companion_asset.and_then(asset_to_media_file);
        let members = stacks.stack_members(listed);

        // Populate all non-trashed stack members (preserving richer `/search/metadata` copies
        // when available) in addition to `source`, `listed`, and `companion_asset` (RS-039).
        let source_entry = filtered_by_id
            .get(source.id.as_str())
            .copied()
            .unwrap_or(source);
        assets_by_id.insert(source_entry.id.clone(), source_entry.clone());
        assets_by_id.insert(listed.id.clone(), listed.clone());
        if let Some(comp) = companion_asset {
            let comp_entry = filtered_by_id
                .get(comp.id.as_str())
                .copied()
                .unwrap_or(comp);
            assets_by_id.insert(comp_entry.id.clone(), comp_entry.clone());
        }
        for member in stacks.stack_member_assets(listed) {
            let member_entry = filtered_by_id
                .get(member.id.as_str())
                .copied()
                .unwrap_or(member);
            assets_by_id.insert(member_entry.id.clone(), member_entry.clone());
        }

        entries.push(ImmichEntry {
            source: source_mf,
            companion_std: companion_mf,
            listed_asset_id: listed.id.clone(),
            stack_member_ids: members,
            day_bucket: asset_day_bucket(source),
            camera_key: asset_camera_key(source),
            original_dir: asset_original_dir(source),
        });
    }

    (entries, assets_by_id)
}

fn single_immich_shot(
    file: &MediaFile,
    preview_path: String,
    sidecars: &HashMap<String, SidecarSummary>,
) -> Shot {
    let summary = sidecars.get(&file.path).cloned().unwrap_or_default();
    let (raw_file, jpg_file) = match file.kind {
        MediaKind::Raw => (Some(file.clone()), None),
        MediaKind::Standard => (None, Some(file.clone())),
    };
    let raw_summary = (file.kind == MediaKind::Raw).then(|| summary.clone());
    let jpg_summary = (file.kind == MediaKind::Standard).then(|| summary.clone());
    Shot {
        id: file.path.clone(),
        stem: file.stem.clone(),
        display_name: file.file_name.clone(),
        primary_path: file.path.clone(),
        preview_path,
        raw_file,
        jpg_file,
        is_pair: false,
        flag: summary.flag,
        rating: summary.rating,
        color_label: summary.color_label,
        has_edits: summary.has_edits,
        modified_ms: file.modified_ms,
        size_bytes: file.size_bytes,
        raw_summary,
        jpg_summary,
    }
}

fn paired_immich_shot(
    raw: &MediaFile,
    jpg: &MediaFile,
    preview_path: String,
    sidecars: &HashMap<String, SidecarSummary>,
) -> Shot {
    let raw_summary = sidecars.get(&raw.path).cloned().unwrap_or_default();
    let jpg_summary = sidecars.get(&jpg.path).cloned().unwrap_or_default();
    let flag = raw_summary.flag.or(jpg_summary.flag);
    let rating = if raw_summary.rating > 0 {
        raw_summary.rating
    } else {
        jpg_summary.rating
    };
    let color_label = raw_summary
        .color_label
        .clone()
        .or_else(|| jpg_summary.color_label.clone());
    let has_edits = raw_summary.has_edits || jpg_summary.has_edits;

    Shot {
        id: format!("pair::{}", raw.path),
        stem: raw.stem.clone(),
        display_name: raw.file_name.clone(),
        primary_path: raw.path.clone(),
        preview_path,
        raw_file: Some(raw.clone()),
        jpg_file: Some(jpg.clone()),
        is_pair: true,
        flag,
        rating,
        color_label,
        has_edits,
        modified_ms: raw.modified_ms,
        size_bytes: raw.size_bytes + jpg.size_bytes,
        raw_summary: Some(raw_summary),
        jpg_summary: Some(jpg_summary),
    }
}

pub fn build_immich_shots(
    listing: &ActiveImmichListing,
    mode: ViewMode,
    sort_by: SortBy,
) -> Vec<Shot> {
    let sidecars = &listing.sidecars;
    let mut shots = Vec::with_capacity(listing.entries.len());

    match mode {
        ViewMode::RawOnly => {
            for e in &listing.entries {
                if e.source.kind == MediaKind::Raw {
                    shots.push(single_immich_shot(
                        &e.source,
                        e.source.path.clone(),
                        sidecars,
                    ));
                }
            }
        }
        ViewMode::JpgOnly => {
            for e in &listing.entries {
                if e.source.kind == MediaKind::Standard {
                    shots.push(single_immich_shot(
                        &e.source,
                        immich_path(&e.listed_asset_id),
                        sidecars,
                    ));
                } else if let Some(comp) = &e.companion_std {
                    shots.push(single_immich_shot(comp, comp.path.clone(), sidecars));
                }
            }
        }
        ViewMode::AllSeparate => {
            for e in &listing.entries {
                shots.push(single_immich_shot(
                    &e.source,
                    e.source.path.clone(),
                    sidecars,
                ));
                if let Some(comp) = &e.companion_std {
                    shots.push(single_immich_shot(comp, comp.path.clone(), sidecars));
                }
            }
        }
        ViewMode::SmartPair => {
            type ImmichPairGroup<'a> = (Vec<&'a ImmichEntry>, Vec<&'a ImmichEntry>);
            // Already-stacked RAW+JPG pairs from Immich are authoritative; unstacked singles
            // require exact stem + day bucket + compatible timestamp, camera, and folder metadata.
            let mut unstacked_groups: BTreeMap<(String, String), ImmichPairGroup<'_>> =
                BTreeMap::new();

            for e in &listing.entries {
                if let Some(comp) = &e.companion_std
                    && e.source.kind == MediaKind::Raw
                {
                    shots.push(paired_immich_shot(
                        &e.source,
                        comp,
                        immich_path(&e.listed_asset_id),
                        sidecars,
                    ));
                    continue;
                }
                let key = (e.day_bucket.clone(), e.source.stem.clone());
                let bucket = unstacked_groups.entry(key).or_default();
                match e.source.kind {
                    MediaKind::Raw => bucket.0.push(e),
                    MediaKind::Standard => bucket.1.push(e),
                }
            }

            for (_key, (mut raws, mut stds)) in unstacked_groups {
                stds.sort_by_key(|e| jpg_priority(&e.source.ext));
                raws.sort_by(|a, b| a.source.ext.cmp(&b.source.ext));

                if raws.is_empty() {
                    for s in stds {
                        shots.push(single_immich_shot(
                            &s.source,
                            immich_path(&s.listed_asset_id),
                            sidecars,
                        ));
                    }
                    continue;
                }

                // Only pair unambiguous 1-to-1 compatible unstacked matches; keep ambiguous or
                // mismatched candidates separate so destructive actions never delete the wrong asset.
                let mut used_stds = vec![false; stds.len()];
                for raw in &raws {
                    let matching_stds: Vec<usize> = stds
                        .iter()
                        .enumerate()
                        .filter(|(idx, s)| !used_stds[*idx] && unstacked_pair_compatible(raw, s))
                        .map(|(idx, _)| idx)
                        .collect();
                    let matching_raws_for_first = matching_stds.first().map(|&std_idx| {
                        raws.iter()
                            .filter(|r| unstacked_pair_compatible(r, stds[std_idx]))
                            .count()
                    });

                    if matching_stds.len() == 1 && matching_raws_for_first == Some(1) {
                        let std_idx = matching_stds[0];
                        used_stds[std_idx] = true;
                        let companion_jpg = stds[std_idx];
                        shots.push(paired_immich_shot(
                            &raw.source,
                            &companion_jpg.source,
                            companion_jpg.source.path.clone(),
                            sidecars,
                        ));
                    } else {
                        shots.push(single_immich_shot(
                            &raw.source,
                            immich_path(&raw.listed_asset_id),
                            sidecars,
                        ));
                    }
                }
                for (idx, s) in stds.into_iter().enumerate() {
                    if !used_stds[idx] {
                        shots.push(single_immich_shot(
                            &s.source,
                            immich_path(&s.listed_asset_id),
                            sidecars,
                        ));
                    }
                }
            }
        }
    }

    sort_shots(&mut shots, sort_by);
    shots
}

pub async fn fetch_listing(
    client: &ImmichClient,
    filter: &ImmichSourceFilter,
) -> Result<ActiveImmichListing, String> {
    let mut query: Value = json!({
        "order": "desc",
        "withExif": true,
    });
    let mut timeline_ym: Option<(i32, u32)> = None;
    let (source_label, album_id, not_in_album) = match filter {
        ImmichSourceFilter::Album {
            album_id,
            album_name,
        } => {
            if !is_valid_uuid(album_id) {
                return Err("Invalid Immich album ID.".to_string());
            }
            query["albumIds"] = json!([album_id]);
            (album_name.clone(), Some(album_id.clone()), false)
        }
        ImmichSourceFilter::TimelineMonth { time_bucket, label } => {
            let (year, month) = parse_timeline_bucket_ym(time_bucket)?;
            let (after, before) = timeline_month_query_window(time_bucket)?;
            query["takenAfter"] = json!(after);
            query["takenBefore"] = json!(before);
            timeline_ym = Some((year, month));
            (label.clone(), None, false)
        }
        ImmichSourceFilter::NotInAlbum { label } => {
            query["isNotInAlbum"] = json!(true);
            (
                label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Not in Album")
                    .to_string(),
                None,
                true,
            )
        }
    };

    let (mut assets, stacks) = if album_id.is_some() {
        // Albums can contain both timeline and archived assets; query both visibilities
        // concurrently and deduplicate by asset ID while preserving order (RS-044).
        let mut timeline_query = query.clone();
        timeline_query["visibility"] = json!("timeline");
        let mut archive_query = query;
        archive_query["visibility"] = json!("archive");

        let c_timeline = client.clone();
        let c_archive = client.clone();
        let c_stacks = client.clone();
        let timeline_task =
            tokio::spawn(async move { c_timeline.search_metadata(timeline_query).await });
        let archive_task =
            tokio::spawn(async move { c_archive.search_metadata(archive_query).await });
        let stacks_task = tokio::spawn(async move { c_stacks.stacks().await });

        let timeline_assets = match timeline_task.await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                archive_task.abort();
                stacks_task.abort();
                return Err(e);
            }
            Err(e) => {
                archive_task.abort();
                stacks_task.abort();
                return Err(format!("Immich timeline search task failed: {e}"));
            }
        };
        let archive_assets = match archive_task.await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                stacks_task.abort();
                return Err(e);
            }
            Err(e) => {
                stacks_task.abort();
                return Err(format!("Immich archive search task failed: {e}"));
            }
        };
        let stacks = stacks_task
            .await
            .map_err(|e| format!("Immich stacks task failed: {e}"))??;

        let mut seen_ids = HashSet::with_capacity(timeline_assets.len() + archive_assets.len());
        let mut merged = Vec::with_capacity(timeline_assets.len() + archive_assets.len());
        for asset in timeline_assets.into_iter().chain(archive_assets) {
            if seen_ids.insert(asset.id.clone()) {
                merged.push(asset);
            }
        }
        (merged, stacks)
    } else {
        let c_search = client.clone();
        let c_stacks = client.clone();
        let search_task = tokio::spawn(async move { c_search.search_metadata(query).await });
        let stacks_task = tokio::spawn(async move { c_stacks.stacks().await });

        let assets = match search_task.await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                stacks_task.abort();
                return Err(e);
            }
            Err(e) => {
                stacks_task.abort();
                return Err(format!("Immich metadata search task failed: {e}"));
            }
        };
        let stacks = stacks_task
            .await
            .map_err(|e| format!("Immich stacks task failed: {e}"))??;
        (assets, stacks)
    };

    if let Some((year, month)) = timeline_ym {
        assets.retain(|a| asset_matches_timeline_month(a, year, month));
    }

    let (entries, assets_by_id) = resolve_assets_with_stacks(assets, stacks, not_in_album);

    Ok(ActiveImmichListing {
        source_label,
        album_id,
        entries,
        sidecars: HashMap::new(),
        assets_by_id,
        mutated_paths: HashSet::new(),
    })
}

/// Loads RapidRAW `"rapidraw"` metadata for all primary assets in the background so opening
/// large Immich albums or months stays instantaneous (< 0.5 s).
pub fn spawn_metadata_loader(
    app_handle: AppHandle,
    immich_state: Arc<ImmichState>,
    session: Arc<ImmichSession>,
    generation: u64,
    target_asset_ids: Vec<String>,
) {
    if target_asset_ids.is_empty() {
        let _ = app_handle.emit(
            "immich-metadata-batch",
            ImmichMetadataBatchEvent {
                generation,
                updates: Vec::new(),
                done: true,
                failed_count: 0,
            },
        );
        return;
    }

    tauri::async_runtime::spawn(async move {
        let sem = Arc::new(Semaphore::new(METADATA_FETCH_CONCURRENCY));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<MetadataFetchItem>(64);

        let state_for_tasks = Arc::clone(&immich_state);
        let producer = tauri::async_runtime::spawn(async move {
            for asset_id in target_asset_ids {
                if state_for_tasks.current_generation() != generation {
                    break;
                }
                let Ok(permit) = sem.clone().acquire_owned().await else {
                    break;
                };
                let client = session.client.clone();
                let tx_inner = tx.clone();
                let state_check = Arc::clone(&state_for_tasks);
                tauri::async_runtime::spawn(async move {
                    let _permit = permit;
                    if state_check.current_generation() != generation {
                        return;
                    }
                    let item = match client.get_metadata(&asset_id, RAPIDRAW_METADATA_KEY).await {
                        Ok(Some(entry)) => {
                            match serde_json::from_value::<ImageMetadata>(entry.value) {
                                Ok(meta) => MetadataFetchItem::Found(ImmichMetadataUpdate {
                                    path: immich_path(&asset_id),
                                    summary: meta.summary(),
                                }),
                                Err(_) => MetadataFetchItem::Failed,
                            }
                        }
                        Ok(None) => MetadataFetchItem::Missing,
                        Err(_) => MetadataFetchItem::Failed,
                    };
                    let _ = tx_inner.send(item).await;
                });
            }
        });

        let mut pending: Vec<ImmichMetadataUpdate> = Vec::with_capacity(METADATA_BATCH_SIZE);
        let mut failed_count: usize = 0;
        while let Some(item) = rx.recv().await {
            if immich_state.current_generation() != generation {
                return;
            }
            match item {
                MetadataFetchItem::Found(upd) => {
                    if immich_state.apply_background_metadata(
                        generation,
                        &upd.path,
                        upd.summary.clone(),
                    ) {
                        pending.push(upd);
                        if pending.len() >= METADATA_BATCH_SIZE {
                            let batch = std::mem::take(&mut pending);
                            let _ = app_handle.emit(
                                "immich-metadata-batch",
                                ImmichMetadataBatchEvent {
                                    generation,
                                    updates: batch,
                                    done: false,
                                    failed_count: 0,
                                },
                            );
                        }
                    }
                }
                MetadataFetchItem::Missing => {}
                MetadataFetchItem::Failed => {
                    failed_count += 1;
                }
            }
        }
        let _ = producer.await;

        if immich_state.current_generation() == generation {
            let _ = app_handle.emit(
                "immich-metadata-batch",
                ImmichMetadataBatchEvent {
                    generation,
                    updates: pending,
                    done: true,
                    failed_count,
                },
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_asset(id: &str, name: &str, created: &str) -> ImmichAsset {
        ImmichAsset {
            id: id.to_string(),
            kind: "IMAGE".to_string(),
            original_file_name: name.to_string(),
            original_path: None,
            file_modified_at: Some(created.to_string()),
            file_created_at: Some(created.to_string()),
            local_date_time: None,
            created_at: Some(created.to_string()),
            is_trashed: false,
            owner_id: "user-1".to_string(),
            visibility: Some("timeline".to_string()),
            exif_info: None,
        }
    }

    #[test]
    fn computes_timeline_month_bounds_including_leap_years_and_december_rollover() {
        assert_eq!(
            timeline_month_bounds("2026-11-01T00:00:00.000Z").unwrap(),
            (
                "2026-11-01T00:00:00.000Z".to_string(),
                "2026-11-30T23:59:59.999Z".to_string()
            )
        );
        assert_eq!(
            timeline_month_bounds("2026-12-01T00:00:00.000Z").unwrap(),
            (
                "2026-12-01T00:00:00.000Z".to_string(),
                "2026-12-31T23:59:59.999Z".to_string()
            )
        );
        // Leap year vs non-leap year February
        assert_eq!(
            timeline_month_bounds("2024-02-01T00:00:00.000Z").unwrap(),
            (
                "2024-02-01T00:00:00.000Z".to_string(),
                "2024-02-29T23:59:59.999Z".to_string()
            )
        );
        assert_eq!(
            timeline_month_bounds("2026-02-01T00:00:00.000Z").unwrap(),
            (
                "2026-02-01T00:00:00.000Z".to_string(),
                "2026-02-28T23:59:59.999Z".to_string()
            )
        );
        // Padded ±14h UTC query window rolls cleanly across year boundaries
        assert_eq!(
            timeline_month_query_window("2026-12-01T00:00:00.000Z").unwrap(),
            (
                "2026-11-30T10:00:00.000Z".to_string(),
                "2027-01-01T13:59:59.999Z".to_string()
            )
        );
    }

    #[test]
    fn timeline_month_matching_handles_midnight_exclusion_and_non_utc_offsets() {
        // Exact midnight 2026-12-01T00:00:00.000Z must NOT match November
        let dec_midnight = fake_asset(
            "11111111-1111-4111-8111-111111111111",
            "DEC01.ARW",
            "2026-12-01T00:00:00.000Z",
        );
        assert!(!asset_matches_timeline_month(&dec_midnight, 2026, 11));
        assert!(asset_matches_timeline_month(&dec_midnight, 2026, 12));

        // 2026-11-01T00:30:00+02:00 is Oct 31 22:30 UTC, but locally belongs to November
        let mut nov_plus2 = fake_asset(
            "22222222-2222-4222-8222-222222222222",
            "NOV_PLUS2.ARW",
            "2026-10-31T22:30:00.000Z",
        );
        nov_plus2.local_date_time = Some("2026-11-01T00:30:00.000Z".to_string());
        nov_plus2.exif_info = Some(ImmichExifInfo {
            date_time_original: Some("2026-11-01T00:30:00+02:00".to_string()),
            ..Default::default()
        });
        assert!(asset_matches_timeline_month(&nov_plus2, 2026, 11));
        assert!(!asset_matches_timeline_month(&nov_plus2, 2026, 10));

        // 2026-10-31T23:30:00-05:00 is Nov 1 04:30 UTC, but locally belongs to October
        let mut oct_minus5 = fake_asset(
            "33333333-3333-4333-8333-333333333333",
            "OCT_MINUS5.ARW",
            "2026-11-01T04:30:00.000Z",
        );
        oct_minus5.exif_info = Some(ImmichExifInfo {
            date_time_original: Some("2026-10-31T23:30:00-05:00".to_string()),
            ..Default::default()
        });
        assert!(asset_matches_timeline_month(&oct_minus5, 2026, 10));
        assert!(!asset_matches_timeline_month(&oct_minus5, 2026, 11));
    }

    #[test]
    fn parses_rfc3339_timestamps_accurately() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ms("2026-01-01T00:00:00Z"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-01-01T00:00:00.5Z"),
            Some(1_767_225_600_500)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-01-01T00:00:00.34Z"),
            Some(1_767_225_600_340)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-01-01T00:00:00.349Z"),
            Some(1_767_225_600_349)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-01-01T02:00:00+02:00"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2025-12-31T19:00:00-05:00"),
            Some(1_767_225_600_000)
        );
        // Invalid calendar dates and offsets must be rejected
        assert_eq!(parse_rfc3339_ms("2026-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-04-31T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T25:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("2026-01-01T00:00:00+25:99"), None);
    }

    #[test]
    fn authoritative_immich_date_priority_uses_file_created_at_for_epoch_and_local_date_for_day_bucket()
     {
        let mut asset = fake_asset(
            "11111111-1111-4111-8111-111111111111",
            "DSC0050.ARW",
            "2026-10-31T22:30:00.500Z",
        );
        asset.local_date_time = Some("2026-11-01T00:30:00.500Z".to_string());
        asset.exif_info = Some(ImmichExifInfo {
            date_time_original: Some("2026-11-01T00:30:00+00:00".to_string()),
            ..Default::default()
        });

        let mf = asset_to_media_file(&asset).unwrap();
        assert_eq!(
            mf.modified_ms,
            parse_rfc3339_ms("2026-10-31T22:30:00.500Z").unwrap()
        );
        assert_eq!(asset_day_bucket(&asset), "2026-11-01");
    }

    #[test]
    fn multi_raw_stack_source_selection_is_deterministic_across_array_orders() {
        let jpg_id = "11111111-1111-4111-8111-111111111111";
        let raw_early_id = "99999999-9999-4999-8999-999999999999";
        let raw_late_id = "22222222-2222-4222-8222-222222222222";
        let raw_tie_a = "33333333-3333-4333-8333-333333333333";
        let raw_tie_b = "44444444-4444-4444-8444-444444444444";

        let jpg = fake_asset(jpg_id, "DSC0001.JPG", "2026-11-10T10:00:05Z");
        let raw_early = fake_asset(raw_early_id, "DSC0001_A.ARW", "2026-11-10T10:00:01Z");
        let raw_late = fake_asset(raw_late_id, "DSC0001_B.DNG", "2026-11-10T10:00:02Z");

        // 1. Non-RAW primary + multiple RAWs with distinct timestamps -> always picks earliest RAW
        let s_fwd = StackIndex::new(vec![ImmichStack {
            primary_asset_id: jpg_id.to_string(),
            assets: vec![jpg.clone(), raw_early.clone(), raw_late.clone()],
        }]);
        let s_rev = StackIndex::new(vec![ImmichStack {
            primary_asset_id: jpg_id.to_string(),
            assets: vec![raw_late.clone(), raw_early.clone(), jpg.clone()],
        }]);
        assert_eq!(s_fwd.source(&jpg).id, raw_early_id);
        assert_eq!(s_rev.source(&jpg).id, raw_early_id);

        // 2. Identical timestamps -> breaks tie by lexicographically smallest ID regardless of order
        let tie_a = fake_asset(raw_tie_a, "DSC0002_A.ARW", "2026-11-10T10:00:01Z");
        let tie_b = fake_asset(raw_tie_b, "DSC0002_B.DNG", "2026-11-10T10:00:01Z");
        let s_tie_fwd = StackIndex::new(vec![ImmichStack {
            primary_asset_id: jpg_id.to_string(),
            assets: vec![jpg.clone(), tie_a.clone(), tie_b.clone()],
        }]);
        let s_tie_rev = StackIndex::new(vec![ImmichStack {
            primary_asset_id: jpg_id.to_string(),
            assets: vec![jpg.clone(), tie_b.clone(), tie_a.clone()],
        }]);
        assert_eq!(s_tie_fwd.source(&jpg).id, raw_tie_a);
        assert_eq!(s_tie_rev.source(&jpg).id, raw_tie_a);

        // 3. When stack primary_asset_id is itself a RAW (even if later/larger), prefer it
        let s_primary_raw = StackIndex::new(vec![ImmichStack {
            primary_asset_id: raw_late_id.to_string(),
            assets: vec![raw_early.clone(), raw_late.clone(), jpg.clone()],
        }]);
        assert_eq!(s_primary_raw.source(&jpg).id, raw_late_id);
    }

    #[test]
    fn stack_resolution_prefers_raw_asset_for_rapidraw_metadata_sync() {
        let jpg_id = "11111111-1111-1111-1111-111111111111";
        let raw_id = "22222222-2222-2222-2222-222222222222";
        let jpg = fake_asset(jpg_id, "DSC0001.JPG", "2026-11-10T10:00:00Z");
        let raw = fake_asset(raw_id, "DSC0001.ARW", "2026-11-10T10:00:00Z");

        let stacks = vec![ImmichStack {
            primary_asset_id: jpg_id.to_string(),
            assets: vec![jpg.clone(), raw.clone()],
        }];

        let (entries, _) = resolve_assets_with_stacks(vec![jpg, raw], stacks, false);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source.path, immich_path(raw_id));
        assert_eq!(entries[0].listed_asset_id, jpg_id);
        assert_eq!(
            entries[0].companion_std.as_ref().map(|c| c.path.as_str()),
            Some(immich_path(jpg_id).as_str())
        );
    }

    #[test]
    fn maps_immich_exif_into_rapidselect_format() {
        let info = ImmichExifInfo {
            make: Some("SONY".to_string()),
            model: Some("ILCE-7M4".to_string()),
            lens_model: Some("FE 35mm F1.4 GM".to_string()),
            f_number: Some(1.4),
            exposure_time: Some("1/500".to_string()),
            iso: Some(200),
            focal_length: Some(35.0),
            exif_image_width: Some(7008),
            exif_image_height: Some(4672),
            file_size_in_byte: Some(38_000_000),
            date_time_original: Some("2026-11-15T14:22:10+01:00".to_string()),
            orientation: Some("1".to_string()),
            ..Default::default()
        };
        let mapped = map_immich_exif(Some(&info));
        assert_eq!(mapped.camera.as_deref(), Some("SONY ILCE-7M4"));
        assert_eq!(mapped.focal_length.as_deref(), Some("35 mm"));
        assert_eq!(mapped.aperture.as_deref(), Some("f/1.4"));
        assert_eq!(mapped.shutter_speed.as_deref(), Some("1/500 s"));
        assert_eq!(mapped.iso.as_deref(), Some("ISO 200"));
        assert_eq!(mapped.date_taken.as_deref(), Some("2026-11-15 14:22:10"));
    }

    #[test]
    fn not_in_album_excludes_assets_whose_stack_companion_is_already_sorted() {
        let raw_id = "11111111-1111-1111-1111-111111111111";
        let jpg_id = "22222222-2222-2222-2222-222222222222";
        let solo_id = "33333333-3333-3333-3333-333333333333";

        let raw = fake_asset(raw_id, "DSC0001.ARW", "2026-11-10T10:00:00Z");
        let jpg = fake_asset(jpg_id, "DSC0001.JPG", "2026-11-10T10:00:00Z");
        let solo = fake_asset(solo_id, "DSC0002.ARW", "2026-11-10T10:05:00Z");

        // Suppose JPG is already in an album, so Immich's isNotInAlbum search only returns RAW + solo
        let stacks = vec![ImmichStack {
            primary_asset_id: jpg_id.to_string(),
            assets: vec![jpg, raw.clone()],
        }];

        let (entries, _) = resolve_assets_with_stacks(vec![raw, solo], stacks, true);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source.path, immich_path(solo_id));
    }

    #[test]
    fn builds_immich_shots_across_all_view_modes_and_unstacked_pairs() {
        use crate::sidecar::ImageFlag;

        let stacked_raw_id = "11111111-1111-1111-1111-111111111111";
        let stacked_jpg_id = "22222222-2222-2222-2222-222222222222";
        let unstacked_raw_id = "33333333-3333-3333-3333-333333333333";
        let unstacked_jpg_id = "44444444-4444-4444-4444-444444444444";
        let other_day_jpg_id = "55555555-5555-5555-5555-555555555555";

        let stacked_raw = fake_asset(stacked_raw_id, "IMG_0001.ARW", "2026-11-10T10:00:00Z");
        let stacked_jpg = fake_asset(stacked_jpg_id, "IMG_0001.JPG", "2026-11-10T10:00:00Z");
        let unstacked_raw = fake_asset(unstacked_raw_id, "IMG_0002.ARW", "2026-11-10T11:00:00Z");
        let unstacked_jpg = fake_asset(unstacked_jpg_id, "IMG_0002.JPG", "2026-11-10T11:00:00Z");
        // Same stem as IMG_0002, but different day -> must NOT merge with IMG_0002.ARW!
        let other_day_jpg = fake_asset(other_day_jpg_id, "IMG_0002.JPG", "2026-11-11T11:00:00Z");

        let stacks = vec![ImmichStack {
            primary_asset_id: stacked_jpg_id.to_string(),
            assets: vec![stacked_jpg.clone(), stacked_raw.clone()],
        }];

        let (entries, assets_by_id) = resolve_assets_with_stacks(
            vec![
                stacked_jpg,
                stacked_raw,
                unstacked_raw,
                unstacked_jpg,
                other_day_jpg,
            ],
            stacks,
            false,
        );

        let mut sidecars = HashMap::new();
        sidecars.insert(
            immich_path(stacked_raw_id),
            SidecarSummary {
                flag: Some(ImageFlag::Pick),
                rating: 5,
                color_label: Some("green".to_string()),
                has_edits: true,
                series_tags: Vec::new(),
            },
        );
        // Sidecar only on unstacked JPG -> SmartPair should fall back to JPG metadata when RAW has none
        sidecars.insert(
            immich_path(unstacked_jpg_id),
            SidecarSummary {
                flag: Some(ImageFlag::Reject),
                rating: 2,
                color_label: None,
                has_edits: false,
                series_tags: Vec::new(),
            },
        );

        let listing = ActiveImmichListing {
            source_label: "Test".to_string(),
            album_id: None,
            entries,
            sidecars,
            assets_by_id,
            mutated_paths: HashSet::new(),
        };

        let smart = build_immich_shots(&listing, ViewMode::SmartPair, SortBy::NameAsc);
        assert_eq!(smart.len(), 3, "2 pairs + 1 different-day JPG");
        let pairs: Vec<&Shot> = smart.iter().filter(|s| s.is_pair).collect();
        assert_eq!(pairs.len(), 2);
        let p1 = pairs.iter().find(|s| s.stem == "IMG_0001").unwrap();
        assert_eq!(p1.primary_path, immich_path(stacked_raw_id));
        assert_eq!(p1.preview_path, immich_path(stacked_jpg_id));
        assert_eq!(p1.flag, Some(ImageFlag::Pick));
        assert_eq!(p1.rating, 5);
        assert!(p1.has_edits);

        let p2 = pairs.iter().find(|s| s.stem == "IMG_0002").unwrap();
        assert_eq!(p2.primary_path, immich_path(unstacked_raw_id));
        assert_eq!(p2.preview_path, immich_path(unstacked_jpg_id));
        assert_eq!(p2.flag, Some(ImageFlag::Reject));
        assert_eq!(p2.rating, 2);

        let raw_only = build_immich_shots(&listing, ViewMode::RawOnly, SortBy::NameAsc);
        assert_eq!(raw_only.len(), 2);
        assert!(
            raw_only
                .iter()
                .all(|s| s.raw_file.is_some() && s.jpg_file.is_none())
        );

        let jpg_only = build_immich_shots(&listing, ViewMode::JpgOnly, SortBy::NameAsc);
        assert_eq!(jpg_only.len(), 3);
        assert!(
            jpg_only
                .iter()
                .all(|s| s.jpg_file.is_some() && s.raw_file.is_none())
        );

        let all_sep = build_immich_shots(&listing, ViewMode::AllSeparate, SortBy::NameAsc);
        assert_eq!(all_sep.len(), 5);
    }

    #[test]
    fn unstacked_immich_smart_pair_rejects_mismatched_camera_time_or_folder() {
        let with_meta =
            |id: &str, name: &str, created: &str, make: &str, model: &str, orig_path: &str| {
                let mut a = fake_asset(id, name, created);
                a.original_path = Some(orig_path.to_string());
                a.exif_info = Some(ImmichExifInfo {
                    make: Some(make.to_string()),
                    model: Some(model.to_string()),
                    date_time_original: Some(created.to_string()),
                    ..Default::default()
                });
                a
            };

        // 1. Different cameras on same day & same stem -> must NOT pair
        let diff_cam_raw = with_meta(
            "11111111-1111-4111-8111-111111111111",
            "IMG_0010.ARW",
            "2026-11-10T10:00:00Z",
            "SONY",
            "ILCE-7M4",
            "/uploads/camA/IMG_0010.ARW",
        );
        let diff_cam_jpg = with_meta(
            "22222222-2222-4222-8222-222222222222",
            "IMG_0010.JPG",
            "2026-11-10T10:00:00Z",
            "Canon",
            "EOS R5",
            "/uploads/camA/IMG_0010.JPG",
        );

        // 2. Same camera & stem on same day, but 2 minutes apart -> must NOT pair
        let diff_time_raw = with_meta(
            "33333333-3333-4333-8333-333333333333",
            "IMG_0020.ARW",
            "2026-11-10T10:00:00Z",
            "SONY",
            "ILCE-7M4",
            "/uploads/camA/IMG_0020.ARW",
        );
        let diff_time_jpg = with_meta(
            "44444444-4444-4444-8444-444444444444",
            "IMG_0020.JPG",
            "2026-11-10T10:02:00Z",
            "SONY",
            "ILCE-7M4",
            "/uploads/camA/IMG_0020.JPG",
        );

        // 3. Same camera & timestamp, but different original folder -> must NOT pair
        let diff_dir_raw = with_meta(
            "55555555-5555-4555-8555-555555555555",
            "IMG_0030.ARW",
            "2026-11-10T10:00:00Z",
            "SONY",
            "ILCE-7M4",
            "/uploads/shoot1/IMG_0030.ARW",
        );
        let diff_dir_jpg = with_meta(
            "66666666-6666-4666-8666-666666666666",
            "IMG_0030.JPG",
            "2026-11-10T10:00:00Z",
            "SONY",
            "ILCE-7M4",
            "/uploads/shoot2/IMG_0030.JPG",
        );

        // 4. Genuine unstacked pair (same stem, camera, folder, within 1 second) -> MUST pair
        let valid_raw = with_meta(
            "77777777-7777-4777-8777-777777777777",
            "IMG_0040.ARW",
            "2026-11-10T12:00:00Z",
            "SONY",
            "ILCE-7M4",
            "/uploads/shoot1/IMG_0040.ARW",
        );
        let valid_jpg = with_meta(
            "88888888-8888-4888-8888-888888888888",
            "IMG_0040.JPG",
            "2026-11-10T12:00:01Z",
            "SONY",
            "ILCE-7M4",
            "/uploads/shoot1/IMG_0040.JPG",
        );

        let (entries, assets_by_id) = resolve_assets_with_stacks(
            vec![
                diff_cam_raw,
                diff_cam_jpg,
                diff_time_raw,
                diff_time_jpg,
                diff_dir_raw,
                diff_dir_jpg,
                valid_raw,
                valid_jpg,
            ],
            Vec::new(),
            false,
        );
        let listing = ActiveImmichListing {
            source_label: "Test".to_string(),
            album_id: None,
            entries,
            sidecars: HashMap::new(),
            assets_by_id,
            mutated_paths: HashSet::new(),
        };

        let shots = build_immich_shots(&listing, ViewMode::SmartPair, SortBy::NameAsc);
        let pairs: Vec<&Shot> = shots.iter().filter(|s| s.is_pair).collect();
        assert_eq!(
            pairs.len(),
            1,
            "only the genuine matching pair should merge, got: {pairs:?}"
        );
        assert_eq!(pairs[0].stem, "IMG_0040");
        assert_eq!(shots.len(), 7);
    }

    #[test]
    fn paired_immich_shot_merges_jpg_has_edits_and_populates_per_file_summaries() {
        use crate::sidecar::ImageFlag;

        let raw_id = "11111111-1111-4111-8111-111111111111";
        let jpg_id = "22222222-2222-4222-8222-222222222222";
        let raw_file = MediaFile {
            path: immich_path(raw_id),
            file_name: "DSC0100.ARW".to_string(),
            stem: "DSC0100".to_string(),
            ext: "ARW".to_string(),
            kind: MediaKind::Raw,
            size_bytes: 30_000_000,
            modified_ms: 1_700_000_000_000,
        };
        let jpg_file = MediaFile {
            path: immich_path(jpg_id),
            file_name: "DSC0100.JPG".to_string(),
            stem: "DSC0100".to_string(),
            ext: "JPG".to_string(),
            kind: MediaKind::Standard,
            size_bytes: 5_000_000,
            modified_ms: 1_700_000_000_000,
        };

        let mut sidecars = HashMap::new();
        let jpg_summary = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 3,
            color_label: Some("blue".to_string()),
            has_edits: true,
            series_tags: Vec::new(),
        };
        sidecars.insert(jpg_file.path.clone(), jpg_summary.clone());

        let shot = paired_immich_shot(&raw_file, &jpg_file, jpg_file.path.clone(), &sidecars);
        assert!(shot.is_pair);
        assert_eq!(shot.flag, Some(ImageFlag::Pick));
        assert_eq!(shot.rating, 3);
        assert_eq!(shot.color_label.as_deref(), Some("blue"));
        assert!(shot.has_edits, "paired shot must merge has_edits from JPG");
        assert_eq!(shot.raw_summary, Some(SidecarSummary::default()));
        assert_eq!(shot.jpg_summary, Some(jpg_summary));

        let single_raw = single_immich_shot(&raw_file, raw_file.path.clone(), &sidecars);
        assert_eq!(single_raw.raw_summary, Some(SidecarSummary::default()));
        assert_eq!(single_raw.jpg_summary, None);

        let single_jpg = single_immich_shot(&jpg_file, jpg_file.path.clone(), &sidecars);
        assert_eq!(single_jpg.raw_summary, None);
        assert!(single_jpg.jpg_summary.as_ref().is_some_and(|s| s.has_edits));
    }

    #[test]
    fn immich_metadata_batch_event_serializes_failed_count() {
        let ev = ImmichMetadataBatchEvent {
            generation: 9,
            updates: Vec::new(),
            done: true,
            failed_count: 3,
        };
        let val = serde_json::to_value(&ev).expect("serialize ImmichMetadataBatchEvent");
        assert_eq!(val["generation"], 9);
        assert_eq!(val["done"], true);
        assert_eq!(val["failedCount"], 3);
    }

    async fn spawn_browse_mock_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(String, String, String) -> (u16, Vec<u8>) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_str.split("\r\n");
                    let req_line = lines.next().unwrap_or_default();
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();

                    let mut content_len = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    while buf.len() < header_end + content_len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(
                        &buf[header_end..(header_end + content_len).min(buf.len())],
                    )
                    .to_string();

                    let (status, resp_body) = handler(method, path, body);
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(&resp_body).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn fetch_listing_album_merges_timeline_and_archived_assets_without_duplicates() {
        let album_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let id_timeline = "11111111-1111-4111-8111-111111111111";
        let id_both = "22222222-2222-4222-8222-222222222222";
        let id_archived = "33333333-3333-4333-8333-333333333333";

        let (base_url, server) = spawn_browse_mock_server(move |_method, path, body| {
            if path == "/api/stacks" {
                return (200, b"[]".to_vec());
            }
            if path == "/api/search/metadata" {
                let req: Value = serde_json::from_str(&body).unwrap_or_default();
                let items = match req["visibility"].as_str() {
                    Some("timeline") => json!([
                        {
                            "id": id_timeline,
                            "type": "IMAGE",
                            "originalFileName": "TL.ARW",
                            "fileCreatedAt": "2026-11-10T10:00:00.000Z",
                            "visibility": "timeline"
                        },
                        {
                            "id": id_both,
                            "type": "IMAGE",
                            "originalFileName": "BOTH.ARW",
                            "fileCreatedAt": "2026-11-10T10:01:00.000Z",
                            "visibility": "timeline"
                        }
                    ]),
                    Some("archive") => json!([
                        {
                            "id": id_both,
                            "type": "IMAGE",
                            "originalFileName": "BOTH.ARW",
                            "fileCreatedAt": "2026-11-10T10:01:00.000Z",
                            "visibility": "archive"
                        },
                        {
                            "id": id_archived,
                            "type": "IMAGE",
                            "originalFileName": "ARCH.ARW",
                            "fileCreatedAt": "2026-11-10T10:02:00.000Z",
                            "visibility": "archive"
                        }
                    ]),
                    _ => json!([]),
                };
                let resp = json!({ "assets": { "items": items, "nextPage": null } });
                return (200, serde_json::to_vec(&resp).unwrap());
            }
            (404, b"{}".to_vec())
        })
        .await;

        let client = ImmichClient::new(&base_url, "test-key", false).unwrap();
        let listing = fetch_listing(
            &client,
            &ImmichSourceFilter::Album {
                album_id: album_id.to_string(),
                album_name: "Mixed Album".to_string(),
            },
        )
        .await
        .unwrap();

        let paths: Vec<&str> = listing
            .entries
            .iter()
            .map(|e| e.source.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                immich_path(id_timeline).as_str(),
                immich_path(id_both).as_str(),
                immich_path(id_archived).as_str(),
            ]
        );

        server.abort();
    }

    #[tokio::test]
    async fn fetch_listing_timeline_month_uses_padded_window_and_filters_by_local_month() {
        let id_nov_plus2 = "11111111-1111-4111-8111-111111111111";
        let id_oct_minus5 = "22222222-2222-4222-8222-222222222222";
        let id_dec_midnight = "33333333-3333-4333-8333-333333333333";

        let (base_url, server) = spawn_browse_mock_server(move |_method, path, body| {
            if path == "/api/stacks" {
                return (200, b"[]".to_vec());
            }
            if path == "/api/search/metadata" {
                let req: Value = serde_json::from_str(&body).unwrap_or_default();
                // Verify ±14h padded UTC bounds are sent to Immich
                assert_eq!(req["takenAfter"], "2026-10-31T10:00:00.000Z");
                assert_eq!(req["takenBefore"], "2026-12-01T13:59:59.999Z");

                let resp = json!({
                    "assets": {
                        "items": [
                            {
                                "id": id_nov_plus2,
                                "type": "IMAGE",
                                "originalFileName": "NOV_PLUS2.ARW",
                                "fileCreatedAt": "2026-10-31T22:30:00.000Z",
                                "localDateTime": "2026-11-01T00:30:00.000Z"
                            },
                            {
                                "id": id_oct_minus5,
                                "type": "IMAGE",
                                "originalFileName": "OCT_MINUS5.ARW",
                                "fileCreatedAt": "2026-11-01T04:30:00.000Z",
                                "localDateTime": "2026-10-31T23:30:00.000Z"
                            },
                            {
                                "id": id_dec_midnight,
                                "type": "IMAGE",
                                "originalFileName": "DEC_MIDNIGHT.ARW",
                                "fileCreatedAt": "2026-12-01T00:00:00.000Z",
                                "localDateTime": "2026-12-01T00:00:00.000Z"
                            }
                        ],
                        "nextPage": null
                    }
                });
                return (200, serde_json::to_vec(&resp).unwrap());
            }
            (404, b"{}".to_vec())
        })
        .await;

        let client = ImmichClient::new(&base_url, "test-key", false).unwrap();
        let listing = fetch_listing(
            &client,
            &ImmichSourceFilter::TimelineMonth {
                time_bucket: "2026-11-01T00:00:00.000Z".to_string(),
                label: "November 2026".to_string(),
            },
        )
        .await
        .unwrap();

        let paths: Vec<&str> = listing
            .entries
            .iter()
            .map(|e| e.source.path.as_str())
            .collect();
        assert_eq!(paths, vec![immich_path(id_nov_plus2).as_str()]);

        server.abort();
    }
}
