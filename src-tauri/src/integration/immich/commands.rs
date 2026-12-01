use std::collections::HashSet;
use std::sync::Arc;
use tauri::{AppHandle, State};

use crate::AppState;
use crate::scanner::{SortBy, ViewMode};
use crate::settings::save_settings;

use super::browse::{
    ImmichSourceFilter, OpenImmichResponse, build_immich_shots, fetch_listing,
    spawn_metadata_loader,
};
use super::client::{
    ImmichAlbum, ImmichClient, ImmichConnectionInfo, ImmichTimelineBucket, is_valid_uuid,
};
use super::config::{
    ImmichConfigStatus, clear_api_key, config_status, load_api_key, normalize_server_url,
    save_api_key,
};
use super::{ImmichState, parse_immich_path};

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveImmichConfigResponse {
    pub status: ImmichConfigStatus,
    pub session_reset: bool,
}

fn resolve_album_asset_ids(immich: &ImmichState, paths: &[String]) -> Result<Vec<String>, String> {
    let mut ids: Vec<String> = Vec::with_capacity(paths.len() * 2);
    let mut seen = HashSet::with_capacity(paths.len() * 2);

    for p in paths {
        let id = parse_immich_path(p).ok_or_else(|| format!("Invalid Immich asset path: {p}"))?;
        if !immich.is_active_listing_asset(id) {
            return Err("Immich asset is outside the active view.".to_string());
        }
        let listed_id = immich.with_listing(|opt| {
            opt.and_then(|l| {
                l.entries
                    .iter()
                    .find(|e| e.source.path == *p)
                    .map(|e| e.listed_asset_id.clone())
            })
        });
        if let Some(lid) = listed_id
            && seen.insert(lid.clone())
        {
            ids.push(lid);
        }
        if seen.insert(id.to_string()) {
            ids.push(id.to_string());
        }
    }
    Ok(ids)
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
    let trimmed_url = server_url.trim();
    let normalized_url = if trimmed_url.is_empty() {
        None
    } else {
        Some(normalize_server_url(trimmed_url)?)
    };

    let new_key = api_key.as_deref().map(str::trim).filter(|k| !k.is_empty());
    let mut key_changed = false;
    if let Some(key) = new_key
        && load_api_key().as_deref() != Some(key)
    {
        save_api_key(key).map_err(|e| e.to_string())?;
        key_changed = true;
    }

    let (updated_settings, config_changed) = {
        let mut guard = state.settings.lock().map_err(|e| e.to_string())?;
        let changed = key_changed
            || guard.immich_url != normalized_url
            || guard.immich_allow_invalid_certs != allow_invalid_certs;
        guard.immich_url = normalized_url.clone();
        guard.immich_allow_invalid_certs = allow_invalid_certs;
        (guard.clone(), changed)
    };
    save_settings(&updated_settings).map_err(|e| e.to_string())?;

    // Only invalidate the active Immich session & listing when Immich settings actually changed
    if config_changed {
        state.series.cancel_active();
        state.immich.invalidate_session().await;
    }

    Ok(SaveImmichConfigResponse {
        status: config_status(normalized_url.as_deref(), allow_invalid_certs),
        session_reset: config_changed,
    })
}

#[tauri::command]
pub async fn clear_immich_api_key(
    state: State<'_, AppState>,
) -> Result<ImmichConfigStatus, String> {
    clear_api_key().map_err(|e| e.to_string())?;
    state.series.cancel_active();
    state.immich.invalidate_session().await;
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
    let session = state.immich.get_or_connect(&settings).await?;
    let mut albums = session.client.albums().await?;
    albums.sort_by(|a, b| {
        a.album_name
            .to_lowercase()
            .cmp(&b.album_name.to_lowercase())
    });
    state.immich.register_cover_ids(
        albums
            .iter()
            .filter_map(|a| a.album_thumbnail_asset_id.clone()),
    );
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
    let settings = state.settings.lock().map(|g| g.clone()).unwrap_or_default();
    let session = state.immich.get_or_connect(&settings).await?;
    let listing = fetch_listing(&session.client, &filter).await?;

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

    let shots = build_immich_shots(&listing, view_mode, sort_by);
    let source_label = listing.source_label.clone();
    let album_id = listing.album_id.clone();

    let mut metadata_targets: Vec<String> = Vec::with_capacity(shots.len());
    let mut seen_targets = HashSet::with_capacity(shots.len());
    for shot in &shots {
        if let Some(id) = parse_immich_path(&shot.primary_path)
            && seen_targets.insert(id.to_string())
        {
            metadata_targets.push(id.to_string());
        }
    }
    for entry in &listing.entries {
        if let Some(id) = parse_immich_path(&entry.source.path)
            && seen_targets.insert(id.to_string())
        {
            metadata_targets.push(id.to_string());
        }
    }
    let total_metadata_targets = metadata_targets.len();

    let generation = state.immich.next_generation();
    state.immich.set_active_listing(listing);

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
    state: State<'_, AppState>,
) -> Result<usize, String> {
    if !is_valid_uuid(&album_id) {
        return Err("Invalid Immich album ID.".to_string());
    }
    let session = state
        .immich
        .current_session()
        .await
        .ok_or_else(|| "No active Immich connection.".to_string())?;
    let ids = resolve_album_asset_ids(&state.immich, &paths)?;
    session.client.add_to_album(&album_id, &ids).await?;
    Ok(paths.len())
}

#[tauri::command]
pub async fn immich_remove_from_album(
    album_id: String,
    paths: Vec<String>,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    if !is_valid_uuid(&album_id) {
        return Err("Invalid Immich album ID.".to_string());
    }
    let session = state
        .immich
        .current_session()
        .await
        .ok_or_else(|| "No active Immich connection.".to_string())?;
    let ids = resolve_album_asset_ids(&state.immich, &paths)?;
    session.client.remove_from_album(&album_id, &ids).await?;

    // If we removed assets from the currently open album, prune them from listing & allowed scope
    let removed_set: HashSet<String> = ids.iter().cloned().collect();
    let mut is_current_album = false;
    state.immich.with_listing_mut(|opt| {
        if let Some(l) = opt
            && l.album_id.as_deref() == Some(album_id.as_str())
        {
            is_current_album = true;
            for id in &removed_set {
                l.assets_by_id.remove(id);
            }
            l.entries.retain(|e| {
                !removed_set.contains(&e.listed_asset_id)
                    && parse_immich_path(&e.source.path)
                        .is_none_or(|sid| !removed_set.contains(sid))
            });
        }
    });
    if is_current_album {
        state.immich.prune_allowed_assets(&removed_set);
        state.series.remove_paths(&app_handle, &paths);
    }

    Ok(paths.len())
}
