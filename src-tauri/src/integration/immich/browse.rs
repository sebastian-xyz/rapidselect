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
    pub total_metadata_targets: usize,
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichMetadataUpdate {
    pub path: String,
    pub summary: SidecarSummary,
}

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImmichMetadataBatchEvent {
    pub generation: u64,
    pub updates: Vec<ImmichMetadataUpdate>,
    pub done: bool,
}

#[derive(Clone, Debug)]
pub struct ImmichEntry {
    pub source: MediaFile,
    pub companion_std: Option<MediaFile>,
    pub listed_asset_id: String,
    pub stack_member_ids: Vec<String>,
    pub day_bucket: String,
}

/// Computes `[takenAfter, takenBefore)` ISO bounds for an Immich timeline month bucket
/// (e.g. `"2026-11-01T00:00:00.000Z"` -> `("2026-11-01T00:00:00.000Z", "2026-12-01T00:00:00.000Z")`).
pub fn timeline_month_bounds(time_bucket: &str) -> Result<(String, String), String> {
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

    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };

    Ok((
        format!("{year:04}-{month:02}-01T00:00:00.000Z"),
        format!("{next_year:04}-{next_month:02}-01T00:00:00.000Z"),
    ))
}

/// Parses an RFC 3339 timestamp prefix (`YYYY-MM-DDTHH:MM:SS`) into Unix epoch milliseconds.
pub fn parse_rfc3339_ms(input: &str) -> Option<i64> {
    let s = input.trim();
    if s.len() < 10 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (hour, min, sec) = if s.len() >= 19 {
        (
            s.get(11..13)?.parse::<i64>().ok().unwrap_or(0),
            s.get(14..16)?.parse::<i64>().ok().unwrap_or(0),
            s.get(17..19)?.parse::<i64>().ok().unwrap_or(0),
        )
    } else {
        (0, 0, 0)
    };

    let tz_offset_secs = if s.len() >= 19 {
        s.get(19..)
            .map(crate::series::capture::parse_tz_offset_secs)
            .unwrap_or(0)
    } else {
        0
    };

    // Howard Hinnant's days-from-civil algorithm (accurate across Gregorian leap years)
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;

    let secs = days_since_epoch * 86_400 + hour * 3_600 + min * 60 + sec - tz_offset_secs;
    Some(secs * 1_000)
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
        .exif_info
        .as_ref()
        .and_then(|e| e.date_time_original.as_deref())
        .and_then(parse_rfc3339_ms)
        .or_else(|| asset.file_created_at.as_deref().and_then(parse_rfc3339_ms))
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
        .exif_info
        .as_ref()
        .and_then(|e| e.date_time_original.as_deref())
        .or(asset.file_created_at.as_deref())
        .or(asset.file_modified_at.as_deref())
        .and_then(|s| s.get(0..10))
        .unwrap_or("")
        .to_string()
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

    fn stack_members(&self, asset: &ImmichAsset) -> Vec<String> {
        self.by_asset
            .get(&asset.id)
            .map(|&i| {
                self.stacks[i]
                    .assets
                    .iter()
                    .filter(|a| !a.is_trashed)
                    .map(|a| a.id.clone())
                    .collect()
            })
            .unwrap_or_else(|| vec![asset.id.clone()])
    }

    /// Mirrors RapidRAW's `StackIndex::source` so the `"rapidraw"` metadata key always lands
    /// on the exact same Immich asset ID (RAW preferred over companion JPG).
    fn source<'a>(&'a self, listed: &'a ImmichAsset) -> &'a ImmichAsset {
        if is_raw_asset(listed) {
            return listed;
        }
        if let Some(raw) = self.companions(listed).find(|a| is_raw_asset(a)) {
            return raw;
        }
        let taken = listed.file_created_at.as_deref().and_then(parse_rfc3339_ms);
        let uploaded = listed.created_at.as_deref().and_then(parse_rfc3339_ms);
        self.companions(listed)
            .filter(|a| {
                taken.is_some()
                    && a.file_created_at.as_deref().and_then(parse_rfc3339_ms) == taken
                    && a.created_at.as_deref().and_then(parse_rfc3339_ms) < uploaded
            })
            .min_by_key(|a| a.created_at.as_deref().and_then(parse_rfc3339_ms))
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

        assets_by_id.insert(source.id.clone(), source.clone());
        assets_by_id.insert(listed.id.clone(), listed.clone());
        if let Some(comp) = companion_asset {
            assets_by_id.insert(comp.id.clone(), comp.clone());
        }

        entries.push(ImmichEntry {
            source: source_mf,
            companion_std: companion_mf,
            listed_asset_id: listed.id.clone(),
            stack_member_ids: members,
            day_bucket: asset_day_bucket(source),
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
    let color_label = raw_summary.color_label.or(jpg_summary.color_label);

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
        has_edits: raw_summary.has_edits,
        modified_ms: raw.modified_ms,
        size_bytes: raw.size_bytes + jpg.size_bytes,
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
            // Already-stacked RAW+JPG pairs are emitted directly; unstacked singles are paired by (day, stem)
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
                let key = (e.day_bucket.clone(), e.source.stem.to_ascii_lowercase());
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

                let primary_raw = raws[0];
                if let Some(companion_jpg) = stds.first().copied() {
                    shots.push(paired_immich_shot(
                        &primary_raw.source,
                        &companion_jpg.source,
                        companion_jpg.source.path.clone(),
                        sidecars,
                    ));
                    for extra_raw in raws.into_iter().skip(1) {
                        shots.push(single_immich_shot(
                            &extra_raw.source,
                            immich_path(&extra_raw.listed_asset_id),
                            sidecars,
                        ));
                    }
                    for extra_std in stds.into_iter().skip(1) {
                        shots.push(single_immich_shot(
                            &extra_std.source,
                            immich_path(&extra_std.listed_asset_id),
                            sidecars,
                        ));
                    }
                } else {
                    for raw in raws {
                        shots.push(single_immich_shot(
                            &raw.source,
                            immich_path(&raw.listed_asset_id),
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
            let (after, before) = timeline_month_bounds(time_bucket)?;
            query["takenAfter"] = json!(after);
            query["takenBefore"] = json!(before);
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

    let stacks_client = client.clone();
    let stacks_task = tauri::async_runtime::spawn(async move { stacks_client.stacks().await });
    let assets = client.search_metadata(query).await?;
    let stacks = stacks_task
        .await
        .map_err(|e| format!("Stack query aborted: {e}"))??;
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
            },
        );
        return;
    }

    tauri::async_runtime::spawn(async move {
        let sem = Arc::new(Semaphore::new(METADATA_FETCH_CONCURRENCY));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Option<ImmichMetadataUpdate>>(64);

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
                    let update = match client.get_metadata(&asset_id, RAPIDRAW_METADATA_KEY).await {
                        Ok(Some(entry)) => serde_json::from_value::<ImageMetadata>(entry.value)
                            .ok()
                            .map(|meta| ImmichMetadataUpdate {
                                path: immich_path(&asset_id),
                                summary: meta.summary(),
                            }),
                        _ => None,
                    };
                    let _ = tx_inner.send(update).await;
                });
            }
        });

        let mut pending: Vec<ImmichMetadataUpdate> = Vec::with_capacity(METADATA_BATCH_SIZE);
        while let Some(item) = rx.recv().await {
            if immich_state.current_generation() != generation {
                return;
            }
            if let Some(upd) = item
                && immich_state.apply_background_metadata(
                    generation,
                    &upd.path,
                    upd.summary.clone(),
                )
            {
                pending.push(upd);
                if pending.len() >= METADATA_BATCH_SIZE {
                    let batch = std::mem::take(&mut pending);
                    let _ = app_handle.emit(
                        "immich-metadata-batch",
                        ImmichMetadataBatchEvent {
                            generation,
                            updates: batch,
                            done: false,
                        },
                    );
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
            file_modified_at: Some(created.to_string()),
            file_created_at: Some(created.to_string()),
            created_at: Some(created.to_string()),
            is_trashed: false,
            owner_id: "user-1".to_string(),
            visibility: Some("timeline".to_string()),
            exif_info: None,
        }
    }

    #[test]
    fn computes_timeline_month_bounds_including_december_rollover() {
        assert_eq!(
            timeline_month_bounds("2026-11-01T00:00:00.000Z").unwrap(),
            (
                "2026-11-01T00:00:00.000Z".to_string(),
                "2026-12-01T00:00:00.000Z".to_string()
            )
        );
        assert_eq!(
            timeline_month_bounds("2026-12-01T00:00:00.000Z").unwrap(),
            (
                "2026-12-01T00:00:00.000Z".to_string(),
                "2027-01-01T00:00:00.000Z".to_string()
            )
        );
    }

    #[test]
    fn parses_rfc3339_timestamps_accurately() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ms("2026-01-01T00:00:00Z"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-01-01T02:00:00+02:00"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2025-12-31T19:00:00-05:00"),
            Some(1_767_225_600_000)
        );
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
}
