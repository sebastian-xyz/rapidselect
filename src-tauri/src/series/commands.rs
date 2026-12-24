//! Tauri commands driving background series analysis (local folders + Immich),
//! live zero-I/O config recalculation, and persistent `series:<kind>:<id>` tag management.

use rayon::prelude::*;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

use crate::AppState;
use crate::integration::immich::{build_immich_shots, parse_immich_path};
use crate::preview::ProtocolKind;
use crate::scanner::{SortBy, ViewMode};
use crate::settings::save_settings;
use crate::sidecar::{parse_series_tag, remove_series_tag, set_series_tag};

use super::capture::{
    CaptureInfo, capture_from_immich_asset, format_series_tag_id_v2, read_local_capture_info,
};
use super::classify::SeriesKind;
use super::cluster::{cluster_log, time_clusters};
use super::config::{SeriesConfig, SeriesOverrides, ShootingProfile};
use super::distance::{DistCache, SeriesItem};
use super::features::{compute_local_features, features_from_encoded_bytes};
use super::{
    ActiveSeriesSession, SeriesClustersEvent, SeriesUpdatedEvent,
    build_all_session_dtos_with_warnings, build_cluster_dtos_with_warnings,
    build_confirmed_dtos_with_warnings, clusters_by_priority, install_worker_cluster_result,
    series_item_feature_key, validate_and_apply_merge, validate_and_apply_split,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesTagMutationResult {
    pub tag: String,
    pub succeeded_paths: Vec<String>,
    pub failed_paths: Vec<String>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

fn shot_companion_version(shot: &crate::scanner::Shot) -> Option<(u64, i64)> {
    if let Some(raw) = &shot.raw_file
        && raw.path != shot.preview_path
    {
        return Some((raw.size_bytes, raw.modified_ms));
    }
    if let Some(jpg) = &shot.jpg_file
        && jpg.path != shot.preview_path
    {
        return Some((jpg.size_bytes, jpg.modified_ms));
    }
    None
}

#[tauri::command]
pub fn get_series_presets() -> Vec<SeriesConfig> {
    SeriesConfig::all_presets()
}

#[tauri::command]
pub fn set_series_config(
    profile: ShootingProfile,
    overrides: SeriesOverrides,
    persist: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<SeriesConfig, String> {
    let effective = SeriesConfig::effective(profile, &overrides);
    if persist.unwrap_or(false)
        && let Ok(mut guard) = state.settings.lock()
    {
        guard.shooting_profile = profile;
        guard.series_overrides = overrides;
        let _ = save_settings(&guard);
    }
    state
        .series
        .apply_config_change(&app, effective.clone(), &state.preview_cache, &state.immich);
    Ok(effective)
}

#[tauri::command]
pub async fn analyze_series(
    focus_path: Option<String>,
    view_mode: ViewMode,
    reset_config: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<u64, String> {
    let (series_enabled, saved_cfg) = state
        .settings
        .lock()
        .map(|s| {
            (
                s.series_enabled,
                SeriesConfig::effective(s.shooting_profile, &s.series_overrides),
            )
        })
        .unwrap_or_else(|_| (true, SeriesConfig::default()));
    let generation = state.series.bump_token();
    if reset_config.unwrap_or(false) {
        state.series.set_config_only(saved_cfg);
    }
    if !series_enabled {
        if let Ok(mut g) = state.series.active.lock() {
            *g = None;
        }
        let _ = app.emit(
            "series-updated",
            SeriesUpdatedEvent {
                generation,
                replace_all: true,
                cluster_paths: Vec::new(),
                series: Vec::new(),
                done: true,
                warnings: Vec::new(),
            },
        );
        return Ok(generation);
    }

    // Config & revision are captured live right before `time_clusters` inside the worker.

    // Snapshot either the active Immich listing or the active local folder scan.
    // For AllSeparate we use SmartPair so a RAW and its companion JPG are never treated as a 2-shot burst.
    let effective_mode = match view_mode {
        ViewMode::AllSeparate => ViewMode::SmartPair,
        other => other,
    };

    let immich_snapshot = state.immich.with_listing(|opt| {
        opt.map(|l| {
            let shots = build_immich_shots(l, effective_mode, SortBy::DateAsc);
            (shots, l.assets_by_id.clone(), l.sidecars.clone())
        })
    });

    if let Some((shots, assets_by_id, sidecars)) = immich_snapshot {
        let series_state = Arc::clone(&state.series);
        let preview_cache = Arc::clone(&state.preview_cache);
        let immich_state = Arc::clone(&state.immich);

        tauri::async_runtime::spawn(async move {
            let alive = || series_state.current_token() == generation;
            if !alive() {
                return;
            }

            // Phase A (instant in RAM — Immich already delivered numeric EXIF!)
            let mut items: Vec<SeriesItem> = shots
                .into_iter()
                .filter_map(|shot| {
                    let asset_id = parse_immich_path(&shot.primary_path)?;
                    let asset = assets_by_id.get(asset_id)?;
                    let cap = capture_from_immich_asset(asset).unwrap_or(CaptureInfo {
                        t_ms: shot.modified_ms,
                        body_hash: 0,
                        exposure_s: None,
                        f_number: None,
                        iso: None,
                        focal_mm: None,
                        exposure_mode: None,
                        exposure_bias_ev: None,
                    });
                    let confirmed_tags = sidecars
                        .get(&shot.primary_path)
                        .map(|s| s.series_tags.clone())
                        .unwrap_or_default();
                    let companion_version = shot_companion_version(&shot);
                    Some(SeriesItem {
                        shot_id: shot.id,
                        primary_path: shot.primary_path,
                        preview_path: shot.preview_path,
                        stem: shot.stem,
                        cap,
                        feat: None,
                        size_bytes: shot.size_bytes,
                        modified_ms: shot.modified_ms,
                        companion_version,
                        confirmed_tags,
                    })
                })
                .collect();

            if !alive() {
                return;
            }

            let live_cfg = series_state.current_config();
            let live_cfg_rev = series_state.current_config_revision();
            let clusters = time_clusters(&mut items, &live_cfg);
            emit_phase_a(&app, generation, &items, &clusters, &live_cfg);

            let priority = clusters_by_priority(&items, &clusters, focus_path.as_deref());
            if let Ok(mut g) = series_state.active.lock() {
                *g = Some(ActiveSeriesSession {
                    generation,
                    config_revision: live_cfg_rev,
                    items: items.clone(),
                    clusters: clusters.clone(),
                    logs: HashMap::new(),
                    dist_caches: HashMap::new(),
                    forced_splits: HashSet::new(),
                    forced_merges: HashSet::new(),
                    completed: priority.is_empty(),
                });
            }

            if priority.is_empty() {
                let (confirmed, warnings) =
                    build_confirmed_dtos_with_warnings(&items, &live_cfg, live_cfg_rev);
                let _ = app.emit(
                    "series-updated",
                    SeriesUpdatedEvent {
                        generation,
                        replace_all: true,
                        cluster_paths: Vec::new(),
                        series: confirmed,
                        done: true,
                        warnings,
                    },
                );
                return;
            }

            // Phase B-D for Immich: fetch thumbnail bytes through shared PreviewCache dedup lock
            for &ci in &priority {
                if !alive() || series_state.current_config_revision() != live_cfg_rev {
                    return;
                }
                let range = clusters[ci].clone();
                for idx in range.clone() {
                    if !alive() {
                        return;
                    }
                    let key = series_item_feature_key(&items[idx]);
                    if let Ok(mut fc) = series_state.feature_cache.lock()
                        && let Some(hit) = fc.get(&key)
                    {
                        items[idx].feat = Some(hit);
                        continue;
                    }
                    let Some(preview_id) = parse_immich_path(&items[idx].preview_path) else {
                        continue;
                    };
                    if let Ok(img) = immich_state
                        .fetch_image_cached(
                            &preview_cache,
                            ProtocolKind::Strip,
                            preview_id,
                            "thumbnail",
                        )
                        .await
                    {
                        let bytes = Arc::clone(&img.bytes);
                        let computed = tauri::async_runtime::spawn_blocking(move || {
                            features_from_encoded_bytes(&bytes, None)
                        })
                        .await
                        .ok()
                        .flatten();
                        if let Some(feat) = computed {
                            let arc = Arc::new(feat);
                            if let Ok(mut fc) = series_state.feature_cache.lock() {
                                fc.put(key, Arc::clone(&arc));
                            }
                            items[idx].feat = Some(arc);
                        }
                    }
                }

                if !alive() {
                    return;
                }
                let live_cfg = series_state.current_config();
                let mut dist_cache = DistCache::default();
                let log = cluster_log(&items, range.clone(), &live_cfg, &mut dist_cache);
                let cluster_paths: Vec<String> = items[range.clone()]
                    .iter()
                    .map(|it| it.primary_path.clone())
                    .collect();
                let (dtos, warnings) = build_cluster_dtos_with_warnings(
                    &items,
                    &clusters,
                    ci,
                    &log,
                    Some(&dist_cache),
                    &live_cfg,
                    live_cfg_rev,
                );
                dist_cache.enforce_byte_limit(series_state.dist_cache_headroom());

                let installed = if let Ok(mut g) = series_state.active.lock()
                    && let Some(sess) = g.as_mut()
                {
                    let ok = install_worker_cluster_result(
                        sess,
                        generation,
                        live_cfg_rev,
                        &items,
                        ci,
                        range,
                        log,
                        dist_cache,
                    );
                    if ok {
                        series_state.enforce_dist_budget_for_session(&mut sess.dist_caches);
                    }
                    ok
                } else {
                    false
                };
                if !installed {
                    return;
                }

                let _ = app.emit(
                    "series-updated",
                    SeriesUpdatedEvent {
                        generation,
                        replace_all: false,
                        cluster_paths,
                        series: dtos,
                        done: false,
                        warnings,
                    },
                );
            }

            if alive() {
                let live_cfg = series_state.current_config();
                let all_dtos = if let Ok(mut g) = series_state.active.lock()
                    && let Some(sess) = g.as_mut()
                    && sess.generation == generation
                    && sess.config_revision == live_cfg_rev
                {
                    sess.completed = true;
                    Some(build_all_session_dtos_with_warnings(sess, &live_cfg))
                } else {
                    None
                };
                if let Some((dtos, warnings)) = all_dtos {
                    let _ = app.emit(
                        "series-updated",
                        SeriesUpdatedEvent {
                            generation,
                            replace_all: true,
                            cluster_paths: Vec::new(),
                            series: dtos,
                            done: true,
                            warnings,
                        },
                    );
                }
            }
        });
        return Ok(generation);
    }

    // Local folder path
    let local_snapshot = state.last_scan.lock().ok().and_then(|g| {
        g.as_ref().map(|scan| {
            let shots = crate::scanner::pairing::build_shots(
                &scan.files,
                &scan.sidecars,
                effective_mode,
                SortBy::DateAsc,
            );
            (shots, scan.sidecars.clone())
        })
    });

    let Some((shots, sidecars)) = local_snapshot else {
        if let Ok(mut g) = state.series.active.lock() {
            *g = None;
        }
        let _ = app.emit(
            "series-updated",
            SeriesUpdatedEvent {
                generation,
                replace_all: true,
                cluster_paths: Vec::new(),
                series: Vec::new(),
                done: true,
                warnings: Vec::new(),
            },
        );
        return Ok(generation);
    };

    let series_state = Arc::clone(&state.series);
    let preview_cache = Arc::clone(&state.preview_cache);

    tauri::async_runtime::spawn_blocking(move || {
        let alive = || series_state.current_token() == generation;
        if !alive() {
            return;
        }

        // Phase A: parallel numeric EXIF header reads (incl. Pure-Rust CR3 CMT1/CMT2)
        let mut items: Vec<SeriesItem> = shots
            .into_par_iter()
            .filter_map(|shot| {
                if series_state.current_token() != generation {
                    return None;
                }
                let cap = read_local_capture_info(Path::new(&shot.primary_path))
                    .or_else(|| {
                        if shot.preview_path != shot.primary_path {
                            read_local_capture_info(Path::new(&shot.preview_path))
                        } else {
                            None
                        }
                    })
                    .unwrap_or(CaptureInfo {
                        t_ms: shot.modified_ms,
                        body_hash: 0,
                        exposure_s: None,
                        f_number: None,
                        iso: None,
                        focal_mm: None,
                        exposure_mode: None,
                        exposure_bias_ev: None,
                    });
                let confirmed_tags = sidecars
                    .get(&shot.primary_path)
                    .map(|s| s.series_tags.clone())
                    .unwrap_or_default();
                let companion_version = shot_companion_version(&shot);
                Some(SeriesItem {
                    shot_id: shot.id,
                    primary_path: shot.primary_path,
                    preview_path: shot.preview_path,
                    stem: shot.stem,
                    cap,
                    feat: None,
                    size_bytes: shot.size_bytes,
                    modified_ms: shot.modified_ms,
                    companion_version,
                    confirmed_tags,
                })
            })
            .collect();

        if !alive() {
            return;
        }

        let live_cfg = series_state.current_config();
        let live_cfg_rev = series_state.current_config_revision();
        let clusters = time_clusters(&mut items, &live_cfg);
        emit_phase_a(&app, generation, &items, &clusters, &live_cfg);

        let priority = clusters_by_priority(&items, &clusters, focus_path.as_deref());
        if let Ok(mut g) = series_state.active.lock() {
            *g = Some(ActiveSeriesSession {
                generation,
                config_revision: live_cfg_rev,
                items: items.clone(),
                clusters: clusters.clone(),
                logs: HashMap::new(),
                dist_caches: HashMap::new(),
                forced_splits: HashSet::new(),
                forced_merges: HashSet::new(),
                completed: priority.is_empty(),
            });
        }

        if priority.is_empty() {
            let (confirmed, warnings) =
                build_confirmed_dtos_with_warnings(&items, &live_cfg, live_cfg_rev);
            let _ = app.emit(
                "series-updated",
                SeriesUpdatedEvent {
                    generation,
                    replace_all: true,
                    cluster_paths: Vec::new(),
                    series: confirmed,
                    done: true,
                    warnings,
                },
            );
            return;
        }

        // Phase B-D per time cluster in priority order
        for &ci in &priority {
            if !alive() || series_state.current_config_revision() != live_cfg_rev {
                return;
            }
            let range = clusters[ci].clone();

            // Check RAM feature cache first, then compute missing features in bounded chunks
            let mut missing_indices = Vec::new();
            {
                if let Ok(mut fc) = series_state.feature_cache.lock() {
                    for idx in range.clone() {
                        let key = series_item_feature_key(&items[idx]);
                        if let Some(hit) = fc.get(&key) {
                            items[idx].feat = Some(hit);
                        } else {
                            missing_indices.push(idx);
                        }
                    }
                }
            }

            // Process missing features in bounded batches so UI preview requests stay responsive
            // and cancellation remains immediate.
            for chunk in missing_indices.chunks(4) {
                if !alive() {
                    return;
                }
                let computed: Vec<(usize, Option<Arc<super::features::ImageFeatures>>)> = chunk
                    .par_iter()
                    .map(|&idx| {
                        if series_state.current_token() != generation {
                            return (idx, None);
                        }
                        let feat = compute_local_features(&preview_cache, &items[idx].preview_path)
                            .or_else(|| {
                                if items[idx].primary_path != items[idx].preview_path {
                                    compute_local_features(&preview_cache, &items[idx].primary_path)
                                } else {
                                    None
                                }
                            })
                            .map(Arc::new);
                        (idx, feat)
                    })
                    .collect();

                if let Ok(mut fc) = series_state.feature_cache.lock() {
                    for (idx, feat_opt) in computed {
                        if let Some(arc) = feat_opt {
                            let key = series_item_feature_key(&items[idx]);
                            fc.put(key, Arc::clone(&arc));
                            items[idx].feat = Some(arc);
                        }
                    }
                }
            }

            if !alive() {
                return;
            }

            let live_cfg = series_state.current_config();
            let mut dist_cache = DistCache::default();
            let log = cluster_log(&items, range.clone(), &live_cfg, &mut dist_cache);
            let cluster_paths: Vec<String> = items[range.clone()]
                .iter()
                .map(|it| it.primary_path.clone())
                .collect();
            let (dtos, warnings) = build_cluster_dtos_with_warnings(
                &items,
                &clusters,
                ci,
                &log,
                Some(&dist_cache),
                &live_cfg,
                live_cfg_rev,
            );
            dist_cache.enforce_byte_limit(series_state.dist_cache_headroom());

            let installed = if let Ok(mut g) = series_state.active.lock()
                && let Some(sess) = g.as_mut()
            {
                let ok = install_worker_cluster_result(
                    sess,
                    generation,
                    live_cfg_rev,
                    &items,
                    ci,
                    range,
                    log,
                    dist_cache,
                );
                if ok {
                    series_state.enforce_dist_budget_for_session(&mut sess.dist_caches);
                }
                ok
            } else {
                false
            };
            if !installed {
                return;
            }

            let _ = app.emit(
                "series-updated",
                SeriesUpdatedEvent {
                    generation,
                    replace_all: false,
                    cluster_paths,
                    series: dtos,
                    done: false,
                    warnings,
                },
            );
        }

        if alive() {
            let live_cfg = series_state.current_config();
            let all_dtos = if let Ok(mut g) = series_state.active.lock()
                && let Some(sess) = g.as_mut()
                && sess.generation == generation
                && sess.config_revision == live_cfg_rev
            {
                sess.completed = true;
                Some(build_all_session_dtos_with_warnings(sess, &live_cfg))
            } else {
                None
            };
            if let Some((dtos, warnings)) = all_dtos {
                let _ = app.emit(
                    "series-updated",
                    SeriesUpdatedEvent {
                        generation,
                        replace_all: true,
                        cluster_paths: Vec::new(),
                        series: dtos,
                        done: true,
                        warnings,
                    },
                );
            }
        }
    });

    Ok(generation)
}

fn emit_phase_a(
    app: &AppHandle,
    generation: u64,
    items: &[SeriesItem],
    clusters: &[Range<usize>],
    cfg: &SeriesConfig,
) {
    let mut cluster_sizes = HashMap::new();
    let mut total_multi = 0usize;
    for r in clusters {
        if r.len() >= 2 {
            total_multi += 1;
            for it in &items[r.clone()] {
                cluster_sizes.insert(it.primary_path.clone(), r.len());
            }
        }
    }
    let _ = app.emit(
        "series-clusters",
        SeriesClustersEvent {
            generation,
            cluster_sizes,
            total_clusters: total_multi,
        },
    );

    // Emit any already-confirmed `series:*` sets right away before pixel analysis finishes
    let (confirmed, warnings) = build_confirmed_dtos_with_warnings(items, cfg, 0);
    if !confirmed.is_empty() || !warnings.is_empty() {
        let _ = app.emit(
            "series-updated",
            SeriesUpdatedEvent {
                generation,
                replace_all: false,
                cluster_paths: Vec::new(),
                series: confirmed,
                done: false,
                warnings,
            },
        );
    }
}

pub(crate) fn deduplicate_confirm_paths(paths: Vec<String>) -> Result<Vec<String>, String> {
    let mut seen = HashSet::with_capacity(paths.len());
    let mut unique = Vec::with_capacity(paths.len());
    for p in paths {
        if seen.insert(p.clone()) {
            unique.push(p);
        }
    }
    if unique.len() < 2 {
        return Err("A confirmed set requires at least 2 distinct photos.".to_string());
    }
    Ok(unique)
}

#[tauri::command]
pub async fn confirm_series(
    kind: SeriesKind,
    paths: Vec<String>,
    expected_source_generation: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<SeriesTagMutationResult, String> {
    let Some(kind_seg) = kind.tag_segment() else {
        return Err("Similar series are not stored as sidecar tags.".to_string());
    };
    let paths = deduplicate_confirm_paths(paths)?;

    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let kind_prefix = format!("series:{kind_seg}:");
    let mut warnings: Vec<String> = Vec::new();

    // Derive deterministic ID from earliest capture timestamp + member paths (fallback: current time)
    let first_t_ms = state
        .series
        .active
        .lock()
        .ok()
        .and_then(|g| {
            let sess = g.as_ref()?;
            let set: HashSet<&str> = paths.iter().map(String::as_str).collect();
            for it in &sess.items {
                if set.contains(it.primary_path.as_str()) {
                    for existing_tag in &it.confirmed_tags {
                        if existing_tag.starts_with(&kind_prefix) {
                            warnings.push(format!(
                                "Replaced existing {kind_seg} tag on {}: {existing_tag}",
                                it.primary_path
                            ));
                        }
                    }
                }
            }
            sess.items
                .iter()
                .filter(|it| set.contains(it.primary_path.as_str()))
                .map(|it| it.cap.t_ms)
                .min()
        })
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        });

    let tag = format!(
        "series:{kind_seg}:{}",
        format_series_tag_id_v2(kind_seg, first_t_ms, &path_refs)
    );
    warnings.retain(|w| !w.ends_with(&tag));

    let tag_for_write = tag.clone();
    let batch =
        crate::mutate_sidecars_inner(paths, expected_source_generation, &state, move |meta| {
            let _ = set_series_tag(meta, &tag_for_write);
        })
        .await?;

    let succeeded_paths: Vec<String> = batch.succeeded.iter().map(|(p, _)| p.clone()).collect();
    state.series.sync_confirmed_tags(&app, &batch.succeeded);
    if succeeded_paths.is_empty() && !batch.errors.is_empty() {
        return Err(batch.errors.join("; "));
    }
    Ok(SeriesTagMutationResult {
        tag,
        succeeded_paths,
        failed_paths: batch.failed,
        warnings,
        errors: batch.errors,
    })
}

#[tauri::command]
pub async fn dissolve_series(
    tag: String,
    expected_source_generation: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<SeriesTagMutationResult, String> {
    if parse_series_tag(&tag).is_none() {
        return Err(format!("Invalid series tag: {tag}"));
    }

    // Collect every path carrying `tag` from active series session, scan, or Immich listing
    let mut member_paths: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Ok(g) = state.series.active.lock()
        && let Some(sess) = g.as_ref()
    {
        for it in &sess.items {
            if it.confirmed_tags.iter().any(|t| t == &tag) && seen.insert(it.primary_path.clone()) {
                member_paths.push(it.primary_path.clone());
            }
        }
    }
    state.immich.with_listing(|opt| {
        if let Some(l) = opt {
            for (p, s) in &l.sidecars {
                if s.series_tags.iter().any(|t| t == &tag) && seen.insert(p.clone()) {
                    member_paths.push(p.clone());
                }
            }
        }
    });
    if let Ok(g) = state.last_scan.lock()
        && let Some(scan) = g.as_ref()
    {
        for (p, s) in &scan.sidecars {
            if s.series_tags.iter().any(|t| t == &tag) && seen.insert(p.clone()) {
                member_paths.push(p.clone());
            }
        }
    }

    if member_paths.is_empty() {
        return Ok(SeriesTagMutationResult {
            tag,
            succeeded_paths: Vec::new(),
            failed_paths: Vec::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
        });
    }

    let tag_clone = tag.clone();
    let batch = crate::mutate_sidecars_inner(
        member_paths,
        expected_source_generation,
        &state,
        move |meta| {
            remove_series_tag(meta, &tag_clone);
        },
    )
    .await?;

    let succeeded_paths: Vec<String> = batch.succeeded.iter().map(|(p, _)| p.clone()).collect();
    state.series.sync_confirmed_tags(&app, &batch.succeeded);
    if succeeded_paths.is_empty() && !batch.errors.is_empty() {
        return Err(batch.errors.join("; "));
    }
    Ok(SeriesTagMutationResult {
        tag,
        succeeded_paths,
        failed_paths: batch.failed,
        warnings: Vec::new(),
        errors: batch.errors,
    })
}

#[tauri::command]
pub fn refresh_confirmed_series(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let updates: Vec<(String, crate::sidecar::SidecarSummary)> = state
        .immich
        .with_listing(|opt| {
            opt.map(|l| {
                l.sidecars
                    .iter()
                    .map(|(p, s)| (p.clone(), s.clone()))
                    .collect()
            })
        })
        .or_else(|| {
            state.last_scan.lock().ok().and_then(|g| {
                g.as_ref().map(|scan| {
                    scan.sidecars
                        .iter()
                        .map(|(p, s)| (p.clone(), s.clone()))
                        .collect()
                })
            })
        })
        .unwrap_or_default();

    state.series.sync_confirmed_tags(&app, &updates);
    Ok(())
}

/// Splits an auto-detected series right between `left_path` and `right_path` for the current session.
#[tauri::command]
pub fn split_series_at(
    left_path: String,
    right_path: String,
    expected_generation: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let series_enabled = state
        .settings
        .lock()
        .map(|s| s.series_enabled)
        .unwrap_or(true);
    let cfg = state.series.current_config();
    let payload = {
        let mut guard = state
            .series
            .active
            .lock()
            .map_err(|_| "stale_session: Series session lock poisoned.".to_string())?;
        validate_and_apply_split(
            series_enabled,
            guard.as_mut(),
            expected_generation,
            &left_path,
            &right_path,
            &cfg,
        )?
    };
    let _ = app.emit("series-updated", payload);
    Ok(())
}

/// Merges two adjacent shots or series ending at `left_path` and starting at `right_path` for the current session.
#[tauri::command]
pub fn merge_series_pair(
    left_path: String,
    right_path: String,
    expected_generation: Option<u64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let series_enabled = state
        .settings
        .lock()
        .map(|s| s.series_enabled)
        .unwrap_or(true);
    let cfg = state.series.current_config();
    let payload = {
        let mut guard = state
            .series
            .active
            .lock()
            .map_err(|_| "stale_session: Series session lock poisoned.".to_string())?;
        validate_and_apply_merge(
            series_enabled,
            guard.as_mut(),
            expected_generation,
            &left_path,
            &right_path,
            &cfg,
        )?
    };
    let _ = app.emit("series-updated", payload);
    Ok(())
}
