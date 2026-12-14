use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, State};

use crate::AppState;
use crate::preview::PreviewCache;
use crate::scanner::{SortBy, ViewMode};
use crate::settings::{AppSettings, save_settings};
use crate::source_coord::SourceCoord;

use super::browse::{
    ImmichSourceFilter, OpenImmichResponse, build_immich_shots, fetch_listing,
    spawn_metadata_loader,
};
use super::client::{
    AlbumBulkResult, ImmichAlbum, ImmichClient, ImmichConnectionInfo, ImmichTimelineBucket,
    is_valid_uuid,
};
use super::config::{
    ImmichConfigStatus, clear_api_key, config_status, load_api_key, mask_api_key,
    normalize_server_url, save_api_key,
};
use super::{ImmichState, immich_path, parse_immich_path};

#[derive(serde::Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SaveImmichConfigResponse {
    pub status: ImmichConfigStatus,
    pub session_reset: bool,
}

#[derive(serde::Serialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImmichAlbumActionResult {
    pub succeeded_paths: Vec<String>,
    pub failed_paths: Vec<String>,
    pub succeeded_count: usize,
    pub failed_count: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedAlbumTargets {
    asset_ids: Vec<String>,
    path_targets: Vec<(String, Vec<String>)>,
}

fn config_status_from_key(
    server_url: Option<&str>,
    allow_invalid_certs: bool,
    key: Option<String>,
) -> ImmichConfigStatus {
    let url = server_url.unwrap_or_default().trim().to_string();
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

/// Pair- and stack-aware album asset ID resolver (RS-039):
/// - Every requested path must parse as a valid Immich path in the active listing.
/// - For `source` entries without a `companion_std` (single RAW, single JPG, or RAW+RAW stack),
///   includes `id`, `listed_asset_id`, and all active `stack_member_ids`.
/// - For `source` entries WITH `companion_std`:
///   - When `comp.path` is ALSO requested (SmartPair pair action), `source` resolves to `id` +
///     any non-companion active stack members and `comp.path` resolves to `comp` ID, so the
///     deduplicated `asset_ids` sent to Immich covers `id`, `comp` ID, `listed_asset_id`, and
///     all active `stack_member_ids` while keeping per-path failure attribution accurate.
///   - When `comp.path` is NOT requested (`AllSeparate` / `RawOnly`), `comp` ID is excluded
///     even if it is `listed_asset_id` so the unrequested JPG stays untouched.
/// - For `companion_std` paths (`AllSeparate` / `JpgOnly`), includes only its own ID.
fn resolve_album_asset_ids(
    immich: &ImmichState,
    paths: &[String],
) -> Result<ResolvedAlbumTargets, String> {
    let mut seen_paths: HashSet<&str> = HashSet::with_capacity(paths.len());
    let mut asset_ids: Vec<String> = Vec::with_capacity(paths.len() * 2);
    let mut seen_global: HashSet<String> = HashSet::with_capacity(paths.len() * 2);
    let mut path_targets: Vec<(String, Vec<String>)> = Vec::with_capacity(paths.len());

    let mut push_id = |target_ids: &mut Vec<String>, id: &str| {
        if !target_ids.iter().any(|existing| existing == id) {
            target_ids.push(id.to_string());
        }
        if seen_global.insert(id.to_string()) {
            asset_ids.push(id.to_string());
        }
    };

    for p in paths {
        let id = parse_immich_path(p).ok_or_else(|| format!("Invalid Immich asset path: {p}"))?;
        if !immich.is_active_listing_asset(id) {
            return Err("Immich asset is outside the active view.".to_string());
        }
        if !seen_paths.insert(p.as_str()) {
            continue;
        }

        let mut target_ids: Vec<String> = Vec::new();
        push_id(&mut target_ids, id);

        // Collect candidate extra IDs without nesting `allowed_assets` lock inside `listing` lock.
        let candidate_extras: Vec<String> = immich.with_listing(|opt| {
            let Some(l) = opt else {
                return Vec::new();
            };
            let Some(entry) = l.entries.iter().find(|e| {
                e.source.path == *p || e.companion_std.as_ref().is_some_and(|c| c.path == *p)
            }) else {
                return Vec::new();
            };

            if entry.source.path == *p {
                let mut extras = Vec::new();
                match &entry.companion_std {
                    None => {
                        extras.push(entry.listed_asset_id.clone());
                        extras.extend(entry.stack_member_ids.iter().cloned());
                    }
                    Some(comp) => {
                        // Exclude `comp_id` from `source`'s target list:
                        // - In `AllSeparate` / `RawOnly`, only `source` is in `paths`, so the
                        //   unrequested companion JPG stays untouched even when it is `listed_asset_id`.
                        // - In `SmartPair`, `comp.path` is also in `paths` and adds `comp_id` on
                        //   its own iteration, keeping `asset_ids` complete while preserving exact
                        //   per-path partial-failure attribution.
                        let comp_id = parse_immich_path(&comp.path);
                        if Some(entry.listed_asset_id.as_str()) != comp_id {
                            extras.push(entry.listed_asset_id.clone());
                        }
                        for mid in &entry.stack_member_ids {
                            if Some(mid.as_str()) != comp_id {
                                extras.push(mid.clone());
                            }
                        }
                    }
                }
                extras
            } else {
                Vec::new()
            }
        });

        for extra in candidate_extras {
            if immich.is_active_listing_asset(&extra) {
                push_id(&mut target_ids, &extra);
            }
        }
        path_targets.push((p.clone(), target_ids));
    }

    Ok(ResolvedAlbumTargets {
        asset_ids,
        path_targets,
    })
}

/// Evaluates Immich's per-ID `BulkIdResponseDto` outcome against requested paths (RS-040).
fn build_album_action_result(
    resolved: &ResolvedAlbumTargets,
    bulk: &AlbumBulkResult,
) -> (ImmichAlbumActionResult, HashSet<String>) {
    let succeeded_set: HashSet<String> = bulk.succeeded_ids.iter().cloned().collect();
    let failed_map: HashMap<&str, &str> = bulk
        .failed
        .iter()
        .map(|(id, reason)| (id.as_str(), reason.as_str()))
        .collect();

    let mut succeeded_paths = Vec::new();
    let mut failed_paths = Vec::new();
    let mut errors = Vec::new();

    for (path, target_ids) in &resolved.path_targets {
        let mut reasons: Vec<String> = Vec::new();
        for id in target_ids {
            if !succeeded_set.contains(id) {
                let reason = failed_map
                    .get(id.as_str())
                    .copied()
                    .unwrap_or("unconfirmed by server")
                    .to_string();
                if !reasons.contains(&reason) {
                    reasons.push(reason);
                }
            }
        }
        if reasons.is_empty() {
            succeeded_paths.push(path.clone());
        } else {
            failed_paths.push(path.clone());
            errors.push(format!("{path}: {}", reasons.join(", ")));
        }
    }

    let result = ImmichAlbumActionResult {
        succeeded_count: succeeded_paths.len(),
        failed_count: failed_paths.len(),
        succeeded_paths,
        failed_paths,
        errors,
    };
    (result, succeeded_set)
}

/// Prunes ONLY confirmed-removed asset IDs from the active Immich album listing (RS-039, RS-040).
/// Returns `true` if `album_id` matched the currently open album listing.
fn prune_removed_album_assets(
    immich: &ImmichState,
    album_id: &str,
    removed_set: &HashSet<String>,
) -> bool {
    if removed_set.is_empty() {
        return false;
    }
    let mut is_current_album = false;
    immich.with_listing_mut(|opt| {
        if let Some(l) = opt
            && l.album_id.as_deref() == Some(album_id)
        {
            is_current_album = true;
            for id in removed_set {
                l.assets_by_id.remove(id);
                l.sidecars.remove(&immich_path(id));
            }
            l.entries.retain_mut(|e| {
                let source_id = parse_immich_path(&e.source.path).map(str::to_string);
                let source_removed = source_id
                    .as_deref()
                    .is_some_and(|sid| removed_set.contains(sid));
                if source_removed {
                    if let Some(comp) = e.companion_std.take()
                        && let Some(cid) = parse_immich_path(&comp.path).map(str::to_string)
                        && !removed_set.contains(&cid)
                    {
                        // Source was removed, but companion JPG failed removal — keep the
                        // unconfirmed companion JPG in the local listing as a standalone entry.
                        e.source = comp;
                        e.stack_member_ids.retain(|mid| !removed_set.contains(mid));
                        if removed_set.contains(&e.listed_asset_id) {
                            e.listed_asset_id = cid;
                        }
                        return true;
                    }
                    return false;
                }

                if let Some(comp) = &e.companion_std
                    && parse_immich_path(&comp.path).is_some_and(|cid| removed_set.contains(cid))
                {
                    e.companion_std = None;
                }
                e.stack_member_ids.retain(|mid| !removed_set.contains(mid));
                if removed_set.contains(&e.listed_asset_id)
                    && let Some(sid) = source_id
                {
                    e.listed_asset_id = sid;
                }
                true
            });
        }
    });
    if is_current_album {
        immich.prune_allowed_assets(removed_set);
    }
    is_current_album
}

/// Transactionally updates Immich URL, cert flag, and API key under `immich.config_lock()`
/// so disk persistence failures roll back the API key and leave in-memory settings and active
/// Immich sessions completely untouched (RS-049).
#[allow(clippy::too_many_arguments)]
async fn save_immich_config_transactional<FLoad, FSaveKey, FClearKey, FPersist, FOnReset>(
    immich: &ImmichState,
    settings_lock: &Mutex<AppSettings>,
    preview_cache: &PreviewCache,
    source_coord: &SourceCoord,
    server_url: &str,
    api_key: Option<&str>,
    allow_invalid_certs: bool,
    load_key: FLoad,
    save_key: FSaveKey,
    clear_key: FClearKey,
    persist_settings: FPersist,
    on_session_reset: FOnReset,
) -> Result<SaveImmichConfigResponse, String>
where
    FLoad: Fn() -> Option<String>,
    FSaveKey: Fn(&str) -> Result<(), String>,
    FClearKey: Fn() -> Result<(), String>,
    FPersist: FnOnce(&AppSettings) -> Result<(), String>,
    FOnReset: FnOnce(),
{
    let _config_guard = immich.config_lock().lock().await;

    // 1. Normalize server URL first (before touching disk or memory).
    let trimmed_url = server_url.trim();
    let normalized_url = if trimmed_url.is_empty() {
        None
    } else {
        Some(normalize_server_url(trimmed_url)?)
    };

    // 2. Capture previous key and check if key will change.
    let prev_key = load_key();
    let new_key = api_key.map(str::trim).filter(|k| !k.is_empty());
    let key_changed = new_key.is_some_and(|key| prev_key.as_deref() != Some(key));

    // 3. Write new API key if changed.
    if key_changed && let Some(key) = new_key {
        save_key(key)?;
    }

    // 4. Build candidate settings WITHOUT mutating memory yet, persist while holding settings_lock,
    //    and roll back the API key if persisting settings fails.
    let commit_result: Result<bool, String> = (|| {
        let mut guard = settings_lock
            .lock()
            .map_err(|_| "Settings lock poisoned.".to_string())?;
        let config_changed = key_changed
            || guard.immich_url != normalized_url
            || guard.immich_allow_invalid_certs != allow_invalid_certs;
        let mut candidate_settings = guard.clone();
        candidate_settings.immich_url = normalized_url.clone();
        candidate_settings.immich_allow_invalid_certs = allow_invalid_certs;

        persist_settings(&candidate_settings)?;
        *guard = candidate_settings;
        Ok(config_changed)
    })();

    let config_changed = match commit_result {
        Ok(changed) => changed,
        Err(err) => {
            if key_changed {
                let rollback_res = if let Some(old) = prev_key.as_deref() {
                    save_key(old)
                } else {
                    clear_key()
                };
                if let Err(rollback_err) = rollback_res {
                    return Err(format!(
                        "{err} (Additionally failed to roll back Immich API key: {rollback_err})"
                    ));
                }
            }
            return Err(err);
        }
    };

    // 5. Only after both disk writes succeed, invalidate active Immich session, cache, and listing
    //    when Immich config actually changed. Re-check inside `state_commit_lock` so we NEVER
    //    invalidate a local folder opened concurrently (RS-002, RS-046, RS-049).
    if config_changed {
        immich.invalidate_session_and_cache(preview_cache).await;
        let _commit_guard = source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if source_coord.is_committed_asset() || immich.with_listing(|opt| opt.is_some()) {
            source_coord.invalidate();
            on_session_reset();
            immich.clear_active_listing();
        }
    }

    Ok(SaveImmichConfigResponse {
        status: config_status_from_key(normalized_url.as_deref(), allow_invalid_certs, load_key()),
        session_reset: config_changed,
    })
}

#[tauri::command]
pub fn get_immich_status(state: State<'_, AppState>) -> ImmichConfigStatus {
    let (url, allow_invalid) = state
        .settings
        .lock()
        .map(|s| (s.immich_url.clone(), s.immich_allow_invalid_certs))
        .unwrap_or((None, false));
    config_status(url.as_deref(), allow_invalid)
}

#[tauri::command]
pub async fn save_immich_config(
    server_url: String,
    api_key: Option<String>,
    allow_invalid_certs: bool,
    state: State<'_, AppState>,
) -> Result<SaveImmichConfigResponse, String> {
    save_immich_config_transactional(
        &state.immich,
        &state.settings,
        &state.preview_cache,
        &state.source_coord,
        &server_url,
        api_key.as_deref(),
        allow_invalid_certs,
        load_api_key,
        |k| save_api_key(k).map_err(|e| e.to_string()),
        || clear_api_key().map_err(|e| e.to_string()),
        |s| save_settings(s).map_err(|e| e.to_string()),
        || state.series.cancel_active(),
    )
    .await
}

#[tauri::command]
pub async fn clear_immich_api_key(
    state: State<'_, AppState>,
) -> Result<ImmichConfigStatus, String> {
    let _config_guard = state.immich.config_lock().lock().await;
    clear_api_key().map_err(|e| e.to_string())?;
    state
        .immich
        .invalidate_session_and_cache(&state.preview_cache)
        .await;
    {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.source_coord.is_committed_asset() || state.immich.with_listing(|opt| opt.is_some())
        {
            state.source_coord.invalidate();
            state.series.cancel_active();
            state.immich.clear_active_listing();
        }
    }
    let (url, allow_invalid) = state
        .settings
        .lock()
        .map(|s| (s.immich_url.clone(), s.immich_allow_invalid_certs))
        .unwrap_or((None, false));
    Ok(config_status(url.as_deref(), allow_invalid))
}

#[tauri::command]
pub async fn test_immich_connection(
    server_url: String,
    api_key: Option<String>,
    allow_invalid_certs: bool,
) -> Result<ImmichConnectionInfo, String> {
    let resolved_key = api_key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .or_else(load_api_key)
        .ok_or_else(|| "Please enter an Immich API key.".to_string())?;

    let client = ImmichClient::new(&server_url, &resolved_key, allow_invalid_certs)?;
    client.verify_connection().await
}

#[tauri::command]
pub async fn immich_list_albums(state: State<'_, AppState>) -> Result<Vec<ImmichAlbum>, String> {
    let settings = state.settings.lock().map(|g| g.clone()).unwrap_or_default();
    let session_epoch = state.immich.current_session_epoch();
    let session = state.immich.get_or_connect(&settings).await?;
    let mut albums = session.client.albums().await?;
    albums.sort_by(|a, b| {
        a.album_name
            .to_lowercase()
            .cmp(&b.album_name.to_lowercase())
    });
    if state.immich.current_session_epoch() == session_epoch {
        state.immich.register_cover_ids(
            albums
                .iter()
                .filter_map(|a| a.album_thumbnail_asset_id.clone()),
        );
    }
    Ok(albums)
}

#[tauri::command]
pub async fn immich_list_timeline(
    state: State<'_, AppState>,
) -> Result<Vec<ImmichTimelineBucket>, String> {
    let settings = state.settings.lock().map(|g| g.clone()).unwrap_or_default();
    let session = state.immich.get_or_connect(&settings).await?;
    session.client.timeline_buckets().await
}

#[tauri::command]
pub async fn open_immich_source(
    filter: ImmichSourceFilter,
    view_mode: ViewMode,
    sort_by: SortBy,
    clear_cache: Option<bool>,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<OpenImmichResponse, String> {
    let source_key = match &filter {
        ImmichSourceFilter::Album { album_id, .. } => format!("immich:album:{album_id}"),
        ImmichSourceFilter::TimelineMonth { time_bucket, .. } => {
            format!("immich:timeline:{time_bucket}")
        }
        ImmichSourceFilter::NotInAlbum { .. } => "immich:not-in-album".to_string(),
    };
    let open_ticket = state.source_coord.begin_open_asset(&source_key)?;
    let session_epoch = state.immich.current_session_epoch();

    let settings = state.settings.lock().map(|g| g.clone()).unwrap_or_default();
    let session = match state.immich.get_or_connect(&settings).await {
        Ok(s) => s,
        Err(e) => {
            state.source_coord.fail_open(open_ticket, &e);
            return Err(e);
        }
    };
    let listing = match fetch_listing(&session.client, &filter).await {
        Ok(l) => l,
        Err(e) => {
            state.source_coord.fail_open(open_ticket, &e);
            return Err(e);
        }
    };

    let shots = build_immich_shots(&listing, view_mode, sort_by);
    let source_label = listing.source_label.clone();
    let album_id = listing.album_id.clone();

    let mut metadata_targets: Vec<String> = Vec::with_capacity(shots.len() * 2);
    let mut seen_targets = HashSet::with_capacity(shots.len() * 2);
    let mut push_target = |path: &str| {
        if let Some(id) = parse_immich_path(path)
            && seen_targets.insert(id.to_string())
        {
            metadata_targets.push(id.to_string());
        }
    };
    for shot in &shots {
        push_target(&shot.primary_path);
        if let Some(raw) = &shot.raw_file {
            push_target(&raw.path);
        }
        if let Some(jpg) = &shot.jpg_file {
            push_target(&jpg.path);
        }
    }
    for entry in &listing.entries {
        push_target(&entry.source.path);
        if let Some(comp) = &entry.companion_std {
            push_target(&comp.path);
        }
    }
    let total_metadata_targets = metadata_targets.len();

    // Linearize commit + backend state swap under `state_commit_lock` so concurrent opens
    // or session invalidations can never interleave partial state mutations (RS-001, RS-002).
    let (source_generation, generation) = {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if state.immich.current_session_epoch() != session_epoch {
            state
                .source_coord
                .fail_open(open_ticket, "Immich session changed while opening source.");
            return Err("Immich session changed while opening source.".to_string());
        }
        let source_generation = state.source_coord.commit_open(open_ticket)?;

        // Switch cleanly from local folder to Immich source
        state.series.cancel_active();
        state.watcher.stop();
        if let Ok(mut guard) = state.active_root.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = state.last_scan.lock() {
            *guard = None;
        }
        if clear_cache.unwrap_or(true) {
            state.preview_cache.clear();
        }

        let generation = state.immich.next_generation();
        state.immich.set_active_listing(listing);
        (source_generation, generation)
    };

    spawn_metadata_loader(
        app_handle,
        Arc::clone(&state.immich),
        session,
        generation,
        metadata_targets,
    );

    Ok(OpenImmichResponse {
        source_label,
        album_id,
        shots,
        generation,
        source_generation,
        total_metadata_targets,
    })
}

#[tauri::command]
pub async fn immich_create_album(
    name: String,
    state: State<'_, AppState>,
) -> Result<ImmichAlbum, String> {
    let settings = state.settings.lock().map(|g| g.clone()).unwrap_or_default();
    let session = state.immich.get_or_connect(&settings).await?;
    session.client.create_album(&name).await
}

#[tauri::command]
pub async fn immich_add_to_album(
    album_id: String,
    paths: Vec<String>,
    expected_source_generation: Option<u64>,
    state: State<'_, AppState>,
) -> Result<ImmichAlbumActionResult, String> {
    if !is_valid_uuid(&album_id) {
        return Err("Invalid Immich album ID.".to_string());
    }
    let expected_gen = state
        .source_coord
        .verify_generation(expected_source_generation)?;
    let session_epoch = state.immich.current_session_epoch();
    let listing_gen = state.immich.current_generation();
    let session = state
        .immich
        .current_session()
        .await
        .ok_or_else(|| "No active Immich connection.".to_string())?;

    let resolved = {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.source_coord.verify_generation(Some(expected_gen))?;
        if state.immich.current_session_epoch() != session_epoch
            || state.immich.current_generation() != listing_gen
        {
            return Err("Immich view changed before adding assets to album.".to_string());
        }
        resolve_album_asset_ids(&state.immich, &paths)?
    };
    if resolved.asset_ids.is_empty() {
        return Ok(ImmichAlbumActionResult::default());
    }

    let bulk = session
        .client
        .add_to_album(&album_id, &resolved.asset_ids)
        .await?;
    let (result, _) = build_album_action_result(&resolved, &bulk);
    if result.succeeded_paths.is_empty() && !result.errors.is_empty() {
        return Err(result.errors.join("; "));
    }
    Ok(result)
}

#[tauri::command]
pub async fn immich_remove_from_album(
    album_id: String,
    paths: Vec<String>,
    expected_source_generation: Option<u64>,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<ImmichAlbumActionResult, String> {
    if !is_valid_uuid(&album_id) {
        return Err("Invalid Immich album ID.".to_string());
    }
    let expected_gen = state
        .source_coord
        .verify_generation(expected_source_generation)?;
    let session_epoch = state.immich.current_session_epoch();
    let listing_gen = state.immich.current_generation();
    let session = state
        .immich
        .current_session()
        .await
        .ok_or_else(|| "No active Immich connection.".to_string())?;

    let resolved = {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.source_coord.verify_generation(Some(expected_gen))?;
        if state.immich.current_session_epoch() != session_epoch
            || state.immich.current_generation() != listing_gen
        {
            return Err("Immich view changed before removing assets from album.".to_string());
        }
        let matches_active_album = state.immich.with_listing(|opt| {
            opt.is_some_and(|l| l.album_id.as_deref() == Some(album_id.as_str()))
        });
        if !matches_active_album {
            return Err(
                "Active Immich album changed before removing assets from album.".to_string(),
            );
        }
        resolve_album_asset_ids(&state.immich, &paths)?
    };
    if resolved.asset_ids.is_empty() {
        return Ok(ImmichAlbumActionResult::default());
    }

    let bulk = session
        .client
        .remove_from_album(&album_id, &resolved.asset_ids)
        .await?;
    let (result, succeeded_set) = build_album_action_result(&resolved, &bulk);

    // If we removed assets from the currently open album and the active source/listing did not
    // change while awaiting the Immich API, prune ONLY confirmed-removed IDs under
    // `state_commit_lock` (RS-024, RS-039, RS-040).
    if !succeeded_set.is_empty() {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.source_coord.current_generation() == expected_gen
            && state.immich.current_session_epoch() == session_epoch
            && state.immich.current_generation() == listing_gen
        {
            let is_current_album =
                prune_removed_album_assets(&state.immich, &album_id, &succeeded_set);
            if is_current_album && !result.succeeded_paths.is_empty() {
                state
                    .series
                    .remove_paths(&app_handle, &result.succeeded_paths);
            }
        }
    }

    if result.succeeded_paths.is_empty() && !result.errors.is_empty() {
        return Err(result.errors.join("; "));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration::immich::{
        ActiveImmichListing, ImmichAsset, ImmichEntry, ImmichSession,
    };
    use crate::preview::CachedImage;
    use crate::scanner::{MediaFile, MediaKind};

    fn make_media(id: &str, name: &str, ext: &str, kind: MediaKind) -> MediaFile {
        MediaFile {
            path: immich_path(id),
            file_name: name.to_string(),
            stem: name.split('.').next().unwrap_or(name).to_string(),
            ext: ext.to_string(),
            kind,
            size_bytes: 100,
            modified_ms: 1000,
        }
    }

    fn make_asset(id: &str, name: &str) -> ImmichAsset {
        ImmichAsset {
            id: id.to_string(),
            kind: "IMAGE".to_string(),
            original_file_name: name.to_string(),
            original_path: None,
            file_modified_at: None,
            file_created_at: None,
            local_date_time: None,
            created_at: None,
            is_trashed: false,
            owner_id: "me".to_string(),
            visibility: Some("timeline".to_string()),
            exif_info: None,
        }
    }

    #[test]
    fn resolve_album_asset_ids_handles_unstacked_and_stacked_pairs_and_raw_stacks() {
        let state = ImmichState::new();
        let album_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

        // 1. Unstacked RAW+JPG pair
        let u_raw = "11111111-1111-4111-8111-111111111111";
        let u_jpg = "22222222-2222-4222-8222-222222222222";
        // 2. Stacked RAW+JPG pair (JPG is stack primary / listed_asset_id)
        let s_raw = "33333333-3333-4333-8333-333333333333";
        let s_jpg = "44444444-4444-4444-8444-444444444444";
        // 3. Stacked RAW+RAW (companion_std = None)
        let rr_1 = "55555555-5555-4555-8555-555555555555";
        let rr_2 = "66666666-6666-4666-8666-666666666666";

        let mut assets = HashMap::new();
        assets.insert(u_raw.to_string(), make_asset(u_raw, "U1.ARW"));
        assets.insert(u_jpg.to_string(), make_asset(u_jpg, "U1.JPG"));
        assets.insert(s_raw.to_string(), make_asset(s_raw, "S1.ARW"));
        assets.insert(s_jpg.to_string(), make_asset(s_jpg, "S1.JPG"));
        assets.insert(rr_1.to_string(), make_asset(rr_1, "R1.ARW"));
        assets.insert(rr_2.to_string(), make_asset(rr_2, "R1_2.ARW"));

        state.set_active_listing(ActiveImmichListing {
            source_label: "Album".to_string(),
            album_id: Some(album_id.to_string()),
            entries: vec![
                ImmichEntry {
                    source: make_media(u_raw, "U1.ARW", "ARW", MediaKind::Raw),
                    companion_std: Some(make_media(u_jpg, "U1.JPG", "JPG", MediaKind::Standard)),
                    listed_asset_id: u_raw.to_string(),
                    stack_member_ids: Vec::new(),
                    day_bucket: "2026-11-10".to_string(),
                    camera_key: None,
                    original_dir: None,
                },
                ImmichEntry {
                    source: make_media(s_raw, "S1.ARW", "ARW", MediaKind::Raw),
                    companion_std: Some(make_media(s_jpg, "S1.JPG", "JPG", MediaKind::Standard)),
                    listed_asset_id: s_jpg.to_string(),
                    stack_member_ids: vec![s_jpg.to_string(), s_raw.to_string()],
                    day_bucket: "2026-11-10".to_string(),
                    camera_key: None,
                    original_dir: None,
                },
                ImmichEntry {
                    source: make_media(rr_1, "R1.ARW", "ARW", MediaKind::Raw),
                    companion_std: None,
                    listed_asset_id: rr_1.to_string(),
                    stack_member_ids: vec![rr_1.to_string(), rr_2.to_string()],
                    day_bucket: "2026-11-10".to_string(),
                    camera_key: None,
                    original_dir: None,
                },
            ],
            sidecars: HashMap::new(),
            assets_by_id: assets,
            mutated_paths: HashSet::new(),
        });

        // Unstacked RAW+JPG SmartPair -> both IDs
        let res =
            resolve_album_asset_ids(&state, &[immich_path(u_raw), immich_path(u_jpg)]).unwrap();
        assert_eq!(res.asset_ids, vec![u_raw.to_string(), u_jpg.to_string()]);

        // Unstacked RAW+JPG AllSeparate RAW only -> only RAW
        let res = resolve_album_asset_ids(&state, &[immich_path(u_raw)]).unwrap();
        assert_eq!(res.asset_ids, vec![u_raw.to_string()]);

        // Stacked RAW+JPG SmartPair -> both IDs
        let res =
            resolve_album_asset_ids(&state, &[immich_path(s_raw), immich_path(s_jpg)]).unwrap();
        assert_eq!(res.asset_ids, vec![s_raw.to_string(), s_jpg.to_string()]);

        // Stacked RAW+JPG AllSeparate RAW only -> ONLY s_raw (must NOT pull in s_jpg even though s_jpg is listed_asset_id!)
        let res = resolve_album_asset_ids(&state, &[immich_path(s_raw)]).unwrap();
        assert_eq!(res.asset_ids, vec![s_raw.to_string()]);

        // Stacked RAW+JPG AllSeparate JPG only -> ONLY s_jpg (must NOT pull in s_raw!)
        let res = resolve_album_asset_ids(&state, &[immich_path(s_jpg)]).unwrap();
        assert_eq!(res.asset_ids, vec![s_jpg.to_string()]);

        // Stacked RAW+RAW -> includes both stack members
        let res = resolve_album_asset_ids(&state, &[immich_path(rr_1)]).unwrap();
        assert_eq!(res.asset_ids, vec![rr_1.to_string(), rr_2.to_string()]);
    }

    #[test]
    fn prune_removed_album_assets_preserves_raw_on_companion_jpg_only_removal() {
        let state = ImmichState::new();
        let album_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let raw_id = "11111111-1111-4111-8111-111111111111";
        let jpg_id = "22222222-2222-4222-8222-222222222222";

        let mut assets = HashMap::new();
        assets.insert(raw_id.to_string(), make_asset(raw_id, "IMG.ARW"));
        assets.insert(jpg_id.to_string(), make_asset(jpg_id, "IMG.JPG"));

        state.set_active_listing(ActiveImmichListing {
            source_label: "Album".to_string(),
            album_id: Some(album_id.to_string()),
            entries: vec![ImmichEntry {
                source: make_media(raw_id, "IMG.ARW", "ARW", MediaKind::Raw),
                companion_std: Some(make_media(jpg_id, "IMG.JPG", "JPG", MediaKind::Standard)),
                listed_asset_id: jpg_id.to_string(),
                stack_member_ids: vec![jpg_id.to_string(), raw_id.to_string()],
                day_bucket: "2026-11-10".to_string(),
                camera_key: None,
                original_dir: None,
            }],
            sidecars: HashMap::new(),
            assets_by_id: assets,
            mutated_paths: HashSet::new(),
        });

        let removed: HashSet<String> = [jpg_id.to_string()].into_iter().collect();
        assert!(prune_removed_album_assets(&state, album_id, &removed));

        assert!(state.is_active_listing_asset(raw_id));
        assert!(!state.is_active_listing_asset(jpg_id));
        state.with_listing(|opt| {
            let l = opt.unwrap();
            assert_eq!(l.entries.len(), 1);
            let e = &l.entries[0];
            assert_eq!(e.source.path, immich_path(raw_id));
            assert!(e.companion_std.is_none());
            assert_eq!(e.listed_asset_id, raw_id);
            assert_eq!(e.stack_member_ids, vec![raw_id.to_string()]);
            assert!(l.assets_by_id.contains_key(raw_id));
            assert!(!l.assets_by_id.contains_key(jpg_id));
        });
    }

    #[test]
    fn album_bulk_partial_failure_keeps_unconfirmed_assets_in_local_listing() {
        let state = ImmichState::new();
        let album_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let raw_id = "11111111-1111-4111-8111-111111111111";
        let jpg_id = "22222222-2222-4222-8222-222222222222";
        let other_id = "33333333-3333-4333-8333-333333333333";

        let mut assets = HashMap::new();
        assets.insert(raw_id.to_string(), make_asset(raw_id, "P1.ARW"));
        assets.insert(jpg_id.to_string(), make_asset(jpg_id, "P1.JPG"));
        assets.insert(other_id.to_string(), make_asset(other_id, "P2.JPG"));

        state.set_active_listing(ActiveImmichListing {
            source_label: "Album".to_string(),
            album_id: Some(album_id.to_string()),
            entries: vec![
                ImmichEntry {
                    source: make_media(raw_id, "P1.ARW", "ARW", MediaKind::Raw),
                    companion_std: Some(make_media(jpg_id, "P1.JPG", "JPG", MediaKind::Standard)),
                    listed_asset_id: raw_id.to_string(),
                    stack_member_ids: Vec::new(),
                    day_bucket: "2026-11-10".to_string(),
                    camera_key: None,
                    original_dir: None,
                },
                ImmichEntry {
                    source: make_media(other_id, "P2.JPG", "JPG", MediaKind::Standard),
                    companion_std: None,
                    listed_asset_id: other_id.to_string(),
                    stack_member_ids: Vec::new(),
                    day_bucket: "2026-11-10".to_string(),
                    camera_key: None,
                    original_dir: None,
                },
            ],
            sidecars: HashMap::new(),
            assets_by_id: assets,
            mutated_paths: HashSet::new(),
        });

        let paths = vec![
            immich_path(raw_id),
            immich_path(jpg_id),
            immich_path(other_id),
        ];
        let resolved = resolve_album_asset_ids(&state, &paths).unwrap();
        // Simulate HTTP 200 BulkIdResponseDto where raw_id succeeded, while jpg_id (`no_permission`)
        // and other_id (`not_found`) failed.
        let bulk = AlbumBulkResult {
            succeeded_ids: vec![raw_id.to_string()],
            failed: vec![
                (jpg_id.to_string(), "no_permission".to_string()),
                (other_id.to_string(), "not_found".to_string()),
            ],
        };

        let (action_result, succeeded_set) = build_album_action_result(&resolved, &bulk);
        assert_eq!(action_result.succeeded_paths, vec![immich_path(raw_id)]);
        assert_eq!(
            action_result.failed_paths,
            vec![immich_path(jpg_id), immich_path(other_id)]
        );
        assert_eq!(action_result.succeeded_count, 1);
        assert_eq!(action_result.failed_count, 2);
        assert!(action_result.errors[0].contains("no_permission"));
        assert!(action_result.errors[1].contains("not_found"));

        assert!(prune_removed_album_assets(&state, album_id, &succeeded_set));

        // Confirmed raw_id is removed, while failed jpg_id (promoted to standalone entry) and
        // failed other_id remain in local listing and allowed_assets.
        assert!(!state.is_active_listing_asset(raw_id));
        assert!(state.is_active_listing_asset(jpg_id));
        assert!(state.is_active_listing_asset(other_id));
        state.with_listing(|opt| {
            let l = opt.unwrap();
            assert_eq!(l.entries.len(), 2);
            assert_eq!(l.entries[0].source.path, immich_path(jpg_id));
            assert!(l.entries[0].companion_std.is_none());
            assert_eq!(l.entries[0].listed_asset_id, jpg_id);
            assert_eq!(l.entries[1].source.path, immich_path(other_id));
            assert!(!l.assets_by_id.contains_key(raw_id));
            assert!(l.assets_by_id.contains_key(jpg_id));
            assert!(l.assets_by_id.contains_key(other_id));
        });
    }

    #[tokio::test]
    async fn save_immich_config_transactional_rolls_back_api_key_and_preserves_session_on_settings_failure()
     {
        let immich = ImmichState::new();
        let preview_cache = PreviewCache::new();
        let source_coord = SourceCoord::new();

        // Install an active Immich session and a cached preview
        let session = Arc::new(ImmichSession {
            client: ImmichClient::new("https://old.example.com", "old-secret-key", false).unwrap(),
            server_url: "https://old.example.com".to_string(),
            allow_invalid_certs: false,
            user_id: "user-1".to_string(),
        });
        let epoch_before = immich.current_session_epoch();
        immich
            .install_session_if_current(epoch_before, session)
            .await
            .unwrap();
        assert!(immich.current_session().await.is_some());

        let ticket = source_coord.begin_open_asset("immich:album:A").unwrap();
        let gen_before = source_coord.commit_open(ticket).unwrap();
        // Put a cached image to verify cache is NOT cleared on failure
        preview_cache.put_cached(
            crate::preview::ProtocolKind::Preview,
            "immich::keep".to_string(),
            CachedImage {
                bytes: Arc::new(vec![1, 2, 3]),
                mime: "image/jpeg",
                is_original_bytes: true,
            },
        );
        let cache_gen_before = preview_cache.current_generation();

        let settings_lock = Mutex::new(AppSettings {
            immich_url: Some("https://old.example.com".to_string()),
            immich_allow_invalid_certs: false,
            ..AppSettings::default()
        });
        let key_store = Arc::new(Mutex::new(Some("old-secret-key".to_string())));

        immich.set_active_listing(ActiveImmichListing {
            source_label: "Old Album".to_string(),
            album_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string()),
            entries: Vec::new(),
            sidecars: HashMap::new(),
            assets_by_id: HashMap::new(),
            mutated_paths: HashSet::new(),
        });

        let ks_load = Arc::clone(&key_store);
        let ks_save = Arc::clone(&key_store);
        let ks_clear = Arc::clone(&key_store);
        let reset_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reset_flag = Arc::clone(&reset_called);

        let err = save_immich_config_transactional(
            &immich,
            &settings_lock,
            &preview_cache,
            &source_coord,
            "https://new.example.com/api/",
            Some("new-secret-key"),
            true,
            move || ks_load.lock().unwrap().clone(),
            move |k| {
                *ks_save.lock().unwrap() = Some(k.to_string());
                Ok(())
            },
            move || {
                *ks_clear.lock().unwrap() = None;
                Ok(())
            },
            |_candidate| Err("disk full".to_string()),
            move || {
                reset_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .unwrap_err();

        assert_eq!(err, "disk full");
        // API key must be rolled back to the previous secret
        assert_eq!(key_store.lock().unwrap().as_deref(), Some("old-secret-key"));
        // In-memory settings must remain untouched
        {
            let g = settings_lock.lock().unwrap();
            assert_eq!(g.immich_url.as_deref(), Some("https://old.example.com"));
            assert!(!g.immich_allow_invalid_certs);
        }
        // Active Immich session/listing/cache/source_coord must remain untouched
        assert!(immich.current_session().await.is_some());
        assert_eq!(immich.current_session_epoch(), epoch_before);
        assert!(immich.with_listing(|opt| opt.is_some()));
        assert_eq!(
            source_coord.verify_generation(Some(gen_before)).unwrap(),
            gen_before
        );
        assert_eq!(preview_cache.current_generation(), cache_gen_before);
        assert!(
            preview_cache
                .try_get_cached(crate::preview::ProtocolKind::Preview, "immich::keep")
                .is_some()
        );
        assert!(!reset_called.load(std::sync::atomic::Ordering::SeqCst));

        // Also test rollback when NO previous key existed (must clear newly written key on failure)
        *key_store.lock().unwrap() = None;
        let ks_load2 = Arc::clone(&key_store);
        let ks_save2 = Arc::clone(&key_store);
        let ks_clear2 = Arc::clone(&key_store);
        let err2 = save_immich_config_transactional(
            &immich,
            &settings_lock,
            &preview_cache,
            &source_coord,
            "https://new.example.com",
            Some("brand-new-key"),
            false,
            move || ks_load2.lock().unwrap().clone(),
            move |k| {
                *ks_save2.lock().unwrap() = Some(k.to_string());
                Ok(())
            },
            move || {
                *ks_clear2.lock().unwrap() = None;
                Ok(())
            },
            |_candidate| Err("permission denied".to_string()),
            || {},
        )
        .await
        .unwrap_err();

        assert_eq!(err2, "permission denied");
        assert!(key_store.lock().unwrap().is_none());
        assert!(immich.current_session().await.is_some());
        assert_eq!(immich.current_session_epoch(), epoch_before);

        // Successful save commits settings, invalidates session, clears preview cache, and resets source
        let ks_load3 = Arc::clone(&key_store);
        let ks_save3 = Arc::clone(&key_store);
        let ks_clear3 = Arc::clone(&key_store);
        let reset_flag3 = Arc::clone(&reset_called);
        let ok_res = save_immich_config_transactional(
            &immich,
            &settings_lock,
            &preview_cache,
            &source_coord,
            "https://new.example.com/api/",
            Some("final-secret-key"),
            true,
            move || ks_load3.lock().unwrap().clone(),
            move |k| {
                *ks_save3.lock().unwrap() = Some(k.to_string());
                Ok(())
            },
            move || {
                *ks_clear3.lock().unwrap() = None;
                Ok(())
            },
            |_candidate| Ok(()),
            move || {
                reset_flag3.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .unwrap();

        assert!(ok_res.session_reset);
        assert_eq!(ok_res.status.server_url, "https://new.example.com");
        assert!(ok_res.status.configured);
        assert_eq!(
            key_store.lock().unwrap().as_deref(),
            Some("final-secret-key")
        );
        assert!(immich.current_session().await.is_none());
        assert_ne!(immich.current_session_epoch(), epoch_before);
        assert!(immich.with_listing(|opt| opt.is_none()));
        assert!(
            preview_cache
                .try_get_cached(crate::preview::ProtocolKind::Preview, "immich::keep")
                .is_none()
        );
        assert!(reset_called.load(std::sync::atomic::Ordering::SeqCst));

        // If API key rollback fails after settings persistence fails, surface the rollback error.
        let err_rollback = save_immich_config_transactional(
            &immich,
            &settings_lock,
            &preview_cache,
            &source_coord,
            "https://broken.example.com",
            Some("rotated-key"),
            false,
            || Some("final-secret-key".to_string()),
            |k| {
                if k == "final-secret-key" {
                    Err("keyring locked".to_string())
                } else {
                    Ok(())
                }
            },
            || Ok(()),
            |_candidate| Err("disk full".to_string()),
            || {},
        )
        .await
        .unwrap_err();
        assert!(
            err_rollback.contains("disk full") && err_rollback.contains("keyring locked"),
            "expected both persist and rollback errors, got: {err_rollback}"
        );
    }

    #[test]
    fn resolve_assets_with_stacks_end_to_end_populates_secondary_members_for_album_and_trash() {
        use crate::integration::immich::browse::resolve_assets_with_stacks;
        use crate::integration::immich::{ImmichExifInfo, ImmichStack};

        // 1. RAW+RAW stack where `/search/metadata` only returns the primary asset (`rr1`),
        //    while `rr2` only arrives via `/api/stacks`.
        let rr1 = "11111111-1111-4111-8111-111111111111";
        let rr2 = "22222222-2222-4222-8222-222222222222";
        // 2. 3-member `[JPG, RAW1, RAW2]` stack where JPG is stack primary (returned by
        //    `/search/metadata` with richer EXIF) and RAW1 + RAW2 arrive via `/api/stacks`.
        let jpg = "33333333-3333-4333-8333-333333333333";
        let raw1 = "44444444-4444-4444-8444-444444444444";
        let raw2 = "55555555-5555-4555-8555-555555555555";
        let trashed_member = "66666666-6666-4666-8666-666666666666";

        let mut jpg_rich = make_asset(jpg, "TRIP.JPG");
        jpg_rich.exif_info = Some(ImmichExifInfo {
            make: Some("Sony".to_string()),
            model: Some("ILCE-7M4".to_string()),
            ..ImmichExifInfo::default()
        });
        let jpg_sparse = make_asset(jpg, "TRIP.JPG");
        let mut raw1_asset = make_asset(raw1, "TRIP.ARW");
        raw1_asset.file_created_at = Some("2026-11-10T10:00:00.000Z".to_string());
        let mut raw2_asset = make_asset(raw2, "TRIP_2.ARW");
        raw2_asset.file_created_at = Some("2026-11-10T10:00:01.000Z".to_string());
        let mut trashed_asset = make_asset(trashed_member, "TRIP_TRASHED.ARW");
        trashed_asset.is_trashed = true;

        let search_assets = vec![make_asset(rr1, "RAW_STACK_1.ARW"), jpg_rich];
        let stacks = vec![
            ImmichStack {
                primary_asset_id: rr1.to_string(),
                assets: vec![
                    make_asset(rr1, "RAW_STACK_1.ARW"),
                    make_asset(rr2, "RAW_STACK_2.ARW"),
                ],
            },
            ImmichStack {
                primary_asset_id: jpg.to_string(),
                assets: vec![jpg_sparse, raw1_asset, raw2_asset, trashed_asset],
            },
        ];

        let (entries, assets_by_id) = resolve_assets_with_stacks(search_assets, stacks, false);

        // Every non-trashed stack member must be in `assets_by_id` (and trashed members excluded).
        for id in [rr1, rr2, jpg, raw1, raw2] {
            assert!(
                assets_by_id.contains_key(id),
                "missing stack member {id} from assets_by_id"
            );
        }
        assert!(!assets_by_id.contains_key(trashed_member));
        // Richer EXIF from `/search/metadata` must be preserved over sparse stack copy.
        assert_eq!(
            assets_by_id
                .get(jpg)
                .and_then(|a| a.exif_info.as_ref())
                .and_then(|e| e.model.as_deref()),
            Some("ILCE-7M4")
        );

        let state = ImmichState::new();
        state.set_active_listing(ActiveImmichListing {
            source_label: "Album".to_string(),
            album_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string()),
            entries,
            sidecars: HashMap::new(),
            assets_by_id,
            mutated_paths: HashSet::new(),
        });

        for id in [rr1, rr2, jpg, raw1, raw2] {
            assert!(
                state.is_active_listing_asset(id),
                "missing stack member {id} from allowed_assets"
            );
        }
        assert!(!state.is_active_listing_asset(trashed_member));

        // Album resolution: RAW+RAW stack includes secondary RAW2.
        let rr_album = resolve_album_asset_ids(&state, &[immich_path(rr1)]).unwrap();
        assert_eq!(rr_album.asset_ids, vec![rr1.to_string(), rr2.to_string()]);

        // Album resolution: 3-member `[JPG, RAW1, RAW2]` SmartPair includes all 3 members.
        let triple_pair =
            resolve_album_asset_ids(&state, &[immich_path(raw1), immich_path(jpg)]).unwrap();
        assert_eq!(
            triple_pair.asset_ids,
            vec![raw1.to_string(), raw2.to_string(), jpg.to_string()]
        );

        // Album resolution: requesting only RAW1 in AllSeparate/RawOnly includes RAW1 + RAW2
        // without pulling in the companion JPG.
        let triple_raw_only = resolve_album_asset_ids(&state, &[immich_path(raw1)]).unwrap();
        assert_eq!(
            triple_raw_only.asset_ids,
            vec![raw1.to_string(), raw2.to_string()]
        );

        // Trash validation: RAW+RAW stack expands and validates secondary RAW2.
        let rr_trash = state
            .resolve_and_validate_trash_ids(&[immich_path(rr1)], "me", true)
            .unwrap();
        assert_eq!(rr_trash, vec![rr1.to_string(), rr2.to_string()]);
        let rr_unconfirmed = state
            .resolve_and_validate_trash_ids(&[immich_path(rr1)], "me", false)
            .unwrap_err();
        assert!(
            rr_unconfirmed.contains("unconfirmed stack member") && rr_unconfirmed.contains(rr2),
            "unexpected error: {rr_unconfirmed}"
        );

        // Trash validation: 3-member `[JPG, RAW1, RAW2]` expands and validates RAW2 without
        // failing with "outside the active view" or "Missing metadata".
        let triple_trash = state
            .resolve_and_validate_trash_ids(&[immich_path(raw1), immich_path(jpg)], "me", true)
            .unwrap();
        assert_eq!(
            triple_trash,
            vec![raw1.to_string(), jpg.to_string(), raw2.to_string()]
        );
        let triple_unconfirmed = state
            .resolve_and_validate_trash_ids(&[immich_path(raw1), immich_path(jpg)], "me", false)
            .unwrap_err();
        assert!(
            triple_unconfirmed.contains("unconfirmed stack member")
                && triple_unconfirmed.contains(raw2),
            "unexpected error: {triple_unconfirmed}"
        );
        let triple_confirmed = state
            .resolve_and_validate_trash_ids(
                &[immich_path(raw1), immich_path(jpg), immich_path(raw2)],
                "me",
                false,
            )
            .unwrap();
        assert_eq!(
            triple_confirmed,
            vec![raw1.to_string(), jpg.to_string(), raw2.to_string()]
        );
    }
}
