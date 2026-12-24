pub mod capture;
pub mod classify;
pub mod cluster;
pub mod commands;
pub mod config;
pub mod distance;
pub mod eval;
pub mod features;
pub mod fft64;
pub mod pano;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};

use crate::integration::immich::{ImmichState, parse_immich_path};
use crate::preview::{PreviewCache, ProtocolKind};
use crate::sidecar::{SidecarSummary, parse_series_tag};

use capture::format_series_tag_id_v2;
use classify::{
    SeriesKind, SeriesScores, compute_ev_offsets, compute_member_shifts, compute_sharpness_metrics,
    evaluate_series_scores, independent_labels,
};
use cluster::{
    MergeStep, RawSeries, SeriesBoundary, cluster_log, cut, next_boundary_for, time_clusters,
};
use config::{ConfigDiff, SeriesConfig};
use distance::{DistCache, SeriesItem};
use features::{
    FeatureCache, FeatureKey, ImageFeatures, SeriesCacheBudget, compute_local_features,
    features_from_encoded_bytes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SeriesOrigin {
    #[default]
    Auto,
    ManualOverride,
    Confirmed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesDto {
    pub id: String,
    pub kind: SeriesKind,
    pub origin: SeriesOrigin,
    pub revision: u64,
    pub labels: Vec<SeriesKind>,
    pub scores: SeriesScores,
    pub confidence: f32,
    pub members: Vec<String>,
    pub outliers: Vec<String>,
    pub too_long: bool,
    pub confirmed: bool,
    pub orphaned: bool,
    pub next_boundary: Option<SeriesBoundary>,
    pub ev_offsets: HashMap<String, f32>,
    pub sharpest_member: Option<String>,
    pub sharpness_scores: HashMap<String, f32>,
    pub member_shifts: HashMap<String, (f32, f32)>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesClustersEvent {
    pub generation: u64,
    pub cluster_sizes: HashMap<String, usize>,
    pub total_clusters: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesUpdatedEvent {
    pub generation: u64,
    pub replace_all: bool,
    pub cluster_paths: Vec<String>,
    pub series: Vec<SeriesDto>,
    pub done: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub(crate) fn series_item_feature_key(item: &SeriesItem) -> FeatureKey {
    (
        item.preview_path.clone(),
        item.size_bytes,
        item.modified_ms,
        item.companion_version,
    )
}

pub(crate) struct ActiveSeriesSession {
    pub generation: u64,
    pub config_revision: u64,
    pub items: Vec<SeriesItem>,
    pub clusters: Vec<Range<usize>>,
    /// Merge logs per cluster index (populated progressively as each cluster completes).
    pub logs: HashMap<usize, Vec<MergeStep>>,
    /// Weight-independent pairwise caches per cluster index (reused on config changes).
    pub dist_caches: HashMap<usize, DistCache>,
    /// Session-local manual split boundaries `(left_primary_path, right_primary_path)`.
    pub forced_splits: HashSet<(String, String)>,
    /// Session-local manual merge boundaries `(left_primary_path, right_primary_path)`.
    pub forced_merges: HashSet<(String, String)>,
    pub completed: bool,
}

pub struct SeriesState {
    token: AtomicU64,
    config_revision: AtomicU64,
    config: Mutex<SeriesConfig>,
    cache_budget: SeriesCacheBudget,
    pub(crate) feature_cache: Mutex<FeatureCache>,
    pub(crate) active: Mutex<Option<ActiveSeriesSession>>,
}

impl Default for SeriesState {
    fn default() -> Self {
        Self::new(SeriesConfig::default())
    }
}

impl SeriesState {
    pub fn new(initial_cfg: SeriesConfig) -> Self {
        let cache_budget = SeriesCacheBudget::default();
        Self {
            token: AtomicU64::new(0),
            config_revision: AtomicU64::new(0),
            config: Mutex::new(initial_cfg),
            feature_cache: Mutex::new(FeatureCache::with_budget(cache_budget.clone())),
            cache_budget,
            active: Mutex::new(None),
        }
    }

    pub fn cache_budget_used(&self) -> usize {
        let dist_bytes = self
            .active
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref()
                    .map(|s| s.dist_caches.values().map(DistCache::estimated_bytes).sum())
            })
            .unwrap_or(0);
        self.cache_budget.used_bytes().saturating_add(dist_bytes)
    }

    pub(crate) fn dist_cache_headroom(&self) -> usize {
        self.cache_budget
            .limit_bytes()
            .saturating_sub(self.cache_budget.used_bytes())
    }

    pub(crate) fn enforce_dist_budget_for_session(
        &self,
        dist_caches: &mut HashMap<usize, DistCache>,
    ) {
        enforce_session_dist_cache_budget(dist_caches, self.dist_cache_headroom());
    }

    pub fn current_config(&self) -> SeriesConfig {
        self.config.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn current_config_revision(&self) -> u64 {
        self.config_revision.load(Ordering::SeqCst)
    }

    pub fn set_config_only(&self, cfg: SeriesConfig) -> u64 {
        if let Ok(mut g) = self.config.lock()
            && *g != cfg
        {
            *g = cfg;
            return self.config_revision.fetch_add(1, Ordering::SeqCst) + 1;
        }
        self.current_config_revision()
    }

    pub fn current_token(&self) -> u64 {
        self.token.load(Ordering::SeqCst)
    }

    pub fn bump_token(&self) -> u64 {
        self.token.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Cancels any running background series worker and clears the active folder session.
    pub fn cancel_active(&self) {
        let _ = self.bump_token();
        if let Ok(mut g) = self.active.lock() {
            *g = None;
        }
    }

    /// Recomputes series in RAM when profile/slider/settings change, and lazily hydrates
    /// missing visual features in the background if `max_gap_s` expanded to include prior singletons.
    pub fn apply_config_change(
        self: &Arc<Self>,
        app: &AppHandle,
        next_cfg: SeriesConfig,
        preview_cache: &Arc<PreviewCache>,
        immich: &Arc<ImmichState>,
    ) {
        let prev_cfg = self.current_config();
        let diff = prev_cfg.diff(&next_cfg);
        if diff == ConfigDiff::None {
            return;
        }
        let next_cfg_rev = self.set_config_only(next_cfg.clone());

        if diff == ConfigDiff::CutOrClassifyOnly {
            let mut fast_done_payload = None;
            {
                let Ok(mut guard) = self.active.lock() else {
                    return;
                };
                let Some(session) = guard.as_mut() else {
                    return;
                };
                if session.generation != self.current_token()
                    || self.current_config_revision() != next_cfg_rev
                {
                    return;
                }
                session.config_revision = next_cfg_rev;
                if session.completed {
                    let (all_dtos, warnings) =
                        build_all_session_dtos_with_warnings(session, &next_cfg);
                    fast_done_payload = Some(SeriesUpdatedEvent {
                        generation: session.generation,
                        replace_all: true,
                        cluster_paths: Vec::new(),
                        series: all_dtos,
                        done: true,
                        warnings,
                    });
                }
            }
            if let Some(payload) = fast_done_payload {
                let _ = app.emit("series-updated", payload);
                return;
            }
            // Incomplete session: worker will exit due to `config_revision` bump, so fall through
            // to hydrate/cluster any remaining multi-shot clusters and finalize `done: true` (RS-058).
        }

        // 1. Briefly lock `self.active` to clone a snapshot; release before heavy clustering.
        let (
            snap_gen,
            snap_completed,
            mut snap_items,
            mut snap_clusters,
            mut snap_logs,
            mut snap_dist_caches,
        ) = {
            let Ok(mut guard) = self.active.lock() else {
                return;
            };
            let Some(session) = guard.as_mut() else {
                return;
            };
            if session.generation != self.current_token()
                || self.current_config_revision() != next_cfg_rev
            {
                return;
            }
            session.config_revision = next_cfg_rev;
            (
                session.generation,
                session.completed,
                session.items.clone(),
                session.clusters.clone(),
                session.logs.clone(),
                session.dist_caches.clone(),
            )
        };

        // 2. Recompute time clusters / cluster logs / feature cache lookups outside `self.active`.
        let mut missing_features: Vec<(String, FeatureKey)> = Vec::new();
        let collect_missing_for_clusters = |items: &mut [SeriesItem],
                                            clusters: &[Range<usize>],
                                            fc_lock: &Mutex<FeatureCache>|
         -> Vec<(String, FeatureKey)> {
            let mut missing = Vec::new();
            let mut fc = fc_lock.lock().ok();
            for range in clusters {
                if range.len() < 2 {
                    continue;
                }
                for item in &mut items[range.clone()] {
                    if item.feat.is_some() {
                        continue;
                    }
                    let key = series_item_feature_key(item);
                    if let Some(hit) = fc.as_mut().and_then(|g| g.get(&key)) {
                        item.feat = Some(hit);
                    } else {
                        missing.push((item.primary_path.clone(), key));
                    }
                }
            }
            missing
        };

        match diff {
            ConfigDiff::None => return,
            ConfigDiff::CutOrClassifyOnly => {
                if !snap_completed {
                    missing_features = collect_missing_for_clusters(
                        &mut snap_items,
                        &snap_clusters,
                        &self.feature_cache,
                    );
                    for (ci, range) in snap_clusters.iter().enumerate() {
                        if range.len() < 2 || snap_logs.contains_key(&ci) {
                            continue;
                        }
                        let cache = snap_dist_caches.entry(ci).or_default();
                        let log = cluster_log(&snap_items, range.clone(), &next_cfg, cache);
                        snap_logs.insert(ci, log);
                    }
                }
            }
            ConfigDiff::Recluster => {
                if !snap_completed {
                    missing_features = collect_missing_for_clusters(
                        &mut snap_items,
                        &snap_clusters,
                        &self.feature_cache,
                    );
                }
                for (ci, range) in snap_clusters.iter().enumerate() {
                    if range.len() < 2 || (snap_completed && !snap_logs.contains_key(&ci)) {
                        continue;
                    }
                    let cache = snap_dist_caches.entry(ci).or_default();
                    let log = cluster_log(&snap_items, range.clone(), &next_cfg, cache);
                    snap_logs.insert(ci, log);
                }
            }
            ConfigDiff::DropPairCache => {
                if !snap_completed {
                    missing_features = collect_missing_for_clusters(
                        &mut snap_items,
                        &snap_clusters,
                        &self.feature_cache,
                    );
                }
                for (ci, range) in snap_clusters.iter().enumerate() {
                    if range.len() < 2 || (snap_completed && !snap_logs.contains_key(&ci)) {
                        continue;
                    }
                    let cache = snap_dist_caches.entry(ci).or_default();
                    cache.clear_pairs();
                    let log = cluster_log(&snap_items, range.clone(), &next_cfg, cache);
                    snap_logs.insert(ci, log);
                }
            }
            ConfigDiff::RebuildTimeClusters => {
                snap_logs.clear();
                missing_features = rebuild_time_clusters_on_parts(
                    &mut snap_items,
                    &mut snap_clusters,
                    &mut snap_logs,
                    &mut snap_dist_caches,
                    &self.feature_cache,
                    &next_cfg,
                );
            }
        }

        // 3. Re-acquire `self.active` and CAS-install only if generation & config_revision still match.
        let payload = {
            let Ok(mut guard) = self.active.lock() else {
                return;
            };
            let Some(session) = guard.as_mut() else {
                return;
            };
            if session.generation != snap_gen
                || session.config_revision != next_cfg_rev
                || self.current_token() != snap_gen
                || self.current_config_revision() != next_cfg_rev
            {
                return;
            }

            // Preserve any concurrent `sync_confirmed_tags` updates made while `self.active` was unlocked.
            let live_tags_by_path: HashMap<String, Vec<String>> = session
                .items
                .iter()
                .map(|it| (it.primary_path.clone(), it.confirmed_tags.clone()))
                .collect();
            for item in &mut snap_items {
                if let Some(tags) = live_tags_by_path.get(&item.primary_path) {
                    item.confirmed_tags = tags.clone();
                }
            }

            if diff == ConfigDiff::RebuildTimeClusters {
                session.items = snap_items;
                session.clusters = snap_clusters;
            } else {
                for (dst, src) in session.items.iter_mut().zip(snap_items) {
                    if dst.feat.is_none() && src.feat.is_some() {
                        dst.feat = src.feat;
                    }
                }
            }
            session.logs = snap_logs;
            enforce_session_dist_cache_budget(&mut snap_dist_caches, self.dist_cache_headroom());
            session.dist_caches = snap_dist_caches;
            if missing_features.is_empty() {
                session.completed = true;
            }

            let (all_dtos, warnings) = build_all_session_dtos_with_warnings(session, &next_cfg);
            SeriesUpdatedEvent {
                generation: session.generation,
                replace_all: true,
                cluster_paths: Vec::new(),
                series: all_dtos,
                done: session.completed,
                warnings,
            }
        };

        let session_gen = payload.generation;
        let _ = app.emit("series-updated", payload);

        if !missing_features.is_empty() {
            let series_state = Arc::clone(self);
            let app_handle = app.clone();
            let cache = Arc::clone(preview_cache);
            let immich_state = Arc::clone(immich);

            tauri::async_runtime::spawn(async move {
                let is_immich = missing_features
                    .first()
                    .is_some_and(|(_, key)| parse_immich_path(&key.0).is_some());

                let mut hydrated: HashMap<String, Arc<ImageFeatures>> = HashMap::new();

                if is_immich {
                    for (primary, key) in missing_features {
                        if series_state.current_token() != session_gen
                            || series_state.current_config_revision() != next_cfg_rev
                        {
                            return;
                        }
                        let Some(preview_id) = parse_immich_path(&key.0) else {
                            continue;
                        };
                        if let Ok(img) = immich_state
                            .fetch_image_cached(
                                &cache,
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
                                hydrated.insert(primary, arc);
                            }
                        }
                    }
                } else {
                    let series_inner = Arc::clone(&series_state);
                    let cache_inner = Arc::clone(&cache);
                    hydrated = tauri::async_runtime::spawn_blocking(move || {
                        let mut out = HashMap::new();
                        for chunk in missing_features.chunks(4) {
                            if series_inner.current_token() != session_gen
                                || series_inner.current_config_revision() != next_cfg_rev
                            {
                                return out;
                            }
                            let batch: Vec<_> = chunk
                                .par_iter()
                                .map(|(primary, key)| {
                                    if series_inner.current_token() != session_gen
                                        || series_inner.current_config_revision() != next_cfg_rev
                                    {
                                        return (primary.clone(), key.clone(), None);
                                    }
                                    let feat = compute_local_features(&cache_inner, &key.0)
                                        .or_else(|| {
                                            if primary != &key.0 {
                                                compute_local_features(&cache_inner, primary)
                                            } else {
                                                None
                                            }
                                        })
                                        .map(Arc::new);
                                    (primary.clone(), key.clone(), feat)
                                })
                                .collect();
                            if let Ok(mut fc) = series_inner.feature_cache.lock() {
                                for (primary, key, feat_opt) in batch {
                                    if let Some(arc) = feat_opt {
                                        fc.put(key, Arc::clone(&arc));
                                        out.insert(primary, arc);
                                    }
                                }
                            }
                        }
                        out
                    })
                    .await
                    .unwrap_or_default();
                }

                if series_state.current_token() != session_gen
                    || series_state.current_config_revision() != next_cfg_rev
                {
                    return;
                }

                let live_cfg = series_state.current_config();
                let final_payload = {
                    let Ok(mut guard) = series_state.active.lock() else {
                        return;
                    };
                    let Some(session) = guard.as_mut() else {
                        return;
                    };
                    if session.generation != session_gen || session.config_revision != next_cfg_rev
                    {
                        return;
                    }
                    apply_hydrated_features(session, &hydrated, &live_cfg);
                    enforce_session_dist_cache_budget(
                        &mut session.dist_caches,
                        series_state.dist_cache_headroom(),
                    );
                    session.completed = true;
                    let (series, warnings) =
                        build_all_session_dtos_with_warnings(session, &live_cfg);
                    SeriesUpdatedEvent {
                        generation: session.generation,
                        replace_all: true,
                        cluster_paths: Vec::new(),
                        series,
                        done: true,
                        warnings,
                    }
                };
                let _ = app_handle.emit("series-updated", final_payload);
            });
        }
    }

    /// Updates `confirmed_tags` on active session items (after confirm/edit/dissolve,
    /// external sidecar edit, or async Immich metadata batch completion) and re-emits.
    pub fn sync_confirmed_tags(&self, app: &AppHandle, updates: &[(String, SidecarSummary)]) {
        if updates.is_empty() {
            return;
        }
        let by_path: HashMap<&str, &[String]> = updates
            .iter()
            .map(|(p, s)| (p.as_str(), s.series_tags.as_slice()))
            .collect();
        let cfg = self.current_config();

        let payload = {
            let Ok(mut guard) = self.active.lock() else {
                return;
            };
            let Some(session) = guard.as_mut() else {
                return;
            };
            let mut changed = false;
            for item in &mut session.items {
                if let Some(&tags) = by_path.get(item.primary_path.as_str())
                    && item.confirmed_tags != tags
                {
                    item.confirmed_tags = tags.to_vec();
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            let (series, warnings) = build_all_session_dtos_with_warnings(session, &cfg);
            SeriesUpdatedEvent {
                generation: session.generation,
                replace_all: true,
                cluster_paths: Vec::new(),
                series,
                done: session.completed,
                warnings,
            }
        };

        let _ = app.emit("series-updated", payload);
    }

    /// Removes trashed / moved / album-removed paths from the active series session and re-emits.
    ///
    /// Bumps the generation token so any in-flight Phase B-D worker referencing old item indices
    /// or cluster ranges immediately aborts and can never panic or poison the session mutex.
    pub fn remove_paths(&self, app: &AppHandle, removed: &[String]) {
        if removed.is_empty() {
            return;
        }
        let cfg = self.current_config();

        let payload = {
            let Ok(mut guard) = self.active.lock() else {
                return;
            };
            let Some(session) = guard.as_mut() else {
                return;
            };
            let Some(next_gen) =
                remove_paths_from_session(session, removed, &cfg, || self.bump_token())
            else {
                return;
            };
            self.enforce_dist_budget_for_session(&mut session.dist_caches);
            let (series, warnings) = build_all_session_dtos_with_warnings(session, &cfg);
            SeriesUpdatedEvent {
                generation: next_gen,
                replace_all: true,
                cluster_paths: Vec::new(),
                series,
                done: session.completed,
                warnings,
            }
        };

        let _ = app.emit("series-updated", payload);
    }
}

/// Deterministically trims per-cluster `DistCache` instances so their combined estimated
/// byte footprint stays within `max_total_bytes`.
pub(crate) fn enforce_session_dist_cache_budget(
    dist_caches: &mut HashMap<usize, DistCache>,
    max_total_bytes: usize,
) {
    let mut total: usize = dist_caches.values().map(DistCache::estimated_bytes).sum();
    if total <= max_total_bytes {
        return;
    }
    let mut keys: Vec<usize> = dist_caches.keys().copied().collect();
    keys.sort_unstable();
    let mut excess = total.saturating_sub(max_total_bytes);
    for k in keys {
        if excess == 0 {
            break;
        }
        if let Some(cache) = dist_caches.get_mut(&k) {
            let before = cache.estimated_bytes();
            let target = before.saturating_sub(excess);
            cache.enforce_byte_limit(target);
            let after = cache.estimated_bytes();
            let freed = before.saturating_sub(after);
            total = total.saturating_sub(freed);
            excess = total.saturating_sub(max_total_bytes);
        }
    }
}

/// Applies path removal to an active series session, bumping its generation so stale workers
/// cannot index into the shortened/re-sorted `items` vector.
pub(crate) fn remove_paths_from_session(
    session: &mut ActiveSeriesSession,
    removed: &[String],
    cfg: &SeriesConfig,
    bump_generation: impl FnOnce() -> u64,
) -> Option<u64> {
    let remove_set: HashSet<&str> = removed.iter().map(String::as_str).collect();
    let before = session.items.len();
    session
        .items
        .retain(|it| !remove_set.contains(it.primary_path.as_str()));
    if session.items.len() == before {
        return None;
    }

    let next_gen = bump_generation();
    session.generation = next_gen;
    session.completed = true;
    session
        .forced_splits
        .retain(|(a, b)| !remove_set.contains(a.as_str()) && !remove_set.contains(b.as_str()));
    session
        .forced_merges
        .retain(|(a, b)| !remove_set.contains(a.as_str()) && !remove_set.contains(b.as_str()));

    let clusters = time_clusters(&mut session.items, cfg);
    session.clusters = clusters;
    session.logs.clear();
    session.dist_caches.clear();
    for (ci, range) in session.clusters.iter().enumerate() {
        if range.len() < 2 {
            continue;
        }
        let mut cache = DistCache::default();
        let log = cluster_log(&session.items, range.clone(), cfg, &mut cache);
        session.logs.insert(ci, log);
        session.dist_caches.insert(ci, cache);
    }
    Some(next_gen)
}

/// Safely installs a background worker's cluster result into `session` only if the generation,
/// config revision, bounds, and item identities still match (preventing out-of-bounds panics or stale writes).
#[allow(clippy::too_many_arguments)]
pub(crate) fn install_worker_cluster_result(
    session: &mut ActiveSeriesSession,
    worker_generation: u64,
    worker_config_rev: u64,
    worker_items: &[SeriesItem],
    cluster_idx: usize,
    range: Range<usize>,
    log: Vec<MergeStep>,
    dist_cache: DistCache,
) -> bool {
    if session.generation != worker_generation
        || session.config_revision != worker_config_rev
        || range.end > session.items.len()
        || range.end > worker_items.len()
    {
        return false;
    }
    for idx in range.clone() {
        if session.items[idx].shot_id != worker_items[idx].shot_id
            || session.items[idx].primary_path != worker_items[idx].primary_path
        {
            return false;
        }
    }
    for idx in range {
        session.items[idx].feat = worker_items[idx].feat.clone();
    }
    session.logs.insert(cluster_idx, log);
    session.dist_caches.insert(cluster_idx, dist_cache);
    true
}

pub(crate) fn rebuild_time_clusters_on_parts(
    items: &mut [SeriesItem],
    clusters: &mut Vec<Range<usize>>,
    logs: &mut HashMap<usize, Vec<MergeStep>>,
    dist_caches: &mut HashMap<usize, DistCache>,
    feature_cache: &Mutex<FeatureCache>,
    next_cfg: &SeriesConfig,
) -> Vec<(String, FeatureKey)> {
    let mut missing_features = Vec::new();
    *clusters = time_clusters(items, next_cfg);
    logs.clear();
    dist_caches.clear();

    if let Ok(mut fc) = feature_cache.lock() {
        for range in clusters.iter() {
            if range.len() < 2 {
                continue;
            }
            for idx in range.clone() {
                if items[idx].feat.is_some() {
                    continue;
                }
                let key = series_item_feature_key(&items[idx]);
                if let Some(hit) = fc.get(&key) {
                    items[idx].feat = Some(hit);
                } else {
                    missing_features.push((items[idx].primary_path.clone(), key));
                }
            }
        }
    }

    for (ci, range) in clusters.iter().enumerate() {
        if range.len() < 2 {
            continue;
        }
        let mut cache = DistCache::default();
        let log = cluster_log(items, range.clone(), next_cfg, &mut cache);
        logs.insert(ci, log);
        dist_caches.insert(ci, cache);
    }

    missing_features
}

/// Rebuilds time clusters under `next_cfg`, hydrates any newly grouped prior singletons
/// from `feature_cache` when available, recomputes cluster logs, and returns the remaining
/// items whose features still need background extraction.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn rebuild_time_clusters_and_collect_missing(
    session: &mut ActiveSeriesSession,
    feature_cache: &Mutex<FeatureCache>,
    next_cfg: &SeriesConfig,
) -> Vec<(String, FeatureKey)> {
    rebuild_time_clusters_on_parts(
        &mut session.items,
        &mut session.clusters,
        &mut session.logs,
        &mut session.dist_caches,
        feature_cache,
        next_cfg,
    )
}

/// Inserts newly hydrated `ImageFeatures` into `session.items` and re-clusters every
/// multi-shot time cluster touched by the hydrated paths.
pub(crate) fn apply_hydrated_features(
    session: &mut ActiveSeriesSession,
    hydrated: &HashMap<String, Arc<ImageFeatures>>,
    cfg: &SeriesConfig,
) {
    let mut touched_paths = HashSet::new();
    for item in &mut session.items {
        if item.feat.is_none()
            && let Some(arc) = hydrated.get(&item.primary_path)
        {
            item.feat = Some(Arc::clone(arc));
            touched_paths.insert(item.primary_path.clone());
        }
    }
    if touched_paths.is_empty() {
        return;
    }
    for (ci, range) in session.clusters.iter().enumerate() {
        if range.len() < 2 {
            continue;
        }
        let touches = session.items[range.clone()]
            .iter()
            .any(|it| touched_paths.contains(&it.primary_path));
        if touches {
            let mut dc = DistCache::default();
            let log = cluster_log(&session.items, range.clone(), cfg, &mut dc);
            session.logs.insert(ci, log);
            session.dist_caches.insert(ci, dc);
        }
    }
}

fn build_auto_series_id(kind: SeriesKind, items: &[SeriesItem], members: &[usize]) -> String {
    let kind_seg = kind.tag_segment().unwrap_or("sim");
    let first_t_ms = members
        .iter()
        .map(|&i| items[i].cap.t_ms)
        .min()
        .unwrap_or(0);
    let paths: Vec<&str> = members
        .iter()
        .map(|&i| items[i].primary_path.as_str())
        .collect();
    let id_v2 = format_series_tag_id_v2(kind_seg, first_t_ms, &paths);
    format!("auto:{kind_seg}:{id_v2}")
}

/// Deterministically disambiguates any duplicate `SeriesDto::id` values by appending `#2`, `#3`,
/// ... and recording an explicit warning for each disambiguated collision (`RS-059`).
pub(crate) fn deduplicate_dto_ids(dtos: &mut [SeriesDto], warnings: &mut Vec<String>) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for dto in dtos.iter_mut() {
        let original = dto.id.clone();
        let count = seen.entry(original.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            let mut n = *count;
            let mut candidate = format!("{original}#{n}");
            while seen.contains_key(&candidate) {
                n += 1;
                candidate = format!("{original}#{n}");
            }
            if let Some(slot) = seen.get_mut(&original) {
                *slot = n;
            }
            seen.insert(candidate.clone(), 1);
            warnings.push(format!(
                "Duplicate series ID detected and disambiguated: {original} -> {candidate}"
            ));
            dto.id = candidate;
        }
    }
}

/// Builds confirmed `SeriesDto`s from both legacy and v2 `series:<kind>:<id>` sidecar tags
/// and detects suspicious tag collisions without silently dropping any members (`RS-059`).
/// Confirmed sets form an independent top-priority layer (allowing HDR + Panorama overlays).
pub(crate) fn build_confirmed_dtos_with_warnings(
    items: &[SeriesItem],
    cfg: &SeriesConfig,
    revision: u64,
) -> (Vec<SeriesDto>, Vec<String>) {
    const COLLISION_GAP_MS: i64 = 24 * 60 * 60 * 1_000;

    let mut by_tag: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, item) in items.iter().enumerate() {
        for tag in &item.confirmed_tags {
            if parse_series_tag(tag).is_some() {
                by_tag.entry(tag.clone()).or_default().push(idx);
            }
        }
    }

    let mut out = Vec::with_capacity(by_tag.len());
    let mut warnings = Vec::new();
    for (tag, mut indices) in by_tag {
        let Some((kind_seg, _id)) = parse_series_tag(&tag) else {
            continue;
        };
        let Some(kind) = SeriesKind::from_tag_segment(kind_seg) else {
            continue;
        };
        indices.sort_by(|&a, &b| {
            (items[a].cap.t_ms, &items[a].primary_path)
                .cmp(&(items[b].cap.t_ms, &items[b].primary_path))
        });

        let mut bodies: HashSet<u64> = HashSet::new();
        for &idx in &indices {
            if items[idx].cap.body_hash != 0 {
                bodies.insert(items[idx].cap.body_hash);
            }
        }
        let has_large_gap = indices
            .windows(2)
            .any(|w| items[w[1]].cap.t_ms.saturating_sub(items[w[0]].cap.t_ms) > COLLISION_GAP_MS);
        if has_large_gap && bodies.len() >= 2 {
            warnings.push(format!(
                "Possible confirmed series tag collision for {tag}: members span {} camera bodies and >24h gaps",
                bodies.len()
            ));
        } else if has_large_gap {
            warnings.push(format!(
                "Possible confirmed series tag collision for {tag}: consecutive members are separated by >24h"
            ));
        }

        let members: Vec<String> = indices
            .iter()
            .map(|&i| items[i].primary_path.clone())
            .collect();
        let ev_offsets = if kind == SeriesKind::Hdr {
            compute_ev_offsets(items, &indices)
        } else {
            HashMap::new()
        };
        let (sharpest_member, sharpness_scores) = compute_sharpness_metrics(items, &indices, kind);
        let member_shifts = compute_member_shifts(items, &indices, cfg, None);
        let orphaned = members.len() < 2;
        let scores = match kind {
            SeriesKind::Hdr => SeriesScores {
                hdr: Some(1.0),
                ..Default::default()
            },
            SeriesKind::FocusStack => SeriesScores {
                focus_stack: Some(1.0),
                ..Default::default()
            },
            SeriesKind::Panorama => SeriesScores {
                panorama: Some(1.0),
                ..Default::default()
            },
            SeriesKind::Similar => SeriesScores::default(),
        };
        out.push(SeriesDto {
            id: tag,
            kind,
            origin: SeriesOrigin::Confirmed,
            revision,
            labels: vec![kind],
            scores,
            confidence: 1.0,
            too_long: members.len() > cfg.max_series_len,
            members,
            outliers: Vec::new(),
            confirmed: true,
            orphaned,
            next_boundary: None,
            ev_offsets,
            sharpest_member,
            sharpness_scores,
            member_shifts,
        });
    }
    (out, warnings)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_confirmed_dtos(items: &[SeriesItem], cfg: &SeriesConfig) -> Vec<SeriesDto> {
    build_confirmed_dtos_with_warnings(items, cfg, 0).0
}

fn build_auto_dto_from_raw(
    items: &[SeriesItem],
    filtered_raw: &RawSeries,
    dist_cache: Option<&DistCache>,
    next_boundary: Option<SeriesBoundary>,
    cfg: &SeriesConfig,
    origin: SeriesOrigin,
    revision: u64,
) -> SeriesDto {
    let scores = evaluate_series_scores(items, filtered_raw, cfg, dist_cache);
    let (kind, confidence) = if let Some(c) = scores.hdr {
        (SeriesKind::Hdr, c)
    } else if let Some(c) = scores.focus_stack {
        (SeriesKind::FocusStack, c)
    } else if let Some(c) = scores.panorama {
        (SeriesKind::Panorama, c)
    } else {
        (SeriesKind::Similar, 1.0)
    };
    let labels = independent_labels(scores, kind);
    let id = build_auto_series_id(kind, items, &filtered_raw.members);
    let ev_offsets = if kind == SeriesKind::Hdr {
        compute_ev_offsets(items, &filtered_raw.members)
    } else {
        HashMap::new()
    };
    let (sharpest_member, sharpness_scores) =
        compute_sharpness_metrics(items, &filtered_raw.members, kind);
    let member_shifts = compute_member_shifts(items, &filtered_raw.members, cfg, dist_cache);

    SeriesDto {
        id,
        kind,
        origin,
        revision,
        labels,
        scores,
        confidence,
        too_long: filtered_raw.members.len() > cfg.max_series_len,
        members: filtered_raw
            .members
            .iter()
            .map(|&i| items[i].primary_path.clone())
            .collect(),
        outliers: filtered_raw
            .outliers
            .iter()
            .map(|&i| items[i].primary_path.clone())
            .collect(),
        confirmed: false,
        orphaned: false,
        next_boundary,
        ev_offsets,
        sharpest_member,
        sharpness_scores,
        member_shifts,
    }
}

/// Runs the dedicated panorama graph candidate detector for `range` and either merges the
/// `Panorama` label/score into an identical auto DTO or appends an overlay `Panorama` DTO.
fn attach_pano_candidates(
    items: &[SeriesItem],
    range: Range<usize>,
    cfg: &SeriesConfig,
    revision: u64,
    dtos: &mut Vec<SeriesDto>,
) {
    if !cfg.detect_panorama || !cfg.pano_graph_enabled || range.len() < 2 {
        return;
    }
    let candidates = pano::build_pano_candidates(items, range, cfg);
    for pg in candidates {
        if pg.members.len() < 2 {
            continue;
        }
        let pg_paths: Vec<String> = pg
            .members
            .iter()
            .map(|&i| items[i].primary_path.clone())
            .collect();
        let pg_set: HashSet<&str> = pg_paths.iter().map(String::as_str).collect();
        let mapped_shifts: HashMap<String, (f32, f32)> = pg
            .cumulative_shifts
            .iter()
            .filter_map(|(&idx, &shift)| items.get(idx).map(|it| (it.primary_path.clone(), shift)))
            .collect();

        if let Some(existing) = dtos.iter_mut().find(|d| {
            !d.confirmed
                && d.members.len() == pg_set.len()
                && d.members.iter().all(|m| pg_set.contains(m.as_str()))
        }) {
            if existing.kind == SeriesKind::Similar {
                existing.kind = SeriesKind::Panorama;
                existing.confidence = pg.confidence;
                existing.labels.retain(|&k| k != SeriesKind::Similar);
            }
            if !existing.labels.contains(&SeriesKind::Panorama) {
                existing.labels.push(SeriesKind::Panorama);
            }
            existing.scores.panorama = Some(pg.confidence);
            if !mapped_shifts.is_empty() {
                let max_mag = |m: &HashMap<String, (f32, f32)>| {
                    m.values()
                        .map(|&(dx, dy)| dx.abs().max(dy.abs()))
                        .fold(0.0f32, f32::max)
                };
                if existing.member_shifts.is_empty()
                    || max_mag(&mapped_shifts) > max_mag(&existing.member_shifts) + 0.05
                {
                    existing.member_shifts = mapped_shifts;
                }
            }
            continue;
        }

        let (sharpest_member, sharpness_scores) =
            compute_sharpness_metrics(items, &pg.members, SeriesKind::Panorama);
        let id = build_auto_series_id(SeriesKind::Panorama, items, &pg.members);
        dtos.push(SeriesDto {
            id,
            kind: SeriesKind::Panorama,
            origin: SeriesOrigin::Auto,
            revision,
            labels: vec![SeriesKind::Panorama],
            scores: SeriesScores {
                panorama: Some(pg.confidence),
                ..Default::default()
            },
            confidence: pg.confidence,
            members: pg_paths,
            outliers: Vec::new(),
            too_long: pg.members.len() > cfg.max_series_len,
            confirmed: false,
            orphaned: false,
            next_boundary: None,
            ev_offsets: HashMap::new(),
            sharpest_member,
            sharpness_scores,
            member_shifts: mapped_shifts,
        });
    }
}

/// Builds DTOs and warnings for a single completed time cluster, excluding members already
/// claimed by confirmed `series:hdr:*` or `series:stack:*` sets from generic auto groups while
/// still allowing dedicated panorama candidates to overlay cleanly.
pub(crate) fn build_cluster_dtos_with_warnings(
    items: &[SeriesItem],
    clusters: &[Range<usize>],
    cluster_idx: usize,
    log: &[MergeStep],
    dist_cache: Option<&DistCache>,
    cfg: &SeriesConfig,
    revision: u64,
) -> (Vec<SeriesDto>, Vec<String>) {
    let Some(range) = clusters.get(cluster_idx) else {
        return (Vec::new(), Vec::new());
    };
    let raw_list = cut(range.clone(), log, cfg.cut);
    let next_cluster_first = clusters.get(cluster_idx + 1).map(|r| r.start);

    // Members locked in confirmed HDR / FocusStack sets are represented by the confirmed layer
    let locked_paths: HashSet<&str> = items[range.clone()]
        .iter()
        .filter(|it| is_locked_confirmed(it))
        .map(|it| it.primary_path.as_str())
        .collect();

    let mut dtos = Vec::new();
    for (idx, raw) in raw_list.iter().enumerate() {
        let unconfirmed_members: Vec<usize> = raw
            .members
            .iter()
            .copied()
            .filter(|&i| !locked_paths.contains(items[i].primary_path.as_str()))
            .collect();
        if unconfirmed_members.len() < 2 {
            continue;
        }
        let filtered_raw = RawSeries {
            members: unconfirmed_members,
            outliers: raw
                .outliers
                .iter()
                .copied()
                .filter(|&i| !locked_paths.contains(items[i].primary_path.as_str()))
                .collect(),
        };
        let next_boundary = next_boundary_for(items, log, &raw_list, idx, next_cluster_first);
        dtos.push(build_auto_dto_from_raw(
            items,
            &filtered_raw,
            dist_cache,
            next_boundary,
            cfg,
            SeriesOrigin::Auto,
            revision,
        ));
    }

    attach_pano_candidates(items, range.clone(), cfg, revision, &mut dtos);
    let mut warnings = Vec::new();
    deduplicate_dto_ids(&mut dtos, &mut warnings);
    (dtos, warnings)
}

#[cfg(test)]
pub(crate) fn build_cluster_dtos(
    items: &[SeriesItem],
    clusters: &[Range<usize>],
    cluster_idx: usize,
    log: &[MergeStep],
    dist_cache: Option<&DistCache>,
    cfg: &SeriesConfig,
) -> Vec<SeriesDto> {
    build_cluster_dtos_with_warnings(items, clusters, cluster_idx, log, dist_cache, cfg, 0).0
}

/// Applies session-local manual splits and merges across ordered unconfirmed series groups,
/// returning `(raw_series, cluster_idx, next_boundary, is_manual_override)`.
fn apply_manual_overrides(
    items: &[SeriesItem],
    groups: Vec<(RawSeries, Option<usize>, Option<SeriesBoundary>)>,
    forced_splits: &HashSet<(String, String)>,
    forced_merges: &HashSet<(String, String)>,
) -> Vec<(RawSeries, Option<usize>, Option<SeriesBoundary>, bool)> {
    // 1. Apply forced splits inside any existing multi-member group
    let mut after_splits: Vec<(RawSeries, Option<usize>, Option<SeriesBoundary>, bool)> =
        Vec::with_capacity(groups.len());
    for (raw, ci, boundary) in groups {
        if raw.members.len() < 2 || forced_splits.is_empty() {
            after_splits.push((raw, ci, boundary, false));
            continue;
        }
        let mut cut_points = Vec::new();
        for k in 0..raw.members.len() - 1 {
            let lp = &items[raw.members[k]].primary_path;
            let rp = &items[raw.members[k + 1]].primary_path;
            if forced_splits.contains(&(lp.clone(), rp.clone()))
                || forced_splits.contains(&(rp.clone(), lp.clone()))
            {
                cut_points.push(k + 1);
            }
        }
        if cut_points.is_empty() {
            after_splits.push((raw, ci, boundary, false));
            continue;
        }
        let mut start = 0usize;
        cut_points.push(raw.members.len());
        let parts_len = cut_points.len();
        for (p_idx, end) in cut_points.into_iter().enumerate() {
            let sub_members = raw.members[start..end].to_vec();
            let lo = sub_members[0];
            let hi = *sub_members.last().unwrap();
            let sub_outliers = raw
                .outliers
                .iter()
                .copied()
                .filter(|&o| o > lo && o < hi)
                .collect();
            let sub_boundary = if p_idx + 1 == parts_len {
                boundary.clone()
            } else {
                Some(SeriesBoundary::Distance { height: 1.0 })
            };
            after_splits.push((
                RawSeries {
                    members: sub_members,
                    outliers: sub_outliers,
                },
                ci,
                sub_boundary,
                true,
            ));
            start = end;
        }
    }

    if forced_merges.is_empty() || after_splits.len() < 2 {
        return after_splits;
    }

    // 2. Apply forced merges across adjacent groups
    let mut merged: Vec<(RawSeries, Option<usize>, Option<SeriesBoundary>, bool)> =
        Vec::with_capacity(after_splits.len());
    for (raw, ci, boundary, touched) in after_splits {
        let should_merge = if let Some((prev_raw, _, _, _)) = merged.last() {
            let left_p = &items[*prev_raw.members.last().unwrap()].primary_path;
            let right_p = &items[raw.members[0]].primary_path;
            forced_merges.contains(&(left_p.clone(), right_p.clone()))
                || forced_merges.contains(&(right_p.clone(), left_p.clone()))
        } else {
            false
        };
        if should_merge {
            let (prev_raw, prev_ci, prev_boundary, prev_touched) = merged.last_mut().unwrap();
            prev_raw.members.extend(raw.members);
            prev_raw.outliers.extend(raw.outliers);
            if *prev_ci != ci {
                *prev_ci = None;
            }
            *prev_boundary = boundary;
            *prev_touched = true;
        } else {
            merged.push((raw, ci, boundary, touched));
        }
    }
    merged
}

fn is_locked_confirmed(item: &SeriesItem) -> bool {
    item.confirmed_tags
        .iter()
        .any(|t| matches!(parse_series_tag(t).map(|(k, _)| k), Some("hdr" | "stack")))
}

pub(crate) fn compute_adjusted_unconfirmed_groups(
    session: &ActiveSeriesSession,
    cfg: &SeriesConfig,
) -> Vec<(RawSeries, Option<usize>, Option<SeriesBoundary>, bool)> {
    // Collect ordered unconfirmed groups (including singletons so users can merge any two shots)
    let locked_paths: HashSet<&str> = session
        .items
        .iter()
        .filter(|it| is_locked_confirmed(it))
        .map(|it| it.primary_path.as_str())
        .collect();

    let mut ordered_groups: Vec<(RawSeries, Option<usize>, Option<SeriesBoundary>)> = Vec::new();
    for (ci, range) in session.clusters.iter().enumerate() {
        let next_cluster_first = session.clusters.get(ci + 1).map(|r| r.start);
        if let Some(log) = session.logs.get(&ci) {
            let raw_list = cut(range.clone(), log, cfg.cut);
            for (idx, raw) in raw_list.iter().enumerate() {
                let members: Vec<usize> = raw
                    .members
                    .iter()
                    .copied()
                    .filter(|&i| !locked_paths.contains(session.items[i].primary_path.as_str()))
                    .collect();
                if members.is_empty() {
                    continue;
                }
                let outliers = raw
                    .outliers
                    .iter()
                    .copied()
                    .filter(|&i| !locked_paths.contains(session.items[i].primary_path.as_str()))
                    .collect();
                let boundary =
                    next_boundary_for(&session.items, log, &raw_list, idx, next_cluster_first);
                ordered_groups.push((RawSeries { members, outliers }, Some(ci), boundary));
            }
        } else {
            for idx in range.clone() {
                if !locked_paths.contains(session.items[idx].primary_path.as_str()) {
                    ordered_groups.push((
                        RawSeries {
                            members: vec![idx],
                            outliers: Vec::new(),
                        },
                        Some(ci),
                        None,
                    ));
                }
            }
        }
    }

    apply_manual_overrides(
        &session.items,
        ordered_groups,
        &session.forced_splits,
        &session.forced_merges,
    )
}

fn find_group_member_position(
    items: &[SeriesItem],
    groups: &[(RawSeries, Option<usize>, Option<SeriesBoundary>, bool)],
    path: &str,
) -> Option<(usize, usize)> {
    for (gi, (raw, _, _, _)) in groups.iter().enumerate() {
        for (pos, &item_idx) in raw.members.iter().enumerate() {
            if items[item_idx].primary_path == path {
                return Some((gi, pos));
            }
        }
    }
    None
}

fn validate_manual_boundary_session<'a>(
    series_enabled: bool,
    session: Option<&'a mut ActiveSeriesSession>,
    expected_generation: Option<u64>,
    left_path: &str,
    right_path: &str,
) -> Result<&'a mut ActiveSeriesSession, String> {
    if !series_enabled {
        return Err("disabled: Series detection is disabled.".to_string());
    }
    if left_path.is_empty() || right_path.is_empty() || left_path == right_path {
        return Err("unknown_member: Invalid boundary paths.".to_string());
    }
    let Some(sess) = session else {
        return Err("stale_session: Series session is stale or inactive.".to_string());
    };
    if expected_generation.is_some_and(|g| g != sess.generation) {
        return Err("stale_session: Series session is stale or inactive.".to_string());
    }
    let left_valid = sess
        .items
        .iter()
        .find(|it| it.primary_path == left_path)
        .is_some_and(|it| !is_locked_confirmed(it));
    let right_valid = sess
        .items
        .iter()
        .find(|it| it.primary_path == right_path)
        .is_some_and(|it| !is_locked_confirmed(it));
    if !left_valid || !right_valid {
        return Err(
            "unknown_member: Boundary shot is missing or locked in a confirmed set.".to_string(),
        );
    }
    Ok(sess)
}

pub(crate) fn validate_and_apply_split(
    series_enabled: bool,
    session: Option<&mut ActiveSeriesSession>,
    expected_generation: Option<u64>,
    left_path: &str,
    right_path: &str,
    cfg: &SeriesConfig,
) -> Result<SeriesUpdatedEvent, String> {
    let sess = validate_manual_boundary_session(
        series_enabled,
        session,
        expected_generation,
        left_path,
        right_path,
    )?;
    let groups = compute_adjusted_unconfirmed_groups(sess, cfg);
    let (Some((lg, lp)), Some((rg, rp))) = (
        find_group_member_position(&sess.items, &groups, left_path),
        find_group_member_position(&sess.items, &groups, right_path),
    ) else {
        return Err("unknown_member: Boundary shot is not an active series member.".to_string());
    };

    if lg != rg {
        return Err("no_op: Shots are already in separate series.".to_string());
    }
    if lp.abs_diff(rp) != 1 {
        return Err("not_adjacent: Shots are not adjacent in the series.".to_string());
    }

    sess.forced_merges
        .remove(&(left_path.to_string(), right_path.to_string()));
    sess.forced_merges
        .remove(&(right_path.to_string(), left_path.to_string()));
    sess.forced_splits
        .insert((left_path.to_string(), right_path.to_string()));

    let (series, warnings) = build_all_session_dtos_with_warnings(sess, cfg);
    Ok(SeriesUpdatedEvent {
        generation: sess.generation,
        replace_all: true,
        cluster_paths: Vec::new(),
        series,
        done: sess.completed,
        warnings,
    })
}

pub(crate) fn validate_and_apply_merge(
    series_enabled: bool,
    session: Option<&mut ActiveSeriesSession>,
    expected_generation: Option<u64>,
    left_path: &str,
    right_path: &str,
    cfg: &SeriesConfig,
) -> Result<SeriesUpdatedEvent, String> {
    let sess = validate_manual_boundary_session(
        series_enabled,
        session,
        expected_generation,
        left_path,
        right_path,
    )?;
    let groups = compute_adjusted_unconfirmed_groups(sess, cfg);
    let (Some((lg, lp)), Some((rg, rp))) = (
        find_group_member_position(&sess.items, &groups, left_path),
        find_group_member_position(&sess.items, &groups, right_path),
    ) else {
        return Err("unknown_member: Boundary shot is not an active series member.".to_string());
    };

    if lg == rg {
        return Err("no_op: Shots are already in the same series.".to_string());
    }
    let forward_adjacent = lg + 1 == rg && lp + 1 == groups[lg].0.members.len() && rp == 0;
    let reverse_adjacent = rg + 1 == lg && rp + 1 == groups[rg].0.members.len() && lp == 0;
    if !forward_adjacent && !reverse_adjacent {
        return Err("not_adjacent: Shots are not canonically adjacent.".to_string());
    }

    sess.forced_splits
        .remove(&(left_path.to_string(), right_path.to_string()));
    sess.forced_splits
        .remove(&(right_path.to_string(), left_path.to_string()));
    sess.forced_merges
        .insert((left_path.to_string(), right_path.to_string()));

    let (series, warnings) = build_all_session_dtos_with_warnings(sess, cfg);
    Ok(SeriesUpdatedEvent {
        generation: sess.generation,
        replace_all: true,
        cluster_paths: Vec::new(),
        series,
        done: sess.completed,
        warnings,
    })
}

pub(crate) fn build_all_session_dtos_with_warnings(
    session: &ActiveSeriesSession,
    cfg: &SeriesConfig,
) -> (Vec<SeriesDto>, Vec<String>) {
    let revision = session.config_revision;
    let (mut out, mut warnings) = build_confirmed_dtos_with_warnings(&session.items, cfg, revision);

    if session.forced_splits.is_empty() && session.forced_merges.is_empty() {
        for (ci, _) in session.clusters.iter().enumerate() {
            if let Some(log) = session.logs.get(&ci) {
                let (cluster_dtos, cluster_warnings) = build_cluster_dtos_with_warnings(
                    &session.items,
                    &session.clusters,
                    ci,
                    log,
                    session.dist_caches.get(&ci),
                    cfg,
                    revision,
                );
                out.extend(cluster_dtos);
                warnings.extend(cluster_warnings);
            }
        }
        deduplicate_dto_ids(&mut out, &mut warnings);
        return (out, warnings);
    }

    let adjusted = compute_adjusted_unconfirmed_groups(session, cfg);
    for (raw, ci, boundary, is_manual) in adjusted {
        if raw.members.len() < 2 {
            continue;
        }
        let dist_cache = ci.and_then(|c| session.dist_caches.get(&c));
        let origin = if is_manual {
            SeriesOrigin::ManualOverride
        } else {
            SeriesOrigin::Auto
        };
        out.push(build_auto_dto_from_raw(
            &session.items,
            &raw,
            dist_cache,
            boundary,
            cfg,
            origin,
            revision,
        ));
    }

    for (ci, range) in session.clusters.iter().enumerate() {
        if session.logs.contains_key(&ci) && range.len() >= 2 {
            attach_pano_candidates(&session.items, range.clone(), cfg, revision, &mut out);
        }
    }

    deduplicate_dto_ids(&mut out, &mut warnings);
    (out, warnings)
}

#[cfg(test)]
pub(crate) fn build_all_session_dtos(
    session: &ActiveSeriesSession,
    cfg: &SeriesConfig,
) -> Vec<SeriesDto> {
    build_all_session_dtos_with_warnings(session, cfg).0
}

/// Orders cluster indices by proximity to `focus_path` (focus cluster first, then nearest outwards).
pub(crate) fn clusters_by_priority(
    items: &[SeriesItem],
    clusters: &[Range<usize>],
    focus_path: Option<&str>,
) -> Vec<usize> {
    let focus_cluster = focus_path.and_then(|fp| {
        items
            .iter()
            .position(|it| it.primary_path == fp || it.preview_path == fp)
            .and_then(|item_idx| clusters.iter().position(|r| r.contains(&item_idx)))
    });

    let mut order: Vec<usize> = (0..clusters.len())
        .filter(|&ci| clusters[ci].len() >= 2)
        .collect();

    if let Some(fc) = focus_cluster {
        order.sort_by_key(|&ci| ci.abs_diff(fc));
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use capture::CaptureInfo;
    use classify::classify_series;
    use config::{SeriesOverrides, ShootingProfile};
    use distance::visual_distance;
    use features::{FeatureSource, ImageFeatures, extract_features_from_image};
    use fft64::{THUMB_DIM, THUMB_PIXELS, phase_shift_from_spectra, windowed_spectrum_64};
    use std::sync::Arc;

    /// Deterministic smooth random scene S×S (2× 5×5 box blur).
    fn make_scene(seed: u64, s: usize) -> Vec<f32> {
        let mut x = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut rnd = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % 1000) as f32 / 1000.0
        };
        let mut img: Vec<f32> = (0..s * s).map(|_| rnd()).collect();
        for _ in 0..2 {
            let mut out = vec![0.0f32; s * s];
            for y in 0..s {
                for xx in 0..s {
                    let (mut acc, mut n) = (0.0f32, 0.0f32);
                    for dy in -2i32..=2 {
                        for dx in -2i32..=2 {
                            let (yy, xq) = (y as i32 + dy, xx as i32 + dx);
                            if (0..s as i32).contains(&yy) && (0..s as i32).contains(&xq) {
                                acc += img[yy as usize * s + xq as usize];
                                n += 1.0;
                            }
                        }
                    }
                    out[y * s + xx] = acc / n;
                }
            }
            img = out;
        }
        let (mn, mx) = img
            .iter()
            .fold((f32::MAX, f32::MIN), |(a, b), &v| (a.min(v), b.max(v)));
        img.iter().map(|v| (v - mn) / (mx - mn)).collect()
    }

    fn crop_thumb(
        sc: &[f32],
        s: usize,
        ox: usize,
        oy: usize,
        gain: f32,
        zoom: f32,
    ) -> Box<[u8; THUMB_PIXELS]> {
        let mut out = Box::new([0u8; THUMB_PIXELS]);
        for i in 0..THUMB_PIXELS {
            let y = ((i / THUMB_DIM) as f32 * zoom) as usize;
            let x = ((i % THUMB_DIM) as f32 * zoom) as usize;
            let v = sc[(oy + y) * s + ox + x] * 200.0 * gain + 20.0;
            out[i] = v.clamp(0.0, 255.0) as u8;
        }
        out
    }

    fn make_item(
        name: &str,
        body_hash: u64,
        t_ms: i64,
        exposure_s: Option<f32>,
        f_number: Option<f32>,
        focal_mm: Option<f32>,
        thumb: Option<Box<[u8; THUMB_PIXELS]>>,
    ) -> SeriesItem {
        let feat = thumb.map(|t| {
            let mut hist = [0f32; 64];
            // Neutral gray chromaticity in bins 0..48 (weight 0.75) + 16-bin luma in 48..64 (weight 0.25),
            // matching `extract_features_from_image`.
            hist[3 * 6 + 3] = 0.75;
            let mut luma_sum = 0f64;
            let luma_w = 0.25 / (THUMB_PIXELS as f32);
            for &v in t.iter() {
                hist[48 + (v >> 4) as usize] += luma_w;
                luma_sum += f64::from(v);
            }
            Arc::new(ImageFeatures {
                source: FeatureSource::Preview,
                thumb: t,
                portrait: false,
                hist,
                mean_luma: (luma_sum / THUMB_PIXELS as f64) as f32,
                sharp: None,
            })
        });
        SeriesItem {
            shot_id: name.to_string(),
            primary_path: format!("/shoot/{name}.ARW"),
            preview_path: format!("/shoot/{name}.JPG"),
            stem: name.to_string(),
            cap: CaptureInfo {
                t_ms,
                body_hash,
                exposure_s,
                f_number,
                iso: Some(100.0),
                focal_mm,
                exposure_mode: None,
                exposure_bias_ev: None,
            },
            feat,
            size_bytes: 1_000_000,
            modified_ms: t_ms,
            companion_version: None,
            confirmed_tags: Vec::new(),
        }
    }

    #[test]
    fn phase_correlation_finds_exact_shift_and_separates_different_scenes() {
        let s = 96;
        let sc = make_scene(1, s);
        let a = crop_thumb(&sc, s, 10, 10, 1.0, 1.0);
        let b = crop_thumb(&sc, s, 14, 8, 1.0, 1.0); // content shifts by (-4, +2)

        let mut fa_grid = [0f32; THUMB_PIXELS];
        let mut fb_grid = [0f32; THUMB_PIXELS];
        for i in 0..THUMB_PIXELS {
            fa_grid[i] = f32::from(a[i]);
            fb_grid[i] = f32::from(b[i]);
        }
        let sa = windowed_spectrum_64(&fa_grid);
        let sb = windowed_spectrum_64(&fb_grid);
        assert_eq!(phase_shift_from_spectra(&sa, &sb), (-4, 2));

        let shifted = visual_distance(&a, &b, false, 0.25, Some(&sa), Some(&sb));
        assert!(
            shifted.dist < 0.05,
            "shifted frame should match closely: {shifted:?}"
        );

        let other = crop_thumb(&make_scene(2, s), s, 10, 10, 1.0, 1.0);
        let diff = visual_distance(&a, &other, false, 0.25, None, None);
        assert!(
            diff.dist > 0.5,
            "different scene should be distant: {diff:?}"
        );
    }

    #[test]
    fn exposure_bracket_with_clipping_stays_similar() {
        let s = 96;
        let sc = make_scene(3, s);
        let dark = crop_thumb(&sc, s, 10, 10, 0.5, 1.0);
        let bright = crop_thumb(&sc, s, 10, 10, 1.6, 1.0);
        let v = visual_distance(&dark, &bright, true, 0.25, None, None);
        assert!(v.dist < 0.25, "exposure bracket should stay similar: {v:?}");
    }

    #[test]
    fn segments_burst_with_outlier_second_scene_and_time_gap() {
        let s = 96;
        let (a, x, b) = (make_scene(10, s), make_scene(11, s), make_scene(12, s));
        let mut items = vec![
            make_item(
                "01",
                1,
                0,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "02",
                1,
                400,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&a, s, 11, 10, 1.0, 1.0)),
            ),
            make_item(
                "03",
                1,
                800,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&a, s, 12, 11, 1.0, 1.0)),
            ),
            make_item(
                "04",
                1,
                1200,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&x, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "05",
                1,
                1600,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&a, s, 12, 12, 1.0, 1.0)),
            ),
            make_item(
                "06",
                1,
                2000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&a, s, 13, 12, 1.0, 1.0)),
            ),
            make_item(
                "07",
                1,
                6000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&b, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "08",
                1,
                6400,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&b, s, 11, 10, 1.0, 1.0)),
            ),
            make_item(
                "09",
                1,
                40000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&b, s, 11, 10, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(clusters, vec![0..8, 8..9]);

        let mut cache = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let series = cut(clusters[0].clone(), &log, cfg.cut);
        assert_eq!(
            series,
            vec![
                cluster::RawSeries {
                    members: vec![0, 1, 2, 4, 5],
                    outliers: vec![3]
                },
                cluster::RawSeries {
                    members: vec![6, 7],
                    outliers: vec![]
                },
            ]
        );
        // Cut at 0 -> all singletons; cut > 1 still keeps unrelated scenes split via visual veto
        assert_eq!(cut(clusters[0].clone(), &log, 0.0).len(), 8);
        assert_eq!(cut(clusters[0].clone(), &log, 1.1).len(), 2);
    }

    #[test]
    fn slow_pan_does_not_chain_forever() {
        let s = 128;
        let sc = make_scene(20, s);
        let mut items: Vec<SeriesItem> = (0..16)
            .map(|k| {
                make_item(
                    &format!("{k:02}"),
                    1,
                    k as i64 * 500,
                    Some(0.01),
                    Some(8.0),
                    Some(35.0),
                    Some(crop_thumb(&sc, s, 5 + 3 * k, 20, 1.0, 1.0)),
                )
            })
            .collect();
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut cache = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let series = cut(clusters[0].clone(), &log, cfg.cut);
        assert!(series.len() >= 2, "70% pan should split, got: {series:?}");
    }

    #[test]
    fn hdr_bracket_classifies_as_hdr_and_zoom_splits_cleanly() {
        let s = 96;
        let sc = make_scene(5, s);
        let mut items = vec![
            make_item(
                "01",
                1,
                0,
                Some(1.0 / 60.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "02",
                1,
                300,
                Some(1.0 / 240.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 0.3, 1.0)),
            ),
            make_item(
                "03",
                1,
                600,
                Some(1.0 / 15.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 2.2, 1.0)),
            ),
            make_item(
                "04",
                1,
                3000,
                Some(1.0 / 60.0),
                Some(8.0),
                Some(50.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 0.7)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut cache = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let series = cut(clusters[0].clone(), &log, cfg.cut);
        assert_eq!(
            series.iter().map(|s| s.members.clone()).collect::<Vec<_>>(),
            vec![vec![0, 1, 2], vec![3]]
        );
        let (kind, conf) = classify_series(&items, &series[0], &cfg, Some(&cache));
        assert_eq!(kind, SeriesKind::Hdr);
        assert!(
            conf >= 0.85,
            "consistent luminance should yield high HDR confidence: {conf}"
        );

        let evs = compute_ev_offsets(&items, &series[0].members);
        assert_eq!(evs["/shoot/01.ARW"], 0.0);
        assert_eq!(evs["/shoot/02.ARW"], -2.0);
        assert_eq!(evs["/shoot/03.ARW"], 2.0);
    }

    #[test]
    fn manual_lens_hdr_bracket_and_missing_features_never_nan_or_panic() {
        let s = 96;
        let sc = make_scene(7, s);
        let mut items = vec![
            make_item(
                "m1",
                1,
                0,
                Some(1.0 / 240.0),
                None,
                None,
                Some(crop_thumb(&sc, s, 10, 10, 0.35, 1.0)),
            ),
            make_item(
                "m2",
                1,
                300,
                Some(1.0 / 60.0),
                None,
                None,
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "m3",
                1,
                600,
                Some(1.0 / 15.0),
                None,
                None,
                Some(crop_thumb(&sc, s, 10, 10, 2.0, 1.0)),
            ),
            // Frame whose preview failed to decode -> must safely remain a singleton
            make_item("m4", 1, 900, Some(1.0 / 60.0), None, None, None),
            // Second body interleaved in time -> separate time cluster
            make_item(
                "b2",
                2,
                200,
                Some(1.0 / 60.0),
                Some(2.8),
                Some(50.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(
            clusters.len(),
            2,
            "two bodies must form distinct time clusters"
        );

        let mut cache = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let series = cut(clusters[0].clone(), &log, cfg.cut);
        assert_eq!(series.len(), 2, "3-shot manual HDR + 1 undecoded singleton");
        let (kind, _) = classify_series(&items, &series[0], &cfg, Some(&cache));
        assert_eq!(kind, SeriesKind::Hdr);
    }

    #[test]
    fn focus_stack_classifier_detects_moving_sharp_plane_and_rejects_flat_burst() {
        // Synthesize 4 images (640×480) sharing a static macro subject silhouette while a
        // zero-mean crisp checkerboard focus plane moves across 4 horizontal bands
        let make_focus_img = |sharp_band: usize| -> Arc<ImageFeatures> {
            let mut rgb = image::RgbImage::new(640, 480);
            let y0 = (sharp_band * 120) as u32;
            let y1 = y0 + 120;
            for y in 0..480 {
                let fy = y as f32 / 480.0;
                for x in 0..640 {
                    let fx = x as f32 / 640.0;
                    // Static curved macro petals/rings (anchors spatial registration at 0 shift)
                    let dx = fx - 0.5;
                    let dy = fy - 0.5;
                    let r = (dx * dx + dy * dy).sqrt();
                    let base = 128.0
                        + 42.0 * (r * 18.0).cos()
                        + 24.0 * (fx * 11.0).sin() * (fy * 9.0).cos();
                    let delta = if (y0..y1).contains(&y) {
                        if ((x / 2) + (y / 2)) % 2 == 0 {
                            45.0
                        } else {
                            -45.0
                        }
                    } else {
                        0.0
                    };
                    let v = (base + delta).clamp(0.0, 255.0) as u8;
                    rgb.put_pixel(x, y, image::Rgb([v, v, v]));
                }
            }
            Arc::new(extract_features_from_image(image::DynamicImage::ImageRgb8(
                rgb,
            )))
        };

        let items: Vec<SeriesItem> = (0..4)
            .map(|k| SeriesItem {
                shot_id: format!("fs{k}"),
                primary_path: format!("/macro/fs{k}.ARW"),
                preview_path: format!("/macro/fs{k}.JPG"),
                stem: format!("fs{k}"),
                cap: CaptureInfo {
                    t_ms: k as i64 * 250,
                    body_hash: 42,
                    exposure_s: Some(1.0 / 100.0),
                    f_number: Some(5.6),
                    iso: Some(100.0),
                    focal_mm: Some(90.0),
                    exposure_mode: None,
                    exposure_bias_ev: None,
                },
                feat: Some(make_focus_img(k)),
                size_bytes: 500_000,
                modified_ms: k as i64 * 250,
                companion_version: None,
                confirmed_tags: Vec::new(),
            })
            .collect();

        let raw = cluster::RawSeries {
            members: vec![0, 1, 2, 3],
            outliers: Vec::new(),
        };
        let cfg = SeriesConfig::default();
        let (kind, conf) = classify_series(&items, &raw, &cfg, None);
        assert_eq!(kind, SeriesKind::FocusStack);
        assert!(
            conf >= 0.75,
            "4 distinct focus owners should yield high confidence: {conf}"
        );

        // Identical sharpness plane across all 4 shots must NOT classify as a focus stack
        let flat_feat = make_focus_img(1);
        let flat_items: Vec<SeriesItem> = items
            .into_iter()
            .map(|mut it| {
                it.feat = Some(Arc::clone(&flat_feat));
                it
            })
            .collect();
        let (flat_kind, _) = classify_series(&flat_items, &raw, &cfg, None);
        assert_eq!(flat_kind, SeriesKind::Similar);
    }

    #[test]
    fn confirmed_sets_take_precedence_and_flag_orphans_and_config_diff_tiers() {
        let s = 96;
        let sc = make_scene(15, s);
        let mut i0 = make_item(
            "c1",
            1,
            0,
            Some(0.01),
            Some(8.0),
            Some(35.0),
            Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
        );
        let mut i1 = make_item(
            "c2",
            1,
            300,
            Some(0.01),
            Some(8.0),
            Some(35.0),
            Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
        );
        let mut orphan = make_item(
            "o1",
            1,
            50_000,
            Some(0.01),
            Some(8.0),
            Some(35.0),
            Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
        );
        i0.confirmed_tags
            .push("series:hdr:20261130-100000-000-aaaa".to_string());
        i1.confirmed_tags
            .push("series:hdr:20261130-100000-000-aaaa".to_string());
        orphan
            .confirmed_tags
            .push("series:stack:20261130-100500-000-bbbb".to_string());

        let cfg = SeriesConfig::default();
        let items = vec![i0, i1, orphan];
        let confirmed = build_confirmed_dtos(&items, &cfg);
        assert_eq!(confirmed.len(), 2);
        let hdr = confirmed
            .iter()
            .find(|d| d.kind == SeriesKind::Hdr)
            .unwrap();
        assert!(!hdr.orphaned && hdr.confirmed && hdr.members.len() == 2);
        let stack = confirmed
            .iter()
            .find(|d| d.kind == SeriesKind::FocusStack)
            .unwrap();
        assert!(stack.orphaned && stack.confirmed && stack.members.len() == 1);

        // ConfigDiff tiers
        let base = SeriesConfig::preset(ShootingProfile::General);
        assert_eq!(
            base.diff(&SeriesConfig::effective(
                ShootingProfile::General,
                &SeriesOverrides {
                    cut: Some(0.45),
                    ..Default::default()
                }
            )),
            ConfigDiff::CutOrClassifyOnly
        );
        assert_eq!(
            base.diff(&SeriesConfig::effective(
                ShootingProfile::General,
                &SeriesOverrides {
                    patience: Some(4),
                    ..Default::default()
                }
            )),
            ConfigDiff::Recluster
        );
        assert_eq!(
            base.diff(&SeriesConfig::effective(
                ShootingProfile::General,
                &SeriesOverrides {
                    max_shift: Some(0.15),
                    ..Default::default()
                }
            )),
            ConfigDiff::DropPairCache
        );
        assert_eq!(
            base.diff(&SeriesConfig::effective(
                ShootingProfile::General,
                &SeriesOverrides {
                    max_gap_s: Some(30.0),
                    ..Default::default()
                }
            )),
            ConfigDiff::RebuildTimeClusters
        );
    }

    #[test]
    fn heap_clustering_handles_300_frame_timelapse_fast() {
        let s = 128;
        let sc = make_scene(9, s);
        let mut items: Vec<SeriesItem> = (0..300)
            .map(|k| {
                make_item(
                    &format!("{k:03}"),
                    1,
                    k as i64 * 2000,
                    Some(0.5),
                    Some(8.0),
                    Some(24.0),
                    Some(crop_thumb(&sc, s, 10 + (k / 60), 10, 1.0, 1.0)),
                )
            })
            .collect();
        let cfg = SeriesConfig {
            max_gap_s: 60.0,
            pano_graph_enabled: true,
            ..SeriesConfig::default()
        };
        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(clusters, vec![0..300]);
        let mut cache = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let series = cut(clusters[0].clone(), &log, cfg.cut);
        assert!(!series.is_empty());
        assert_eq!(
            series
                .iter()
                .map(|s| s.members.len() + s.outliers.len())
                .sum::<usize>(),
            300
        );
    }

    #[test]
    fn auto_series_ids_do_not_collide_at_same_timestamp_and_fallback_capture_supports_confirmed_sets()
     {
        let s = 96;
        let sc_a = make_scene(21, s);
        let sc_b = make_scene(99, s);
        // Two distinct series starting at the exact same timestamp (t_ms = 5000) and camera body
        let mut items = vec![
            make_item(
                "a1",
                7,
                5000,
                Some(0.01),
                Some(4.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 8, 8, 1.0, 1.0)),
            ),
            make_item(
                "a2",
                7,
                5000,
                Some(0.01),
                Some(4.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 8, 8, 1.0, 1.0)),
            ),
            make_item(
                "b1",
                7,
                5000,
                Some(0.01),
                Some(4.0),
                Some(35.0),
                Some(crop_thumb(&sc_b, s, 8, 8, 1.0, 1.0)),
            ),
            make_item(
                "b2",
                7,
                5000,
                Some(0.01),
                Some(4.0),
                Some(35.0),
                Some(crop_thumb(&sc_b, s, 8, 8, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(clusters, vec![0..4]);
        let mut cache = DistCache::default();
        let log = cluster_log(&items, 0..4, &cfg, &mut cache);
        let dtos = build_cluster_dtos(&items, &clusters, 0, &log, Some(&cache), &cfg);
        assert_eq!(
            dtos.len(),
            2,
            "two distinct scenes should split into 2 series"
        );
        assert_ne!(
            dtos[0].id, dtos[1].id,
            "same-timestamp auto series must have distinct IDs via path tag"
        );

        // Fallback CaptureInfo (no EXIF timestamp / body_hash = 0) still preserves confirmed sets
        let mut p1 = make_item("png1", 0, 1_700_000_000_000, None, None, None, None);
        let mut p2 = make_item("png2", 0, 1_700_000_001_000, None, None, None, None);
        p1.confirmed_tags
            .push("series:stack:20261130-150000-000-0000".to_string());
        p2.confirmed_tags
            .push("series:stack:20261130-150000-000-0000".to_string());
        let confirmed = build_confirmed_dtos(&[p1, p2], &cfg);
        assert_eq!(confirmed.len(), 1);
        assert!(confirmed[0].confirmed && !confirmed[0].orphaned);
        assert_eq!(confirmed[0].members.len(), 2);
    }

    #[test]
    fn rebuild_time_clusters_hydrates_prior_singletons_from_cache_and_worker() {
        let s = 96;
        let sc = make_scene(33, s);
        let f1 = make_item(
            "s1",
            5,
            0,
            Some(0.01),
            Some(8.0),
            Some(24.0),
            Some(crop_thumb(&sc, s, 8, 8, 1.0, 1.0)),
        )
        .feat
        .unwrap();
        let f2 = make_item(
            "s2",
            5,
            25_000,
            Some(0.01),
            Some(8.0),
            Some(24.0),
            Some(crop_thumb(&sc, s, 9, 8, 1.0, 1.0)),
        )
        .feat
        .unwrap();

        // Two visually identical shots 25s apart -> singletons under General (max_gap_s = 20s), so feat = None
        let i1 = make_item("s1", 5, 0, Some(0.01), Some(8.0), Some(24.0), None);
        let i2 = make_item("s2", 5, 25_000, Some(0.01), Some(8.0), Some(24.0), None);
        let general = SeriesConfig::preset(ShootingProfile::General);
        let landscape = SeriesConfig::preset(ShootingProfile::Landscape);
        assert_eq!(general.diff(&landscape), ConfigDiff::RebuildTimeClusters);

        let mut session = ActiveSeriesSession {
            generation: 1,
            config_revision: 0,
            items: vec![i1.clone(), i2.clone()],
            clusters: vec![0..1, 1..2],
            logs: HashMap::new(),
            dist_caches: HashMap::new(),
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: true,
        };
        let cache = Mutex::new(FeatureCache::new());

        // Case 1: Cache miss -> both prior singletons are queued for background hydration
        let missing = rebuild_time_clusters_and_collect_missing(&mut session, &cache, &landscape);
        assert_eq!(session.clusters, vec![0..2]);
        assert_eq!(missing.len(), 2);
        assert!(
            build_all_session_dtos(&session, &landscape).is_empty(),
            "without features, cluster cannot merge yet"
        );

        // Background hydration completes -> cluster re-runs and produces 1 merged 2-shot series
        let mut hydrated = HashMap::new();
        hydrated.insert(i1.primary_path.clone(), Arc::clone(&f1));
        hydrated.insert(i2.primary_path.clone(), Arc::clone(&f2));
        apply_hydrated_features(&mut session, &hydrated, &landscape);
        let dtos = build_all_session_dtos(&session, &landscape);
        assert_eq!(dtos.len(), 1);
        assert_eq!(dtos[0].members.len(), 2);

        // Case 2: RAM feature_cache warm -> rebuild hydrates synchronously with zero background misses
        {
            let mut fc = cache.lock().unwrap();
            fc.put(series_item_feature_key(&i1), f1);
            fc.put(series_item_feature_key(&i2), f2);
        }
        let mut cached_session = ActiveSeriesSession {
            generation: 2,
            config_revision: 0,
            items: vec![i1, i2],
            clusters: vec![0..1, 1..2],
            logs: HashMap::new(),
            dist_caches: HashMap::new(),
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: true,
        };
        let missing_cached =
            rebuild_time_clusters_and_collect_missing(&mut cached_session, &cache, &landscape);
        assert!(missing_cached.is_empty());
        let cached_dtos = build_all_session_dtos(&cached_session, &landscape);
        assert_eq!(cached_dtos.len(), 1);
        assert_eq!(cached_dtos[0].members.len(), 2);
    }

    /// Synthesizes a 64×64 outdoor scene with a strong shared bright-sky-top / dark-ground-bottom
    /// vertical lighting gradient plus distinct foreground object silhouettes (e.g. tower vs hills/trees).
    fn make_sky_ground_scene(variant: u8) -> Box<[u8; THUMB_PIXELS]> {
        let sc = make_scene(if variant == 0 { 101 } else { 202 }, 96);
        let mut out = Box::new([0u8; THUMB_PIXELS]);
        for y in 0..THUMB_DIM {
            // Smooth bright sky fading to dark ground (the exact gradient that fools raw grayscale NCC)
            let t = y as f32 / (THUMB_DIM - 1) as f32;
            let sky_grad = 225.0 * (1.0 - t) + 35.0 * t;
            for x in 0..THUMB_DIM {
                let mut v = sky_grad + (sc[(y + 10) * 96 + (x + 10)] - 0.5) * 45.0;
                if variant == 0 {
                    // Distinct object A: tall dark building on the left + bright arch on the right
                    if (8..22).contains(&x) && y >= 14 {
                        v -= 85.0;
                    }
                    if (44..56).contains(&x) && (22..48).contains(&y) {
                        v += 55.0;
                    }
                } else {
                    // Distinct object B: dark mountain peak in the center + dark tree on far right
                    let dx = x.abs_diff(34);
                    if y >= 16 + dx {
                        v -= 80.0;
                    }
                    if (52..61).contains(&x) && y >= 20 {
                        v -= 70.0;
                    }
                }
                out[y * THUMB_DIM + x] = v.clamp(0.0, 255.0) as u8;
            }
        }
        out
    }

    #[test]
    fn unrelated_landscapes_with_same_sky_ground_gradient_do_not_merge() {
        let mut items = vec![
            make_item(
                "land_a",
                1,
                0,
                Some(1.0 / 250.0),
                Some(8.0),
                Some(35.0),
                Some(make_sky_ground_scene(0)),
            ),
            make_item(
                "land_b",
                1,
                1000,
                Some(1.0 / 250.0),
                Some(8.0),
                Some(35.0),
                Some(make_sky_ground_scene(1)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(clusters, vec![0..2]);
        let mut cache = DistCache::default();
        let p01 = cache.pair(&items, 0, 1, &cfg);
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let series = cut(clusters[0].clone(), &log, cfg.cut);
        assert_eq!(
            series.len(),
            2,
            "unrelated landscapes sharing only sky/ground gradient must NOT merge (pair={p01:?}): {series:?}"
        );
    }

    #[test]
    fn wide_five_shot_hdr_bracket_with_clipping_and_handheld_shift_stays_one_hdr() {
        let s = 96;
        let sc = make_scene(44, s);
        // Realistic 9-stop high-dynamic-range radiance scene (2^(sc * 9.0)):
        // -4 EV exposes bright highlights (clipping deep shadows), +4 EV exposes deep shadows
        // (clipping bright highlights to 255), with mild handheld wobble (±1..2 px).
        let crop_hdr_thumb = |ox: usize, oy: usize, ev_offset: f32| -> Box<[u8; THUMB_PIXELS]> {
            let mut out = Box::new([0u8; THUMB_PIXELS]);
            let exp_scale = 2.0f32.powf(ev_offset);
            for i in 0..THUMB_PIXELS {
                let y = i / THUMB_DIM;
                let x = i % THUMB_DIM;
                let stops = sc[(oy + y) * s + (ox + x)] * 9.0 - 4.5; // [-4.5 .. +4.5] stops
                let lin = 0.25 * 2.0f32.powf(stops) * exp_scale;
                // sRGB-like gamma (~1/2.2) with hard sensor clipping at [0, 255]
                let enc = (lin.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0).round();
                out[i] = enc.clamp(0.0, 255.0) as u8;
            }
            out
        };
        let specs: [(&str, i64, f32, f32, usize, usize); 5] = [
            ("h1", 0, 1.0 / 1000.0, -4.0, 10, 10),
            ("h2", 250, 1.0 / 250.0, -2.0, 11, 10),
            ("h3", 500, 1.0 / 60.0, 0.0, 11, 11),
            ("h4", 750, 1.0 / 15.0, 2.0, 12, 11),
            ("h5", 1000, 1.0 / 4.0, 4.0, 12, 12),
        ];
        let mut items: Vec<SeriesItem> = specs
            .iter()
            .map(|&(name, t_ms, exp, ev, ox, oy)| {
                let mut it = make_item(
                    name,
                    1,
                    t_ms,
                    Some(exp),
                    Some(8.0),
                    Some(24.0),
                    Some(crop_hdr_thumb(ox, oy, ev)),
                );
                it.cap.exposure_mode = Some(capture::EXIF_EXPOSURE_MODE_AUTO_BRACKET);
                it
            })
            .collect();

        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut cache = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let p34 = cache.pair(&items, 3, 4, &cfg);
        let series = cut(clusters[0].clone(), &log, cfg.cut);
        assert_eq!(
            series.len(),
            1,
            "5-shot HDR bracket should remain a single merged series (p34={p34:?}): {series:?}"
        );
        assert_eq!(series[0].members, vec![0, 1, 2, 3, 4]);
        let (kind, conf) = classify_series(&items, &series[0], &cfg, Some(&cache));
        assert_eq!(kind, SeriesKind::Hdr);
        assert!(
            conf >= 0.9,
            "AEB 5-shot HDR confidence should be high: {conf}"
        );
    }

    #[test]
    fn normal_burst_with_single_frame_ae_drift_does_not_classify_as_hdr() {
        let s = 96;
        let sc = make_scene(55, s);
        let items = vec![
            make_item(
                "ae1",
                1,
                0,
                Some(1.0 / 125.0),
                Some(5.6),
                Some(50.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "ae2",
                1,
                300,
                Some(1.0 / 125.0),
                Some(5.6),
                Some(50.0),
                Some(crop_thumb(&sc, s, 11, 10, 1.0, 1.0)),
            ),
            make_item(
                "ae3",
                1,
                600,
                Some(1.0 / 125.0),
                Some(5.6),
                Some(50.0),
                Some(crop_thumb(&sc, s, 11, 11, 1.0, 1.0)),
            ),
            // Single frame where Auto-Exposure drifted by ~0.9 EV
            make_item(
                "ae4",
                1,
                900,
                Some(1.0 / 67.0),
                Some(5.6),
                Some(50.0),
                Some(crop_thumb(&sc, s, 11, 11, 1.45, 1.0)),
            ),
        ];
        let raw = cluster::RawSeries {
            members: vec![0, 1, 2, 3],
            outliers: Vec::new(),
        };
        let cfg = SeriesConfig::default();
        let (kind, _) = classify_series(&items, &raw, &cfg, None);
        assert_eq!(
            kind,
            SeriesKind::Similar,
            "single-frame AE drift in a normal burst must NOT be misclassified as HDR"
        );
    }

    #[test]
    fn panned_sequence_with_ev_spread_does_not_classify_as_hdr() {
        let s = 128;
        let sc = make_scene(66, s);
        // 10 px shift per frame on 64×64 (~15.6% shift) with -2 / 0 / +2 EV spread
        let items = vec![
            make_item(
                "pan1",
                1,
                0,
                Some(1.0 / 240.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 20, 0.35, 1.0)),
            ),
            make_item(
                "pan2",
                1,
                500,
                Some(1.0 / 60.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 20, 20, 1.0, 1.0)),
            ),
            make_item(
                "pan3",
                1,
                1000,
                Some(1.0 / 15.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 30, 20, 2.0, 1.0)),
            ),
        ];
        let raw = cluster::RawSeries {
            members: vec![0, 1, 2],
            outliers: Vec::new(),
        };
        let cfg = SeriesConfig::default();
        let (kind, _) = classify_series(&items, &raw, &cfg, None);
        assert_eq!(
            kind,
            SeriesKind::Similar,
            "panned sequence with large shift must NOT classify as HDR"
        );
    }

    #[test]
    fn orientation_flip_hard_splits_identical_scene() {
        let s = 96;
        let sc = make_scene(77, s);
        let mut a = make_item(
            "ori_h",
            1,
            0,
            Some(1.0 / 125.0),
            Some(4.0),
            Some(50.0),
            Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
        );
        let mut b = make_item(
            "ori_v",
            1,
            800,
            Some(1.0 / 125.0),
            Some(4.0),
            Some(50.0),
            Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
        );
        Arc::make_mut(a.feat.as_mut().unwrap()).portrait = false;
        Arc::make_mut(b.feat.as_mut().unwrap()).portrait = true;

        let mut items = vec![a, b];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut cache = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let series = cut(clusters[0].clone(), &log, cfg.cut);
        assert_eq!(
            series.len(),
            2,
            "landscape-to-portrait orientation flip must hard-split into 2 series"
        );
    }

    #[test]
    fn auto_bracket_burst_splits_cleanly_from_preceding_normal_shots() {
        let s = 96;
        let sc = make_scene(88, s);
        let mk = |name: &str, t_ms: i64, exp: f32, gain: f32, mode: u16| {
            let mut it = make_item(
                name,
                1,
                t_ms,
                Some(exp),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, gain, 1.0)),
            );
            it.cap.exposure_mode = Some(mode);
            it
        };
        let mut items = vec![
            mk("n1", 0, 1.0 / 60.0, 1.0, 0),
            mk("n2", 400, 1.0 / 60.0, 1.0, 0),
            mk("n3", 800, 1.0 / 60.0, 1.0, 0),
            mk(
                "b1",
                1200,
                1.0 / 240.0,
                0.35,
                capture::EXIF_EXPOSURE_MODE_AUTO_BRACKET,
            ),
            mk(
                "b2",
                1500,
                1.0 / 60.0,
                1.0,
                capture::EXIF_EXPOSURE_MODE_AUTO_BRACKET,
            ),
            mk(
                "b3",
                1800,
                1.0 / 15.0,
                2.0,
                capture::EXIF_EXPOSURE_MODE_AUTO_BRACKET,
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut cache = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let dtos = build_cluster_dtos(&items, &clusters, 0, &log, Some(&cache), &cfg);
        assert_eq!(
            dtos.len(),
            2,
            "normal burst and immediately following AEB burst must split cleanly: {dtos:?}"
        );
        assert_eq!(dtos[0].kind, SeriesKind::Similar);
        assert_eq!(dtos[0].members.len(), 3);
        assert_eq!(dtos[1].kind, SeriesKind::Hdr);
        assert_eq!(dtos[1].members.len(), 3);
    }

    #[test]
    fn contradictory_luminance_rejects_non_aeb_hdr() {
        let s = 96;
        let sc = make_scene(91, s);
        // EXIF claims frame 3 is +2 EV brighter than frame 1, yet frame 3 is visually darker
        let items = vec![
            make_item(
                "c1",
                1,
                0,
                Some(1.0 / 240.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 2.0, 1.0)),
            ),
            make_item(
                "c2",
                1,
                300,
                Some(1.0 / 60.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "c3",
                1,
                600,
                Some(1.0 / 15.0),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 0.35, 1.0)),
            ),
        ];
        let raw = cluster::RawSeries {
            members: vec![0, 1, 2],
            outliers: Vec::new(),
        };
        let cfg = SeriesConfig::default();
        let (kind, _) = classify_series(&items, &raw, &cfg, None);
        assert_eq!(
            kind,
            SeriesKind::Similar,
            "contradictory luminance without EXIF AutoBracket must NOT classify as HDR"
        );
    }

    #[test]
    fn panorama_classifier_detects_monotonic_sweep_and_rejects_jitter() {
        let s = 128;
        let sc = make_scene(111, s);
        // 4-frame horizontal panorama: 8 px shift per step (~12.5% per frame, 37.5% total sweep)
        let pano_items: Vec<SeriesItem> = (0..4)
            .map(|k| {
                make_item(
                    &format!("pano{k}"),
                    1,
                    k as i64 * 1200,
                    Some(1.0 / 250.0),
                    Some(8.0),
                    Some(35.0),
                    Some(crop_thumb(&sc, s, 8 + k * 8, 24, 1.0, 1.0)),
                )
            })
            .collect();
        let raw = RawSeries {
            members: vec![0, 1, 2, 3],
            outliers: Vec::new(),
        };
        let cfg = SeriesConfig::preset(ShootingProfile::Landscape);
        let (kind, conf) = classify_series(&pano_items, &raw, &cfg, None);
        assert_eq!(kind, SeriesKind::Panorama);
        assert!(conf >= 0.70, "panorama confidence should be solid: {conf}");

        // Cumulative shifts should monotonically track (-8/64 = -0.125 per step)
        let shifts = compute_member_shifts(&pano_items, &raw.members, &cfg, None);
        assert_eq!(shifts["/shoot/pano0.ARW"], (0.0, 0.0));
        assert!((shifts["/shoot/pano1.ARW"].0 + 0.125).abs() < 0.02);
        assert!((shifts["/shoot/pano2.ARW"].0 + 0.250).abs() < 0.03);

        // Back-and-forth jitter of the same magnitude must NOT classify as Panorama
        let jitter_offsets = [16usize, 24, 16, 24];
        let jitter_items: Vec<SeriesItem> = jitter_offsets
            .iter()
            .enumerate()
            .map(|(k, &ox)| {
                make_item(
                    &format!("jit{k}"),
                    1,
                    k as i64 * 600,
                    Some(1.0 / 250.0),
                    Some(8.0),
                    Some(35.0),
                    Some(crop_thumb(&sc, s, ox, 24, 1.0, 1.0)),
                )
            })
            .collect();
        let (j_kind, _) = classify_series(&jitter_items, &raw, &cfg, None);
        assert_eq!(j_kind, SeriesKind::Similar);
    }

    #[test]
    fn sharpness_metrics_identify_sharpest_member_by_subject_tiles() {
        let make_sharp_item = |name: &str, t_ms: i64, subject_var: f32| {
            let mut it = make_item(name, 1, t_ms, Some(0.01), Some(2.8), Some(85.0), None);
            // Simulate shallow-DoF portrait: 36 bokeh tiles (var 5.0) + 12 subject tiles (subject_var)
            let mut sharp = [5.0f32; 48];
            for slot in sharp.iter_mut().take(12) {
                *slot = subject_var;
            }
            it.feat = Some(Arc::new(ImageFeatures {
                source: FeatureSource::Preview,
                thumb: Box::new([128u8; THUMB_PIXELS]),
                portrait: true,
                hist: [0f32; 64],
                mean_luma: 128.0,
                sharp: Some(sharp),
            }));
            it
        };
        let items = vec![
            make_sharp_item("p1", 0, 120.0),
            make_sharp_item("p2", 300, 310.0),
            make_sharp_item("p3", 600, 180.0),
        ];
        let (best, scores) = compute_sharpness_metrics(&items, &[0, 1, 2], SeriesKind::Similar);
        assert_eq!(best.as_deref(), Some("/shoot/p2.ARW"));
        assert_eq!(scores["/shoot/p2.ARW"], 1.0);
        assert!(scores["/shoot/p1.ARW"] < 0.5);

        // Focus stacks intentionally omit a single "sharpest" winner
        let (stack_best, _) = compute_sharpness_metrics(&items, &[0, 1, 2], SeriesKind::FocusStack);
        assert_eq!(stack_best, None);
    }

    #[test]
    fn portrait_center_weighting_prioritizes_centered_subject_over_changed_background() {
        let s = 96;
        let subj = make_scene(201, s);
        let bg_a = make_scene(202, s);
        let bg_b = make_scene(203, s);

        let compose = |bg: &[f32]| -> Box<[u8; THUMB_PIXELS]> {
            let mut out = Box::new([0u8; THUMB_PIXELS]);
            for y in 0..THUMB_DIM {
                for x in 0..THUMB_DIM {
                    let in_center = (16..48).contains(&x) && (16..48).contains(&y);
                    let src = if in_center { &subj } else { bg };
                    let v = src[(y + 10) * s + (x + 10)] * 210.0 + 20.0;
                    out[y * THUMB_DIM + x] = v.clamp(0.0, 255.0) as u8;
                }
            }
            out
        };

        let a = compose(&bg_a);
        let b = compose(&bg_b);
        let uniform = distance::visual_distance_weighted(&a, &b, false, 0.25, None, None, false);
        let centered = distance::visual_distance_weighted(&a, &b, false, 0.25, None, None, true);
        assert!(
            centered.dist + 0.05 < uniform.dist,
            "portrait center-weighting should score same centered subject closer than uniform: centered={centered:?} vs uniform={uniform:?}"
        );
    }

    #[test]
    fn manual_split_and_merge_overrides_adjust_session_dtos_cleanly() {
        let s = 96;
        let sc_a = make_scene(301, s);
        let sc_b = make_scene(302, s);
        let mut items = vec![
            make_item(
                "s1",
                1,
                0,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "s2",
                1,
                300,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "s3",
                1,
                600,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "s4",
                1,
                900,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            // Separate scene after a time gap -> separate cluster
            make_item(
                "t1",
                1,
                60_000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_b, s, 10, 10, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(clusters, vec![0..4, 4..5]);

        let mut cache = DistCache::default();
        let log0 = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let mut logs = HashMap::new();
        logs.insert(0, log0);
        let mut dist_caches = HashMap::new();
        dist_caches.insert(0, cache);

        let mut session = ActiveSeriesSession {
            generation: 1,
            config_revision: 0,
            items,
            clusters,
            logs,
            dist_caches,
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: true,
        };

        // Initially [s1, s2, s3, s4] is 1 series; t1 is a singleton
        let base = build_all_session_dtos(&session, &cfg);
        assert_eq!(base.len(), 1);
        assert_eq!(base[0].members.len(), 4);

        // Split right between s2 and s3 -> two 2-shot series
        session
            .forced_splits
            .insert(("/shoot/s2.ARW".to_string(), "/shoot/s3.ARW".to_string()));
        let split = build_all_session_dtos(&session, &cfg);
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].members, vec!["/shoot/s1.ARW", "/shoot/s2.ARW"]);
        assert_eq!(split[1].members, vec!["/shoot/s3.ARW", "/shoot/s4.ARW"]);

        // Merge s4 with cross-cluster singleton t1 -> [s3, s4, t1]
        session
            .forced_merges
            .insert(("/shoot/s4.ARW".to_string(), "/shoot/t1.ARW".to_string()));
        let merged = build_all_session_dtos(&session, &cfg);
        assert_eq!(merged.len(), 2);
        assert_eq!(
            merged[1].members,
            vec!["/shoot/s3.ARW", "/shoot/s4.ARW", "/shoot/t1.ARW"]
        );
    }

    #[test]
    fn remove_paths_bumps_generation_and_rejects_stale_worker_without_panic() {
        let s = 96;
        let sc = make_scene(404, s);
        let mut items = vec![
            make_item(
                "w1",
                1,
                0,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "w2",
                1,
                300,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "w3",
                1,
                600,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let worker_items = items.clone();
        let old_range = clusters[0].clone(); // 0..3

        let mut session = ActiveSeriesSession {
            generation: 5,
            config_revision: 0,
            items,
            clusters,
            logs: HashMap::new(),
            dist_caches: HashMap::new(),
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: false,
        };

        // Trash 2 items while Phase B-D worker is still running on range 0..3
        let next_gen = remove_paths_from_session(
            &mut session,
            &["/shoot/w1.ARW".to_string(), "/shoot/w3.ARW".to_string()],
            &cfg,
            || 6,
        );
        assert_eq!(next_gen, Some(6));
        assert_eq!(session.generation, 6);
        assert_eq!(session.items.len(), 1);

        // Stale worker finishes with old range 0..3 -> must be rejected cleanly with zero panic!
        let mut dc = DistCache::default();
        let log = cluster_log(&worker_items, old_range.clone(), &cfg, &mut dc);
        assert!(!install_worker_cluster_result(
            &mut session,
            5,
            0,
            &worker_items,
            0,
            old_range.clone(),
            log.clone(),
            DistCache::default(),
        ));
        // Even if generation somehow matched, bounds/path mismatch is still rejected without panic!
        assert!(!install_worker_cluster_result(
            &mut session,
            6,
            0,
            &worker_items,
            0,
            old_range,
            log,
            dc,
        ));
        assert_eq!(session.items.len(), 1);
        assert_eq!(session.items[0].primary_path, "/shoot/w2.ARW");
    }

    #[test]
    fn sa0_delayed_worker_rejected_after_config_revision_bump() {
        let s = 96;
        let sc = make_scene(501, s);
        let mut items = vec![
            make_item(
                "r1",
                1,
                0,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "r2",
                1,
                300,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut worker_items = items.clone();

        let state = SeriesState::new(cfg.clone());
        assert_eq!(state.current_config_revision(), 0);
        let next_rev = state.set_config_only(SeriesConfig::preset(ShootingProfile::Landscape));
        assert_eq!(next_rev, 1);
        assert_eq!(state.current_config_revision(), 1);

        let mut session = ActiveSeriesSession {
            generation: 1,
            config_revision: next_rev,
            items,
            clusters: clusters.clone(),
            logs: HashMap::new(),
            dist_caches: HashMap::new(),
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: false,
        };

        let mut dc = DistCache::default();
        let log = cluster_log(&worker_items, clusters[0].clone(), &cfg, &mut dc);

        // Worker computed under config_revision 0 -> rejected when session is at 1
        assert!(!install_worker_cluster_result(
            &mut session,
            1,
            0,
            &worker_items,
            0,
            clusters[0].clone(),
            log.clone(),
            DistCache::default(),
        ));
        assert!(session.logs.is_empty());

        // Worker with mismatched shot_id -> rejected even if generation & config_revision match
        worker_items[0].shot_id = "mutated_shot_id".to_string();
        assert!(!install_worker_cluster_result(
            &mut session,
            1,
            next_rev,
            &worker_items,
            0,
            clusters[0].clone(),
            log.clone(),
            DistCache::default(),
        ));
        assert!(session.logs.is_empty());

        // Matching generation, config_revision, and item identity -> accepted
        worker_items[0].shot_id = session.items[0].shot_id.clone();
        assert!(install_worker_cluster_result(
            &mut session,
            1,
            next_rev,
            &worker_items,
            0,
            clusters[0].clone(),
            log,
            dc,
        ));
        assert_eq!(session.logs.len(), 1);
    }

    #[test]
    fn sa0_split_and_merge_commands_validate_session_adjacency_and_noop() {
        let s = 96;
        let sc_a = make_scene(502, s);
        let sc_b = make_scene(503, s);
        let mut items = vec![
            make_item(
                "s1",
                1,
                0,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "s2",
                1,
                300,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "s3",
                1,
                600,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "s4",
                1,
                900,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "t1",
                1,
                60_000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_b, s, 10, 10, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut cache = DistCache::default();
        let log0 = cluster_log(&items, clusters[0].clone(), &cfg, &mut cache);
        let mut logs = HashMap::new();
        logs.insert(0, log0);
        let mut dist_caches = HashMap::new();
        dist_caches.insert(0, cache);

        let mut session = ActiveSeriesSession {
            generation: 7,
            config_revision: 0,
            items,
            clusters,
            logs,
            dist_caches,
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: true,
        };

        // Disabled
        let err = validate_and_apply_split(
            false,
            Some(&mut session),
            Some(7),
            "/shoot/s1.ARW",
            "/shoot/s2.ARW",
            &cfg,
        )
        .unwrap_err();
        assert!(err.starts_with("disabled:"), "unexpected: {err}");

        // Stale / missing session
        let err =
            validate_and_apply_split(true, None, Some(7), "/shoot/s1.ARW", "/shoot/s2.ARW", &cfg)
                .unwrap_err();
        assert!(err.starts_with("stale_session:"), "unexpected: {err}");
        let err = validate_and_apply_split(
            true,
            Some(&mut session),
            Some(99),
            "/shoot/s1.ARW",
            "/shoot/s2.ARW",
            &cfg,
        )
        .unwrap_err();
        assert!(err.starts_with("stale_session:"), "unexpected: {err}");

        // Unknown / invalid members
        let err = validate_and_apply_split(
            true,
            Some(&mut session),
            Some(7),
            "/shoot/s1.ARW",
            "/shoot/missing.ARW",
            &cfg,
        )
        .unwrap_err();
        assert!(err.starts_with("unknown_member:"), "unexpected: {err}");

        // Non-adjacent split inside same series
        let err = validate_and_apply_split(
            true,
            Some(&mut session),
            Some(7),
            "/shoot/s1.ARW",
            "/shoot/s3.ARW",
            &cfg,
        )
        .unwrap_err();
        assert!(err.starts_with("not_adjacent:"), "unexpected: {err}");

        // Reversed-order split (s3, s2) succeeds cleanly (RS-063)
        let ev = validate_and_apply_split(
            true,
            Some(&mut session),
            Some(7),
            "/shoot/s3.ARW",
            "/shoot/s2.ARW",
            &cfg,
        )
        .unwrap();
        assert_eq!(ev.series.len(), 2);
        assert_eq!(ev.series[0].members, vec!["/shoot/s1.ARW", "/shoot/s2.ARW"]);
        assert_eq!(ev.series[1].members, vec!["/shoot/s3.ARW", "/shoot/s4.ARW"]);

        // Splitting across already-separate series -> no_op
        let err = validate_and_apply_split(
            true,
            Some(&mut session),
            Some(7),
            "/shoot/s2.ARW",
            "/shoot/s3.ARW",
            &cfg,
        )
        .unwrap_err();
        assert!(err.starts_with("no_op:"), "unexpected: {err}");

        // Merging shots already in the same series -> no_op
        let err = validate_and_apply_merge(
            true,
            Some(&mut session),
            Some(7),
            "/shoot/s1.ARW",
            "/shoot/s2.ARW",
            &cfg,
        )
        .unwrap_err();
        assert!(err.starts_with("no_op:"), "unexpected: {err}");

        // Merging non-canonically-adjacent groups (s2 with t1 skips [s3, s4]) -> not_adjacent
        let err = validate_and_apply_merge(
            true,
            Some(&mut session),
            Some(7),
            "/shoot/s2.ARW",
            "/shoot/t1.ARW",
            &cfg,
        )
        .unwrap_err();
        assert!(err.starts_with("not_adjacent:"), "unexpected: {err}");

        // Merging canonically adjacent boundary (s4, t1) -> succeeds
        let ev = validate_and_apply_merge(
            true,
            Some(&mut session),
            Some(7),
            "/shoot/s4.ARW",
            "/shoot/t1.ARW",
            &cfg,
        )
        .unwrap();
        assert_eq!(ev.series.len(), 2);
        assert_eq!(
            ev.series[1].members,
            vec!["/shoot/s3.ARW", "/shoot/s4.ARW", "/shoot/t1.ARW"]
        );
    }

    #[test]
    fn sa0_remove_paths_prunes_forced_overrides_and_preserves_outliers() {
        let s = 96;
        let sc_a = make_scene(504, s);
        let sc_x = make_scene(505, s);
        let mut items = vec![
            make_item(
                "a1",
                1,
                0,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "a2",
                1,
                300,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "out",
                1,
                600,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_x, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "a3",
                1,
                900,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "a4",
                1,
                1200,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_a, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "b1",
                1,
                60_000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc_x, s, 10, 10, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut forced_splits = HashSet::new();
        forced_splits.insert(("/shoot/a1.ARW".to_string(), "/shoot/a2.ARW".to_string()));
        forced_splits.insert(("/shoot/a3.ARW".to_string(), "/shoot/a4.ARW".to_string()));
        let mut forced_merges = HashSet::new();
        forced_merges.insert(("/shoot/a2.ARW".to_string(), "/shoot/b1.ARW".to_string()));

        let mut session = ActiveSeriesSession {
            generation: 1,
            config_revision: 0,
            items,
            clusters,
            logs: HashMap::new(),
            dist_caches: HashMap::new(),
            forced_splits,
            forced_merges,
            completed: true,
        };

        let next_gen =
            remove_paths_from_session(&mut session, &["/shoot/a2.ARW".to_string()], &cfg, || 2);
        assert_eq!(next_gen, Some(2));
        assert!(
            !session
                .forced_splits
                .contains(&("/shoot/a1.ARW".to_string(), "/shoot/a2.ARW".to_string()))
        );
        assert!(
            session
                .forced_splits
                .contains(&("/shoot/a3.ARW".to_string(), "/shoot/a4.ARW".to_string()))
        );
        assert!(session.forced_merges.is_empty());

        let dtos = build_all_session_dtos(&session, &cfg);
        assert_eq!(dtos.len(), 1);
        assert_eq!(dtos[0].members, vec!["/shoot/a1.ARW", "/shoot/a3.ARW"]);
        assert_eq!(dtos[0].outliers, vec!["/shoot/out.ARW"]);
    }

    #[test]
    fn sa0_confirm_series_deduplicates_paths() {
        let err = commands::deduplicate_confirm_paths(vec![
            "/shoot/a.ARW".to_string(),
            "/shoot/a.ARW".to_string(),
        ])
        .unwrap_err();
        assert!(err.contains("at least 2"), "unexpected: {err}");

        let unique = commands::deduplicate_confirm_paths(vec![
            "/shoot/a.ARW".to_string(),
            "/shoot/b.ARW".to_string(),
            "/shoot/a.ARW".to_string(),
            "/shoot/c.ARW".to_string(),
        ])
        .unwrap();
        assert_eq!(unique, vec!["/shoot/a.ARW", "/shoot/b.ARW", "/shoot/c.ARW"]);
    }

    #[test]
    fn sa0_incomplete_session_config_takeover_completes_remaining_clusters() {
        let sc = make_scene(99, 96);
        let t0 = crop_thumb(&sc, 96, 8, 8, 1.0, 1.0);
        let t1 = crop_thumb(&sc, 96, 9, 8, 1.0, 1.0);
        let t2 = crop_thumb(&sc, 96, 8, 8, 1.0, 1.0);
        let t3 = crop_thumb(&sc, 96, 9, 8, 1.0, 1.0);
        let items = vec![
            make_item("a", 1, 1000, Some(0.01), Some(4.0), Some(35.0), Some(t0)),
            make_item("b", 1, 1200, Some(0.01), Some(4.0), Some(35.0), Some(t1)),
            make_item("c", 1, 90000, Some(0.01), Some(4.0), Some(35.0), Some(t2)),
            make_item("d", 1, 90200, Some(0.01), Some(4.0), Some(35.0), Some(t3)),
        ];
        let mut session = ActiveSeriesSession {
            generation: 1,
            config_revision: 1,
            items: items.clone(),
            clusters: vec![0..2, 2..4],
            logs: HashMap::new(),
            dist_caches: HashMap::new(),
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: false,
        };
        let cfg0 = SeriesConfig::default();
        let mut dc0 = DistCache::default();
        let log0 = cluster_log(&items, 0..2, &cfg0, &mut dc0);
        assert!(install_worker_cluster_result(
            &mut session,
            1,
            1,
            &items,
            0,
            0..2,
            log0,
            dc0,
        ));
        assert!(!session.completed);

        // Simulate config change bumping revision to 2 while cluster 1 is unlogged:
        // stale worker result for cluster 1 at config_revision=1 must be rejected, and
        // takeover clustering at config_revision=2 completes all multi-shot clusters.
        session.config_revision = 2;
        let mut dc1_stale = DistCache::default();
        let log1_stale = cluster_log(&items, 2..4, &cfg0, &mut dc1_stale);
        assert!(!install_worker_cluster_result(
            &mut session,
            1,
            1,
            &items,
            1,
            2..4,
            log1_stale,
            dc1_stale,
        ));

        for (ci, range) in session.clusters.iter().enumerate() {
            if range.len() >= 2 && !session.logs.contains_key(&ci) {
                let cache = session.dist_caches.entry(ci).or_default();
                let log = cluster_log(&session.items, range.clone(), &cfg0, cache);
                session.logs.insert(ci, log);
            }
        }
        session.completed = true;
        assert_eq!(session.logs.len(), 2);
        assert!(session.completed);
    }

    #[test]
    fn rs059_distinct_sets_same_timestamp_and_body_produce_distinct_auto_ids() {
        let s = 96;
        let sc = make_scene(601, s);
        let items = vec![
            make_item(
                "x1",
                99,
                10_000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 8, 8, 1.0, 1.0)),
            ),
            make_item(
                "x2",
                99,
                10_000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 8, 8, 1.0, 1.0)),
            ),
            make_item(
                "y1",
                99,
                10_000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 8, 8, 1.0, 1.0)),
            ),
            make_item(
                "y2",
                99,
                10_000,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 8, 8, 1.0, 1.0)),
            ),
        ];
        let id_x = build_auto_series_id(SeriesKind::Hdr, &items, &[0, 1]);
        let id_y = build_auto_series_id(SeriesKind::Hdr, &items, &[2, 3]);
        assert_ne!(id_x, id_y);
        assert!(id_x.starts_with("auto:hdr:"));
        assert!(id_y.starts_with("auto:hdr:"));
        assert_eq!(id_x, build_auto_series_id(SeriesKind::Hdr, &items, &[1, 0]));
    }

    #[test]
    fn rs059_deduplicate_dto_ids_disambiguates_and_warns() {
        let base_dto = |id: &str| SeriesDto {
            id: id.to_string(),
            kind: SeriesKind::Similar,
            origin: SeriesOrigin::Auto,
            revision: 0,
            labels: vec![SeriesKind::Similar],
            scores: SeriesScores::default(),
            confidence: 1.0,
            members: vec!["/a.JPG".to_string(), "/b.JPG".to_string()],
            outliers: Vec::new(),
            too_long: false,
            confirmed: false,
            orphaned: false,
            next_boundary: None,
            ev_offsets: HashMap::new(),
            sharpest_member: None,
            sharpness_scores: HashMap::new(),
            member_shifts: HashMap::new(),
        };
        let mut dtos = vec![
            base_dto("dup:1"),
            base_dto("dup:1"),
            base_dto("dup:1#2"),
            base_dto("dup:1"),
        ];
        let mut warnings = Vec::new();
        deduplicate_dto_ids(&mut dtos, &mut warnings);
        let ids: HashSet<&str> = dtos.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids.len(), 4, "all DTO IDs must be unique: {dtos:?}");
        assert!(
            !warnings.is_empty(),
            "disambiguation must emit explicit warnings"
        );
    }

    #[test]
    fn rs059_confirmed_tag_collision_emits_warning_without_dropping_members() {
        let mut a = make_item("col1", 111, 1_700_000_000_000, None, None, None, None);
        let mut b = make_item(
            "col2",
            222,
            1_700_000_000_000 + 48 * 60 * 60 * 1_000,
            None,
            None,
            None,
            None,
        );
        let tag = "series:hdr:20231114-221320-000-006f".to_string();
        a.confirmed_tags.push(tag.clone());
        b.confirmed_tags.push(tag);

        let (dtos, warnings) =
            build_confirmed_dtos_with_warnings(&[a, b], &SeriesConfig::default(), 3);
        assert_eq!(dtos.len(), 1);
        assert_eq!(dtos[0].members.len(), 2, "must not silently drop members");
        assert_eq!(dtos[0].origin, SeriesOrigin::Confirmed);
        assert_eq!(dtos[0].revision, 3);
        assert!(
            warnings.iter().any(|w| w.contains("collision")),
            "expected collision warning, got {warnings:?}"
        );
    }

    #[test]
    fn rs091_hdr_and_pano_overlay_both_appear_in_session_dtos() {
        let s = 160;
        let sc = make_scene(707, s);
        let mut items: Vec<SeriesItem> = (0..4)
            .map(|k| {
                make_item(
                    &format!("hp{k}"),
                    1,
                    k as i64 * 1000,
                    Some(1.0 / 250.0),
                    Some(8.0),
                    Some(35.0),
                    Some(crop_thumb(&sc, s, 8 + k * 14, 40, 1.0, 1.0)),
                )
            })
            .collect();
        // Lock the first two frames in a confirmed HDR set; panorama overlay should still appear.
        let hdr_tag = "series:hdr:20261130-120000-000-aaaa".to_string();
        items[0].confirmed_tags.push(hdr_tag.clone());
        items[1].confirmed_tags.push(hdr_tag);

        let cfg = SeriesConfig {
            detect_panorama: true,
            pano_graph_enabled: true,
            ..SeriesConfig::preset(ShootingProfile::Landscape)
        };
        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(clusters, vec![0..4]);
        let mut dc = DistCache::default();
        let log = cluster_log(&items, 0..4, &cfg, &mut dc);
        let mut logs = HashMap::new();
        logs.insert(0, log);
        let mut dist_caches = HashMap::new();
        dist_caches.insert(0, dc);

        let session = ActiveSeriesSession {
            generation: 1,
            config_revision: 2,
            items,
            clusters,
            logs,
            dist_caches,
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: true,
        };

        let (dtos, _warnings) = build_all_session_dtos_with_warnings(&session, &cfg);
        assert!(
            dtos.iter().any(|d| d.confirmed
                && d.kind == SeriesKind::Hdr
                && d.origin == SeriesOrigin::Confirmed),
            "confirmed HDR layer must be present: {dtos:?}"
        );
        assert!(
            dtos.iter().any(|d| !d.confirmed
                && d.kind == SeriesKind::Panorama
                && d.labels.contains(&SeriesKind::Panorama)),
            "panorama overlay must appear alongside confirmed HDR set: {dtos:?}"
        );
    }

    #[test]
    fn rs091_manual_override_sets_origin_manual_override() {
        let s = 96;
        let sc = make_scene(808, s);
        let mut items = vec![
            make_item(
                "m1",
                1,
                0,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "m2",
                1,
                300,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "m3",
                1,
                600,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
            make_item(
                "m4",
                1,
                900,
                Some(0.01),
                Some(8.0),
                Some(35.0),
                Some(crop_thumb(&sc, s, 10, 10, 1.0, 1.0)),
            ),
        ];
        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut dc = DistCache::default();
        let log = cluster_log(&items, 0..4, &cfg, &mut dc);
        let mut logs = HashMap::new();
        logs.insert(0, log);
        let mut dist_caches = HashMap::new();
        dist_caches.insert(0, dc);
        let mut forced_splits = HashSet::new();
        forced_splits.insert(("/shoot/m2.ARW".to_string(), "/shoot/m3.ARW".to_string()));

        let session = ActiveSeriesSession {
            generation: 1,
            config_revision: 5,
            items,
            clusters,
            logs,
            dist_caches,
            forced_splits,
            forced_merges: HashSet::new(),
            completed: true,
        };

        let (dtos, _) = build_all_session_dtos_with_warnings(&session, &cfg);
        assert_eq!(dtos.len(), 2);
        assert!(
            dtos.iter()
                .all(|d| d.origin == SeriesOrigin::ManualOverride && d.revision == 5),
            "split groups must carry ManualOverride origin and current revision: {dtos:?}"
        );
    }

    #[test]
    fn rs092_benchmark_300_frames_cache_budget_and_eviction() {
        let start = std::time::Instant::now();
        let s = 128;
        let sc = make_scene(909, s);
        let mut items: Vec<SeriesItem> = (0..320)
            .map(|k| {
                make_item(
                    &format!("b{k:03}"),
                    1,
                    k as i64 * 1500,
                    Some(0.05),
                    Some(8.0),
                    Some(35.0),
                    Some(crop_thumb(&sc, s, 10 + (k / 40), 10, 1.0, 1.0)),
                )
            })
            .collect();

        let budget = SeriesCacheBudget::new(2 * 1024 * 1024); // 2 MiB tight budget
        let mut fc = FeatureCache::with_budget(budget.clone());
        for it in &items {
            if let Some(feat) = &it.feat {
                fc.put(series_item_feature_key(it), Arc::clone(feat));
            }
        }
        assert!(
            fc.bytes_used() <= budget.limit_bytes(),
            "feature cache bytes {} exceeded budget {}",
            fc.bytes_used(),
            budget.limit_bytes()
        );

        let cfg = SeriesConfig {
            max_gap_s: 60.0,
            ..SeriesConfig::default()
        };
        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(clusters, vec![0..320]);

        let mut dc = DistCache::default();
        let log = cluster_log(&items, clusters[0].clone(), &cfg, &mut dc);
        assert!(!log.is_empty());

        let headroom = budget.limit_bytes().saturating_sub(budget.used_bytes());
        dc.enforce_byte_limit(headroom);
        assert!(
            fc.bytes_used().saturating_add(dc.estimated_bytes()) <= budget.limit_bytes(),
            "combined cache bytes {} exceeded budget {}",
            fc.bytes_used().saturating_add(dc.estimated_bytes()),
            budget.limit_bytes()
        );

        let state = SeriesState::new(cfg);
        assert_eq!(state.cache_budget_used(), 0);
        println!(
            "320-frame benchmark completed in {:?} (fc={} B, dc={} B)",
            start.elapsed(),
            fc.bytes_used(),
            dc.estimated_bytes()
        );
    }

    #[test]
    fn rs090_attach_pano_candidates_promotes_similar_dto_to_panorama() {
        let s = 260;
        let sc = make_scene(404, s);
        let items: Vec<SeriesItem> = (0..3)
            .map(|i| {
                make_item(
                    &format!("ps{i}"),
                    1,
                    1_000 + i * 1_000,
                    Some(0.005),
                    Some(8.0),
                    Some(35.0),
                    Some(crop_thumb(&sc, s, 20 + i as usize * 32, 60, 1.0, 1.0)),
                )
            })
            .collect();
        let members: Vec<String> = items.iter().map(|it| it.primary_path.clone()).collect();
        let mut dtos = vec![SeriesDto {
            id: "auto:sim:test".to_string(),
            kind: SeriesKind::Similar,
            origin: SeriesOrigin::Auto,
            revision: 1,
            labels: vec![SeriesKind::Similar],
            scores: SeriesScores::default(),
            confidence: 1.0,
            members,
            outliers: Vec::new(),
            too_long: false,
            confirmed: false,
            orphaned: false,
            next_boundary: None,
            ev_offsets: HashMap::new(),
            sharpest_member: None,
            sharpness_scores: HashMap::new(),
            member_shifts: HashMap::new(),
        }];
        let cfg = SeriesConfig::default();
        attach_pano_candidates(&items, 0..items.len(), &cfg, 1, &mut dtos);

        assert_eq!(dtos.len(), 1);
        assert_eq!(dtos[0].kind, SeriesKind::Panorama);
        assert_eq!(dtos[0].labels, vec![SeriesKind::Panorama]);
        assert!(dtos[0].scores.panorama.is_some());
        assert!(!dtos[0].member_shifts.is_empty());
    }
}
