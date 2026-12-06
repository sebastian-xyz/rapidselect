//! Tauri commands driving background series analysis (local folders + Immich),
//! live zero-I/O config recalculation, and persistent `series:<kind>:<id>` tag management.

use rayon::prelude::*;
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
    CaptureInfo, capture_from_immich_asset, format_series_tag_id, read_local_capture_info,
};
use super::classify::SeriesKind;
use super::cluster::{cluster_log, time_clusters};
use super::config::{SeriesConfig, SeriesOverrides, ShootingProfile};
use super::distance::{DistCache, SeriesItem};
use super::features::{compute_local_features, features_from_encoded_bytes};
use super::{
    ActiveSeriesSession, SeriesClustersEvent, SeriesUpdatedEvent, build_all_session_dtos,
    build_cluster_dtos, build_confirmed_dtos, clusters_by_priority,
};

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
        return Ok(generation);
    }

    let cfg = state.series.current_config();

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
                    Some(SeriesItem {
                        shot_id: shot.id,
                        primary_path: shot.primary_path,
                        preview_path: shot.preview_path,
                        stem: shot.stem,
                        cap,
                        feat: None,
                        size_bytes: shot.size_bytes,
                        modified_ms: shot.modified_ms,
                        confirmed_tags,
                    })
                })
                .collect();

            if !alive() {
                return;
            }

            let clusters = time_clusters(&mut items, &cfg);
            emit_phase_a(&app, generation, &items, &clusters, &cfg);

            let priority = clusters_by_priority(&items, &clusters, focus_path.as_deref());
            if let Ok(mut g) = series_state.active.lock() {
                *g = Some(ActiveSeriesSession {
                    generation,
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
                let confirmed = build_confirmed_dtos(&items, &cfg);
                let _ = app.emit(
                    "series-updated",
                    SeriesUpdatedEvent {
                        generation,
                        replace_all: true,
                        cluster_paths: Vec::new(),
                        series: confirmed,
                        done: true,
                    },
                );
                return;
            }

            // Phase B-D for Immich: fetch thumbnail bytes through shared PreviewCache dedup lock
            for &ci in &priority {
                if !alive() {
                    return;
                }
                let range = clusters[ci].clone();
                for idx in range.clone() {
                    if !alive() {
                        return;
                    }
                    let key = (
                        items[idx].preview_path.clone(),
                        items[idx].size_bytes,
                        items[idx].modified_ms,
                    );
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
                let dtos =
                    build_cluster_dtos(&items, &clusters, ci, &log, Some(&dist_cache), &live_cfg);

                if let Ok(mut g) = series_state.active.lock()
                    && let Some(sess) = g.as_mut()
                    && sess.generation == generation
                {
                    for idx in range {
                        sess.items[idx].feat = items[idx].feat.clone();
                    }
                    sess.logs.insert(ci, log);
                    sess.dist_caches.insert(ci, dist_cache);
                }

                let _ = app.emit(
                    "series-updated",
                    SeriesUpdatedEvent {
                        generation,
                        replace_all: false,
                        cluster_paths,
                        series: dtos,
                        done: false,
                    },
                );
            }

            if alive() {
                let live_cfg = series_state.current_config();
                let all_dtos = if let Ok(mut g) = series_state.active.lock()
                    && let Some(sess) = g.as_mut()
                    && sess.generation == generation
                {
                    sess.completed = true;
                    Some(build_all_session_dtos(sess, &live_cfg))
                } else {
                    None
                };
                if let Some(dtos) = all_dtos {
                    let _ = app.emit(
                        "series-updated",
                        SeriesUpdatedEvent {
                            generation,
                            replace_all: true,
                            cluster_paths: Vec::new(),
                            series: dtos,
                            done: true,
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
                Some(SeriesItem {
                    shot_id: shot.id,
                    primary_path: shot.primary_path,
                    preview_path: shot.preview_path,
                    stem: shot.stem,
                    cap,
                    feat: None,
                    size_bytes: shot.size_bytes,
                    modified_ms: shot.modified_ms,
                    confirmed_tags,
                })
            })
            .collect();

        if !alive() {
            return;
        }

        let clusters = time_clusters(&mut items, &cfg);
        emit_phase_a(&app, generation, &items, &clusters, &cfg);

        let priority = clusters_by_priority(&items, &clusters, focus_path.as_deref());
        if let Ok(mut g) = series_state.active.lock() {
            *g = Some(ActiveSeriesSession {
                generation,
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
            let confirmed = build_confirmed_dtos(&items, &cfg);
            let _ = app.emit(
                "series-updated",
                SeriesUpdatedEvent {
                    generation,
                    replace_all: true,
                    cluster_paths: Vec::new(),
                    series: confirmed,
                    done: true,
                },
            );
            return;
        }

        // Phase B-D per time cluster in priority order
        for &ci in &priority {
            if !alive() {
                return;
            }
            let range = clusters[ci].clone();

            // Check RAM feature cache first, then compute missing features in bounded chunks
            let mut missing_indices = Vec::new();
            {
                if let Ok(mut fc) = series_state.feature_cache.lock() {
                    for idx in range.clone() {
                        let key = (
                            items[idx].preview_path.clone(),
                            items[idx].size_bytes,
                            items[idx].modified_ms,
                        );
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
                            let key = (
                                items[idx].preview_path.clone(),
                                items[idx].size_bytes,
                                items[idx].modified_ms,
                            );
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
            let dtos =
                build_cluster_dtos(&items, &clusters, ci, &log, Some(&dist_cache), &live_cfg);

            if let Ok(mut g) = series_state.active.lock()
                && let Some(sess) = g.as_mut()
                && sess.generation == generation
            {
                for idx in range {
                    sess.items[idx].feat = items[idx].feat.clone();
                }
                sess.logs.insert(ci, log);
                sess.dist_caches.insert(ci, dist_cache);
            }

            let _ = app.emit(
                "series-updated",
                SeriesUpdatedEvent {
                    generation,
                    replace_all: false,
                    cluster_paths,
                    series: dtos,
                    done: false,
                },
            );
        }

        if alive() {
            let live_cfg = series_state.current_config();
            let all_dtos = if let Ok(mut g) = series_state.active.lock()
                && let Some(sess) = g.as_mut()
                && sess.generation == generation
            {
                sess.completed = true;
                Some(build_all_session_dtos(sess, &live_cfg))
            } else {
                None
            };
            if let Some(dtos) = all_dtos {
                let _ = app.emit(
                    "series-updated",
                    SeriesUpdatedEvent {
                        generation,
                        replace_all: true,
                        cluster_paths: Vec::new(),
                        series: dtos,
                        done: true,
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
    let confirmed = build_confirmed_dtos(items, cfg);
    if !confirmed.is_empty() {
        let _ = app.emit(
            "series-updated",
            SeriesUpdatedEvent {
                generation,
                replace_all: false,
                cluster_paths: Vec::new(),
                series: confirmed,
                done: false,
            },
        );
    }
}

#[tauri::command]
pub async fn confirm_series(
    kind: SeriesKind,
    paths: Vec<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let Some(kind_seg) = kind.tag_segment() else {
        return Err("Similar series are not stored as sidecar tags.".to_string());
    };
    if paths.len() < 2 {
        return Err("A confirmed set requires at least 2 photos.".to_string());
    }

    // Derive deterministic ID from earliest capture timestamp + body hash in active session (fallback: current time)
    let (first_t_ms, first_body_hash) = state
        .series
        .active
        .lock()
        .ok()
        .and_then(|g| {
            let sess = g.as_ref()?;
            let set: HashSet<&str> = paths.iter().map(String::as_str).collect();
            sess.items
                .iter()
                .filter(|it| set.contains(it.primary_path.as_str()))
                .min_by_key(|it| it.cap.t_ms)
                .map(|it| (it.cap.t_ms, it.cap.body_hash))
        })
        .unwrap_or_else(|| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            (now, super::capture::fnv1a_64(paths[0].as_bytes()))
        });

    let tag = format!(
        "series:{kind_seg}:{}",
        format_series_tag_id(first_t_ms, first_body_hash)
    );
    let tag_for_write = tag.clone();
    let updated = crate::mutate_sidecars_inner(paths, &state, move |meta| {
        let _ = set_series_tag(meta, &tag_for_write);
    })
    .await?;

    state.series.sync_confirmed_tags(&app, &updated);
    Ok(tag)
}

#[tauri::command]
pub async fn dissolve_series(
    tag: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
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
        return Ok(());
    }

    let tag_clone = tag.clone();
    let updated = crate::mutate_sidecars_inner(member_paths, &state, move |meta| {
        remove_series_tag(meta, &tag_clone);
    })
    .await?;

    state.series.sync_confirmed_tags(&app, &updated);
    Ok(())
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
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if left_path.is_empty() || right_path.is_empty() || left_path == right_path {
        return Err("Invalid split boundary.".to_string());
    }
    let cfg = state.series.current_config();
    let payload = {
        let Ok(mut guard) = state.series.active.lock() else {
            return Ok(());
        };
        let Some(sess) = guard.as_mut() else {
            return Ok(());
        };
        sess.forced_merges
            .remove(&(left_path.clone(), right_path.clone()));
        sess.forced_merges
            .remove(&(right_path.clone(), left_path.clone()));
        sess.forced_splits.insert((left_path, right_path));
        SeriesUpdatedEvent {
            generation: sess.generation,
            replace_all: true,
            cluster_paths: Vec::new(),
            series: build_all_session_dtos(sess, &cfg),
            done: sess.completed,
        }
    };
    let _ = app.emit("series-updated", payload);
    Ok(())
}

/// Merges two adjacent shots or series ending at `left_path` and starting at `right_path` for the current session.
#[tauri::command]
pub fn merge_series_pair(
    left_path: String,
    right_path: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if left_path.is_empty() || right_path.is_empty() || left_path == right_path {
        return Err("Invalid merge boundary.".to_string());
    }
    let cfg = state.series.current_config();
    let payload = {
        let Ok(mut guard) = state.series.active.lock() else {
            return Ok(());
        };
        let Some(sess) = guard.as_mut() else {
            return Ok(());
        };
        sess.forced_splits
            .remove(&(left_path.clone(), right_path.clone()));
        sess.forced_splits
            .remove(&(right_path.clone(), left_path.clone()));
        sess.forced_merges.insert((left_path, right_path));
        SeriesUpdatedEvent {
            generation: sess.generation,
            replace_all: true,
            cluster_paths: Vec::new(),
            series: build_all_session_dtos(sess, &cfg),
            done: sess.completed,
        }
    };
    let _ = app.emit("series-updated", payload);
    Ok(())
}
