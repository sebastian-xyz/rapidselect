pub mod integration;
pub mod path_utils;
pub mod preview;
pub mod scanner;
pub mod series;
pub mod settings;
pub mod sidecar;
pub mod source_coord;
#[allow(dead_code)]
pub(crate) mod source_coordination_spike;
pub mod watcher;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, State};

use crate::integration::batch_ops::{
    BatchAction, BatchResult, TrashResult, execute_batch_action, move_files_to_trash_detailed,
};
use crate::integration::immich::{
    ImmichState, SidecarMutationBatchResult, build_immich_shots, commands as immich_commands,
    immich_path, map_immich_exif, mutate_immich_metadata, parse_immich_path,
};
use crate::integration::rapidraw::{RapidRawDetection, detect_rapidraw, launch_rapidraw};
use crate::path_utils::{canonicalize_clean, canonicalize_or_self};
use crate::preview::{
    ExifInfo, PreviewCache, ProtocolKind, ProtocolRequest, decode_protocol_request, read_image_exif,
};
use crate::scanner::{FolderScanResult, MediaKind, Shot, SortBy, ViewMode, classify_extension};
use crate::series::config::SeriesConfig;
use crate::series::{SeriesState, commands as series_commands};
use crate::settings::{AppSettings, load_settings, save_settings};
use crate::sidecar::{ImageFlag, ImageMetadata, set_color_label as apply_color_label};
use crate::source_coord::SourceCoord;
use crate::watcher::FolderWatcher;

const ALLOWED_ORIGINS: &[&str] = &[
    "http://localhost:1420",
    "http://127.0.0.1:1420",
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanFolderResponse {
    folder_path: String,
    shots: Vec<Shot>,
    source_generation: u64,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TrashTargetMember {
    path: String,
    file_name: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ResolvedTrashTargets {
    paths: Vec<String>,
    extra_stack_members: Vec<TrashTargetMember>,
}

pub struct AppState {
    pub initial_folder: Mutex<Option<String>>,
    pub active_root: Arc<Mutex<Option<PathBuf>>>,
    pub last_batch_target: Mutex<Option<PathBuf>>,
    pub last_scan: Arc<Mutex<Option<FolderScanResult>>>,
    pub preview_cache: Arc<PreviewCache>,
    pub settings: Mutex<AppSettings>,
    pub watcher: FolderWatcher,
    pub immich: Arc<ImmichState>,
    pub series: Arc<SeriesState>,
    pub source_coord: Arc<SourceCoord>,
}

fn is_path_within_root(candidate: &Path, root: &Path) -> bool {
    let Ok(canon_root) = canonicalize_clean(root) else {
        return false;
    };
    let Ok(canon) = canonicalize_clean(candidate) else {
        return false;
    };
    // Component-wise, case-sensitive comparison on canonicalized paths (RS-006):
    // `canonicalize` resolves real on-disk casing on case-insensitive volumes while staying
    // fail-closed on case-sensitive Linux/APFS/Windows volumes.
    canon.starts_with(&canon_root)
}

fn media_kind_for_path(path: &Path) -> Option<MediaKind> {
    path.extension()
        .and_then(|e| e.to_str())
        .and_then(classify_extension)
}

fn is_supported_media_path(path: &Path) -> bool {
    media_kind_for_path(path).is_some()
}

/// Validates that every path is an existing regular non-symlink media file strictly confined
/// inside the active root, returning `(canonical_root, canonical_paths)` so downstream callers
/// use the validated canonical paths directly instead of re-resolving raw user input (RS-010).
fn validate_media_paths_in_active_root(
    paths: &[String],
    active_root: &Arc<Mutex<Option<PathBuf>>>,
) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let root = active_root
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "No folder open.".to_string())?;
    let canon_root = canonicalize_clean(&root)
        .map_err(|e| format!("Opened folder is no longer accessible: {e}"))?;

    let mut validated = Vec::with_capacity(paths.len());
    for p in paths {
        let candidate = Path::new(p);
        if !path_utils::is_regular_non_symlink(candidate) {
            return Err(format!(
                "Access denied: path is missing, a directory, or a symlink: {p}"
            ));
        }
        let canon = canonicalize_clean(candidate)
            .map_err(|e| format!("Failed to resolve path {p}: {e}"))?;
        if !canon.starts_with(&canon_root) {
            return Err(format!("Access denied outside the opened folder: {p}"));
        }
        if !path_utils::is_regular_non_symlink(&canon) {
            return Err(format!("Target path is not a regular file: {p}"));
        }
        if !is_supported_media_path(&canon) {
            return Err(format!("Unsupported image format: {p}"));
        }
        validated.push(canon);
    }
    Ok((canon_root, validated))
}

fn allowed_cors_origin(request_origin: Option<&str>) -> Option<&'static str> {
    let origin = request_origin?;
    ALLOWED_ORIGINS.iter().copied().find(|&o| o == origin)
}

fn extract_referer_origin(referer: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(referer.trim()).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    let scheme = parsed.scheme();
    if let Some(port) = parsed.port() {
        Some(format!("{scheme}://{host}:{port}"))
    } else {
        Some(format!("{scheme}://{host}"))
    }
}

/// Strictly validates custom protocol request webview identity and origin/referer headers BEFORE
/// any URI decoding, semaphore acquisition, filesystem access, or Immich network request (RS-080).
///
/// - Only the `"main"` webview may access `rapidselect://`.
/// - If `Origin` is present, it MUST match `ALLOWED_ORIGINS` (returns `Ok(Some(allowed_origin))`
///   for CORS response headers; otherwise fails closed with `Err`).
/// - If `Referer` is present without `Origin`, its origin MUST match `ALLOWED_ORIGINS` (returns `Ok(None)`).
/// - When both `Origin` and `Referer` are omitted (as WebKitGTK/WKWebView do for `no-cors` `<img>`
///   subresource loads from the non-HTTP(S) `tauri://localhost/` production origin), requests from
///   the `"main"` webview are permitted strictly WITHOUT `Access-Control-Allow-Origin`.
fn validate_protocol_request_origin(
    webview_label: &str,
    origin: Option<&str>,
    referer: Option<&str>,
) -> Result<Option<&'static str>, &'static str> {
    if webview_label != "main" {
        return Err("Forbidden webview");
    }

    if let Some(origin_val) = origin {
        return allowed_cors_origin(Some(origin_val))
            .map(Some)
            .ok_or("Forbidden request origin");
    }

    if let Some(referer_val) = referer {
        let referer_origin =
            extract_referer_origin(referer_val).ok_or("Invalid request referer")?;
        if allowed_cors_origin(Some(referer_origin.as_str())).is_some() {
            return Ok(None);
        }
        return Err("Forbidden request referer");
    }

    Ok(None)
}

#[tauri::command]
fn get_initial_folder(state: State<'_, AppState>) -> Option<String> {
    state.initial_folder.lock().ok().and_then(|g| g.clone())
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> AppSettings {
    state.settings.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Transactionally persists settings while holding the settings mutex, mutating in-memory
/// state only after disk persistence succeeds so concurrent saves cannot interleave and disk
/// and memory never diverge (RS-022).
fn update_settings_transactional<F>(
    settings_lock: &Mutex<AppSettings>,
    incoming: AppSettings,
    persist: F,
) -> Result<AppSettings, String>
where
    F: FnOnce(&AppSettings) -> Result<(), String>,
{
    let mut guard = settings_lock
        .lock()
        .map_err(|_| "Settings lock poisoned.".to_string())?;
    let mut merged = incoming;
    // Always preserve server-authoritative recent_folders so concurrent record_folder_position
    // updates are never clobbered by a generic settings save (RS-022).
    if !guard.recent_folders.is_empty() {
        merged.recent_folders = guard.recent_folders.clone();
    }
    // Always preserve server-authoritative Immich connection settings so generic update_settings
    // can never bypass save_immich_config normalization and session invalidation (RS-049).
    merged.immich_url = guard.immich_url.clone();
    merged.immich_allow_invalid_certs = guard.immich_allow_invalid_certs;
    persist(&merged)?;
    *guard = merged.clone();
    Ok(merged)
}

#[tauri::command]
fn update_settings(
    settings: AppSettings,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<AppSettings, String> {
    let merged = update_settings_transactional(&state.settings, settings, |s| {
        save_settings(s).map_err(|e| e.to_string())
    })?;
    let next_series_cfg =
        SeriesConfig::effective(merged.shooting_profile, &merged.series_overrides);
    if merged.series_enabled {
        state.series.apply_config_change(
            &app_handle,
            next_series_cfg,
            &state.preview_cache,
            &state.immich,
        );
    } else {
        state.series.set_config_only(next_series_cfg);
        state.series.cancel_active();
    }
    Ok(merged)
}

#[tauri::command]
fn record_folder_position(
    folder_path: String,
    last_stem: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<crate::settings::RecentFolder>, String> {
    let mut guard = state.settings.lock().map_err(|e| e.to_string())?;
    guard.touch_recent_folder(&folder_path, last_stem);
    let _ = save_settings(&guard);
    Ok(guard.recent_folders.clone())
}

#[tauri::command]
fn toggle_fullscreen(window: tauri::WebviewWindow) -> Result<bool, String> {
    let current = window.is_fullscreen().map_err(|e| e.to_string())?;
    let next = !current;
    window.set_fullscreen(next).map_err(|e| e.to_string())?;
    Ok(next)
}

#[tauri::command]
fn check_rapidraw(state: State<'_, AppState>) -> RapidRawDetection {
    let custom = state
        .settings
        .lock()
        .ok()
        .and_then(|s| s.rapidraw_command.clone());
    detect_rapidraw(custom.as_deref())
}

#[tauri::command]
async fn open_in_rapidraw(
    target_path: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    // Wait for any in-flight sidecar writes to finish before handing files to RapidRAW (RS-013)
    let _io_guard = state.source_coord.io_lock.write().await;

    let canonical_target = if let Some(ref p) = target_path {
        let target = Path::new(p);
        let meta = std::fs::symlink_metadata(target)
            .map_err(|_| "Path is outside the opened folder.".to_string())?;
        if meta.file_type().is_symlink() {
            return Err("Refusing to open symlink target.".to_string());
        }
        let is_dir = meta.file_type().is_dir();
        if !is_dir && (!meta.file_type().is_file() || !is_supported_media_path(target)) {
            return Err("Path is outside the opened folder.".to_string());
        }
        let canon = canonicalize_clean(target)
            .map_err(|_| "Path is outside the opened folder.".to_string())?;
        let in_active = state
            .active_root
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .is_some_and(|root| is_path_within_root(&canon, &root));
        let in_batch = state
            .last_batch_target
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .is_some_and(|root| is_path_within_root(&canon, &root));
        if !in_active && !in_batch {
            return Err("Path is outside the opened folder.".to_string());
        }
        Some(canon.to_string_lossy().into_owned())
    } else {
        None
    };

    let custom = state
        .settings
        .lock()
        .ok()
        .and_then(|s| s.rapidraw_command.clone());
    launch_rapidraw(canonical_target.as_deref(), custom.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn scan_folder(
    folder_path: String,
    view_mode: ViewMode,
    sort_by: SortBy,
    recursive: bool,
    clear_cache: Option<bool>,
    is_silent_refresh: Option<bool>,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<ScanFolderResponse, String> {
    let raw_path = PathBuf::from(&folder_path);
    let path = if raw_path.is_file() {
        raw_path.parent().map(PathBuf::from).unwrap_or(raw_path)
    } else {
        raw_path
    };
    let canon_root = canonicalize_clean(&path)
        .map_err(|e| format!("Folder not accessible ({}): {e}", path.display()))?;
    let canon_str = path_utils::path_to_utf8_strict(&canon_root)?;
    let is_silent = is_silent_refresh.unwrap_or(false);
    let open_ticket = if is_silent {
        state.source_coord.begin_automatic_refresh(&canon_root)?
    } else {
        state.source_coord.begin_open_path(&canon_root)?
    };
    let scan_root = canon_root.clone();
    let watch_path = canon_root.clone();

    let scan =
        match tokio::task::spawn_blocking(move || scanner::scan_folder(&scan_root, recursive))
            .await
            .map_err(|e| e.to_string())
            .and_then(|res| res.map_err(|e| e.to_string()))
        {
            Ok(s) => s,
            Err(e) => {
                state.source_coord.fail_open(open_ticket, &e);
                return Err(e);
            }
        };

    let shots = scanner::pairing::build_shots(&scan.files, &scan.sidecars, view_mode, sort_by);
    let warnings = scan.warnings.clone();

    // Linearize commit + backend state swap under `state_commit_lock` so a slow folder scan
    // can never clobber a newer folder or Immich open (RS-001, RS-019).
    let source_generation = {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let source_generation = if is_silent {
            state.source_coord.commit_automatic_refresh(open_ticket)?
        } else {
            state.source_coord.commit_open(open_ticket)?
        };

        state.series.cancel_active();
        state.immich.clear_active_listing();
        if clear_cache.unwrap_or(!is_silent) {
            state.preview_cache.clear();
        }
        if let Ok(mut guard) = state.active_root.lock() {
            *guard = Some(canon_root);
        }
        if let Ok(mut guard) = state.last_scan.lock() {
            *guard = Some(scan);
        }
        if !is_silent {
            state.watcher.watch(
                app_handle,
                &watch_path,
                recursive,
                Arc::clone(&state.last_scan),
                Arc::clone(&state.preview_cache),
            );
        }
        source_generation
    };

    Ok(ScanFolderResponse {
        folder_path: canon_str,
        shots,
        source_generation,
        warnings,
    })
}

#[tauri::command]
fn project_shots(
    view_mode: ViewMode,
    sort_by: SortBy,
    expected_source_generation: Option<u64>,
    state: State<'_, AppState>,
) -> Result<Vec<Shot>, String> {
    let _commit_guard = state
        .source_coord
        .state_commit_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if expected_source_generation.is_some() || state.source_coord.descriptor().latest_open.is_some()
    {
        state
            .source_coord
            .verify_generation(expected_source_generation)?;
    }
    if let Some(shots) = state
        .immich
        .with_listing(|opt| opt.map(|l| build_immich_shots(l, view_mode, sort_by)))
    {
        return Ok(shots);
    }
    let guard = state.last_scan.lock().map_err(|e| e.to_string())?;
    let Some(scan) = guard.as_ref() else {
        return Ok(Vec::new());
    };
    Ok(scanner::pairing::build_shots(
        &scan.files,
        &scan.sidecars,
        view_mode,
        sort_by,
    ))
}

#[tauri::command]
async fn prefetch_previews(paths: Vec<String>, state: State<'_, AppState>) -> Result<(), String> {
    let mut immich_ids = Vec::new();
    let mut local_candidates = Vec::new();
    for p in paths {
        if let Some(id) = parse_immich_path(&p) {
            if state.immich.is_asset_allowed(id) {
                immich_ids.push(id.to_string());
            }
        } else {
            local_candidates.push(p);
        }
    }

    if !immich_ids.is_empty() {
        state
            .preview_cache
            .prefetch_immich_previews(Arc::clone(&state.immich), immich_ids);
    }

    if !local_candidates.is_empty() {
        let root = state.active_root.lock().ok().and_then(|g| g.clone());
        if let Some(root) = root
            && let Ok(canon_root) = canonicalize_clean(&root)
        {
            let safe_paths: Vec<String> = local_candidates
                .into_iter()
                .filter_map(|p| {
                    let candidate = Path::new(&p);
                    if !path_utils::is_regular_non_symlink(candidate) {
                        return None;
                    }
                    let canon = canonicalize_clean(candidate).ok()?;
                    if !canon.starts_with(&canon_root)
                        || !path_utils::is_regular_non_symlink(&canon)
                        || !is_supported_media_path(&canon)
                    {
                        return None;
                    }
                    Some(canon.to_string_lossy().into_owned())
                })
                .collect();
            state.preview_cache.prefetch_previews(safe_paths);
        }
    }
    Ok(())
}

#[tauri::command]
async fn get_exif_info(path: String, state: State<'_, AppState>) -> Result<ExifInfo, String> {
    if let Some(asset_id) = parse_immich_path(&path) {
        let listing_gen = state.immich.current_generation();
        let session_epoch = state.immich.current_session_epoch();
        if !state.immich.is_active_listing_asset(asset_id) {
            return Err("Immich asset is outside the active view.".to_string());
        }
        let cached = state.immich.with_listing(|opt| {
            opt.and_then(|l| l.assets_by_id.get(asset_id))
                .and_then(|a| a.exif_info.clone())
        });
        if let Some(exif) = cached {
            return Ok(map_immich_exif(Some(&exif)));
        }
        let Some(session) = state.immich.current_session().await else {
            return Ok(ExifInfo {
                orientation: 1,
                ..Default::default()
            });
        };
        if state.immich.current_generation() != listing_gen
            || state.immich.current_session_epoch() != session_epoch
        {
            return Err("Immich view or session changed before loading EXIF.".to_string());
        }
        let asset = session.client.asset(asset_id).await?;
        let mapped = map_immich_exif(asset.exif_info.as_ref());
        {
            let _commit_guard = state
                .source_coord
                .state_commit_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.immich.with_listing_mut(|opt| {
                if state.immich.current_generation() == listing_gen
                    && state.immich.current_session_epoch() == session_epoch
                    && let Some(l) = opt
                    && l.assets_by_id.contains_key(asset_id)
                {
                    l.assets_by_id.insert(asset_id.to_string(), asset);
                }
            });
        }
        return Ok(mapped);
    }

    let (_, validated) =
        validate_media_paths_in_active_root(std::slice::from_ref(&path), &state.active_root)?;
    let p = validated.into_iter().next().unwrap();
    tokio::task::spawn_blocking(move || read_image_exif(&p))
        .await
        .map_err(|e| e.to_string())
}

fn mutate_local_sidecars_batch<F>(
    pairs: Vec<(String, PathBuf)>,
    canon_root: &Path,
    enable_xmp: bool,
    mutate: F,
) -> SidecarMutationBatchResult
where
    F: Fn(&mut ImageMetadata),
{
    let mut succeeded = Vec::with_capacity(pairs.len());
    let mut previous = Vec::with_capacity(pairs.len());
    let mut failed = Vec::new();
    let mut errors = Vec::new();

    // Pre-compute shared `<stem>.xmp` targets claimed by RAW files in this batch using
    // platform-aware lookup keys so companion JPG writes (including Windows case-distinct
    // stems like `DSC001.ARW` vs `dsc001.jpg`) never overwrite the authoritative RAW summary (RS-038).
    let raw_shared_xmps: HashSet<String> = if enable_xmp {
        pairs
            .iter()
            .filter(|(_, canon_p)| media_kind_for_path(canon_p) == Some(MediaKind::Raw))
            .map(|(_, canon_p)| path_utils::path_lookup_key(&sidecar::xmp::get_xmp_path(canon_p)))
            .collect()
    } else {
        HashSet::new()
    };

    for (raw_p, canon_p) in pairs {
        // Hold a per-image sidecar transaction lock across `.rrdata` mutation, `.xmp` sync,
        // and rollback so concurrent mutations can never interleave `.rrdata` and `.xmp` (RS-030).
        let _tx_guard = sidecar::rrdata::lock_image_sidecars(&canon_p);

        let xmp_targets: Vec<PathBuf> = if enable_xmp {
            let is_standard = media_kind_for_path(&canon_p) == Some(MediaKind::Standard);
            let targets: Vec<PathBuf> = sidecar::xmp::resolve_xmp_paths(&canon_p)
                .into_iter()
                .filter(|xmp_path| {
                    !(is_standard
                        && raw_shared_xmps.contains(&path_utils::path_lookup_key(xmp_path)))
                })
                .collect();
            let mut invalid_err = None;
            for xmp_path in &targets {
                if let Err(e) =
                    sidecar::rrdata::ensure_safe_sidecar_path(xmp_path, Some(canon_root))
                {
                    invalid_err = Some(e);
                    break;
                }
            }
            if let Some(e) = invalid_err {
                failed.push(raw_p.clone());
                errors.push(format!("{raw_p} (xmp): {e}"));
                continue;
            }
            targets
        } else {
            Vec::new()
        };

        match sidecar::rrdata::update_sidecar_with_previous(&canon_p, |meta| mutate(meta)) {
            Ok((prev_summary, summary)) => {
                if enable_xmp
                    && !xmp_targets.is_empty()
                    && let Err(e) = sidecar::xmp::sync_summary_to_specific_xmp_paths(
                        &canon_p,
                        &xmp_targets,
                        &summary,
                    )
                {
                    // Roll back `.rrdata` so disk stays honest when XMP sync fails (RS-011)
                    let prev_clone = prev_summary.clone();
                    let rolled_back = sidecar::update_sidecar(&canon_p, move |meta| {
                        meta.flag = prev_clone.flag;
                        meta.rating = prev_clone.rating;
                        apply_color_label(meta, prev_clone.color_label.as_deref());
                        if let Some(tags) = meta.tags.as_mut() {
                            tags.retain(|t| !t.starts_with("series:"));
                            if tags.is_empty() {
                                meta.tags = None;
                            }
                        }
                        for stag in &prev_clone.series_tags {
                            let _ = sidecar::set_series_tag(meta, stag);
                        }
                    })
                    .is_ok();
                    if rolled_back {
                        failed.push(raw_p.clone());
                        errors.push(format!("{raw_p} (xmp): {e}"));
                    } else {
                        previous.push((raw_p.clone(), prev_summary));
                        succeeded.push((raw_p.clone(), summary));
                        errors.push(format!("{raw_p} (xmp, .rrdata kept): {e}"));
                    }
                    continue;
                }
                previous.push((raw_p.clone(), prev_summary));
                succeeded.push((raw_p, summary));
            }
            Err(e) => {
                failed.push(raw_p.clone());
                errors.push(format!("{raw_p}: {e}"));
            }
        }
    }

    SidecarMutationBatchResult {
        succeeded,
        previous,
        failed,
        errors,
    }
}

pub(crate) async fn mutate_sidecars_inner<F>(
    paths: Vec<String>,
    expected_source_generation: Option<u64>,
    state: &AppState,
    mutate: F,
) -> Result<SidecarMutationBatchResult, String>
where
    F: Fn(&mut ImageMetadata) + Send + Sync + 'static,
{
    if paths.is_empty() {
        return Ok(SidecarMutationBatchResult::default());
    }

    // Serialize sidecar writes against destructive trash/move/RapidRAW launches (RS-013)
    let _io_guard = state.source_coord.io_lock.read().await;

    let expected_gen = state
        .source_coord
        .verify_generation(expected_source_generation)?;

    if paths.iter().all(|p| parse_immich_path(p).is_some()) {
        return mutate_immich_metadata(
            &state.immich,
            Some((&state.source_coord, expected_gen)),
            paths,
            mutate,
        )
        .await;
    }

    let (canon_root, validated_paths) =
        validate_media_paths_in_active_root(&paths, &state.active_root)?;
    let enable_xmp = state
        .settings
        .lock()
        .map(|s| s.enable_xmp_sync)
        .unwrap_or(false);
    for p in &validated_paths {
        state.watcher.mark_self_write(p);
    }

    let pairs: Vec<(String, PathBuf)> = paths.into_iter().zip(validated_paths).collect();
    let batch = tokio::task::spawn_blocking(move || {
        mutate_local_sidecars_batch(pairs, &canon_root, enable_xmp, mutate)
    })
    .await
    .map_err(|e| e.to_string())?;

    {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.source_coord.current_generation() == expected_gen
            && let Ok(mut guard) = state.last_scan.lock()
            && let Some(scan) = guard.as_mut()
        {
            for (p, s) in &batch.succeeded {
                scan.sidecars.insert(p.clone(), s.clone());
            }
        }
    }

    if !batch.errors.is_empty() && batch.succeeded.is_empty() {
        return Err(batch.errors.join("; "));
    }

    Ok(batch)
}

async fn mutate_sidecars<F>(
    paths: Vec<String>,
    expected_source_generation: Option<u64>,
    state: State<'_, AppState>,
    mutate: F,
) -> Result<SidecarMutationBatchResult, String>
where
    F: Fn(&mut ImageMetadata) + Send + Sync + 'static,
{
    mutate_sidecars_inner(paths, expected_source_generation, &state, mutate).await
}

#[tauri::command]
async fn set_flag(
    paths: Vec<String>,
    flag: Option<ImageFlag>,
    expected_source_generation: Option<u64>,
    state: State<'_, AppState>,
) -> Result<SidecarMutationBatchResult, String> {
    mutate_sidecars(paths, expected_source_generation, state, move |meta| {
        meta.flag = flag;
    })
    .await
}

#[tauri::command]
async fn set_rating(
    paths: Vec<String>,
    rating: u8,
    expected_source_generation: Option<u64>,
    state: State<'_, AppState>,
) -> Result<SidecarMutationBatchResult, String> {
    mutate_sidecars(paths, expected_source_generation, state, move |meta| {
        meta.rating = rating.min(5);
    })
    .await
}

#[tauri::command]
async fn set_color_label(
    paths: Vec<String>,
    color: Option<String>,
    expected_source_generation: Option<u64>,
    state: State<'_, AppState>,
) -> Result<SidecarMutationBatchResult, String> {
    mutate_sidecars(paths, expected_source_generation, state, move |meta| {
        apply_color_label(meta, color.as_deref());
    })
    .await
}

#[tauri::command]
async fn batch_process_picked(
    paths: Vec<String>,
    target_dir: String,
    action: BatchAction,
    include_sidecars: bool,
    expected_source_generation: Option<u64>,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<BatchResult, String> {
    let _io_guard = state.source_coord.io_lock.write().await;
    let expected_gen = state
        .source_coord
        .verify_generation(expected_source_generation)?;

    let (base_root, validated_paths) =
        validate_media_paths_in_active_root(&paths, &state.active_root)?;
    let canon_strings: Vec<String> = validated_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    if action == BatchAction::Move {
        for p in &validated_paths {
            state.watcher.mark_self_write(p);
        }
    }

    let res = tokio::task::spawn_blocking(move || {
        execute_batch_action(
            &base_root,
            &canon_strings,
            &target_dir,
            action,
            include_sidecars,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    // RS-001 & RS-011: Update last_scan, preview cache, and series strictly with actually moved paths
    // under `state_commit_lock` so concurrent opens cannot interleave.
    if action == BatchAction::Move && !res.succeeded_paths.is_empty() {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.source_coord.current_generation() == expected_gen {
            let moved_keys: HashSet<String> = res
                .succeeded_paths
                .iter()
                .map(|p| path_utils::path_lookup_key(Path::new(p)))
                .collect();
            if let Ok(mut guard) = state.last_scan.lock()
                && let Some(scan) = guard.as_mut()
            {
                scan.files.retain(|f| {
                    !moved_keys.contains(&path_utils::path_lookup_key(Path::new(&f.path)))
                });
                scan.sidecars.retain(|k, _| {
                    !moved_keys.contains(&path_utils::path_lookup_key(Path::new(k)))
                });
            }
            state.preview_cache.evict(&res.succeeded_paths);
            state.series.remove_paths(&app_handle, &res.succeeded_paths);
        }
    }

    if let Ok(mut guard) = state.last_batch_target.lock() {
        *guard = canonicalize_clean(Path::new(&res.target_dir)).ok();
    }
    Ok(res)
}

/// Resolves and validates the exact set of paths that `trash_files` would delete, including any
/// hidden Immich stack members so the confirmation dialog can show every affected file (RS-003).
#[tauri::command]
async fn resolve_trash_targets(
    paths: Vec<String>,
    expected_source_generation: Option<u64>,
    state: State<'_, AppState>,
) -> Result<ResolvedTrashTargets, String> {
    if paths.is_empty() {
        return Ok(ResolvedTrashTargets {
            paths: Vec::new(),
            extra_stack_members: Vec::new(),
        });
    }
    state
        .source_coord
        .verify_generation(expected_source_generation)?;

    if paths.iter().all(|p| parse_immich_path(p).is_some()) {
        let session = state
            .immich
            .current_session()
            .await
            .ok_or_else(|| "No active Immich connection.".to_string())?;
        let requested_ids: HashSet<&str> =
            paths.iter().filter_map(|p| parse_immich_path(p)).collect();
        let resolved_ids =
            state
                .immich
                .resolve_and_validate_trash_ids(&paths, &session.user_id, true)?;

        let extra_stack_members = state.immich.with_listing(|opt| {
            let Some(listing) = opt else {
                return Vec::new();
            };
            resolved_ids
                .iter()
                .filter(|id| !requested_ids.contains(id.as_str()))
                .map(|id| TrashTargetMember {
                    path: immich_path(id),
                    file_name: listing
                        .assets_by_id
                        .get(id)
                        .map(|a| a.original_file_name.clone())
                        .unwrap_or_else(|| id.clone()),
                })
                .collect()
        });

        return Ok(ResolvedTrashTargets {
            paths: resolved_ids.iter().map(|id| immich_path(id)).collect(),
            extra_stack_members,
        });
    }

    let (_, validated_paths) = validate_media_paths_in_active_root(&paths, &state.active_root)?;
    Ok(ResolvedTrashTargets {
        paths: validated_paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        extra_stack_members: Vec::new(),
    })
}

#[tauri::command]
async fn trash_files(
    paths: Vec<String>,
    expected_source_generation: Option<u64>,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<TrashResult, String> {
    if paths.is_empty() {
        return Ok(TrashResult {
            trashed: Vec::new(),
            failed: Vec::new(),
        });
    }

    let _io_guard = state.source_coord.io_lock.write().await;
    let expected_gen = state
        .source_coord
        .verify_generation(expected_source_generation)?;

    if paths.iter().all(|p| parse_immich_path(p).is_some()) {
        let session_epoch = state.immich.current_session_epoch();
        let listing_gen = state.immich.current_generation();
        let session = state
            .immich
            .current_session()
            .await
            .ok_or_else(|| "No active Immich connection.".to_string())?;

        let ids_to_trash = {
            let _commit_guard = state
                .source_coord
                .state_commit_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Re-verify generation, session epoch, and listing generation atomically with target
            // resolution under `state_commit_lock` so no concurrent source/album switch can slip
            // in between validation and remote deletion (RS-001, RS-003, RS-050).
            state.source_coord.verify_generation(Some(expected_gen))?;
            if state.immich.current_session_epoch() != session_epoch
                || state.immich.current_generation() != listing_gen
            {
                return Err("Immich view changed before trash could execute.".to_string());
            }

            // RS-003: Require every trashed asset (including any expanded stack member previewed in
            // `resolve_trash_targets`) to be explicitly present in `paths`, validated for scope & ownership.
            state
                .immich
                .resolve_and_validate_trash_ids(&paths, &session.user_id, false)?
        };

        session.client.trash_assets(&ids_to_trash).await?;

        let trashed_paths: Vec<String> = ids_to_trash.iter().map(|id| immich_path(id)).collect();

        {
            let _commit_guard = state
                .source_coord
                .state_commit_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.immich.current_session_epoch() == session_epoch
                && state.immich.current_generation() == listing_gen
                && state.source_coord.current_generation() == expected_gen
            {
                let trashed_id_set: HashSet<String> = ids_to_trash.iter().cloned().collect();
                state.preview_cache.evict_where(|k| {
                    k.starts_with("immich::")
                        && k.rsplit("::")
                            .next()
                            .is_some_and(|id| trashed_id_set.contains(id))
                });

                state.immich.with_listing_mut(|opt| {
                    if let Some(l) = opt {
                        for id in &ids_to_trash {
                            l.assets_by_id.remove(id);
                            l.sidecars.remove(&immich_path(id));
                        }
                        l.entries.retain_mut(|e| {
                            let source_id = parse_immich_path(&e.source.path).map(str::to_string);
                            let source_trashed = source_id
                                .as_deref()
                                .is_some_and(|sid| trashed_id_set.contains(sid));
                            if source_trashed {
                                return false;
                            }
                            if let Some(comp) = &e.companion_std
                                && parse_immich_path(&comp.path)
                                    .is_some_and(|cid| trashed_id_set.contains(cid))
                            {
                                e.companion_std = None;
                            }
                            // Prune trashed member IDs from surviving entries so deleting a
                            // companion JPG never permanently blocks trashing the remaining RAW (RS-003).
                            e.stack_member_ids
                                .retain(|mid| !trashed_id_set.contains(mid));
                            if trashed_id_set.contains(&e.listed_asset_id)
                                && let Some(sid) = source_id
                            {
                                e.listed_asset_id = sid;
                            }
                            true
                        });
                    }
                });

                state.immich.prune_allowed_assets(&trashed_id_set);
                state.series.remove_paths(&app_handle, &trashed_paths);
            }
        }

        return Ok(TrashResult {
            trashed: trashed_paths,
            failed: Vec::new(),
        });
    }

    let (_, validated_paths) = validate_media_paths_in_active_root(&paths, &state.active_root)?;
    let canon_strings: Vec<String> = validated_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    for p in &validated_paths {
        state.watcher.mark_self_write(p);
    }

    let result = tokio::task::spawn_blocking(move || move_files_to_trash_detailed(&canon_strings))
        .await
        .map_err(|e| e.to_string())?;

    if !result.trashed.is_empty() {
        let _commit_guard = state
            .source_coord
            .state_commit_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.source_coord.current_generation() == expected_gen {
            let deleted_keys: HashSet<String> = result
                .trashed
                .iter()
                .map(|p| path_utils::path_lookup_key(Path::new(p)))
                .collect();
            if let Ok(mut guard) = state.last_scan.lock()
                && let Some(scan) = guard.as_mut()
            {
                scan.files.retain(|f| {
                    !deleted_keys.contains(&path_utils::path_lookup_key(Path::new(&f.path)))
                });
                scan.sidecars.retain(|k, _| {
                    !deleted_keys.contains(&path_utils::path_lookup_key(Path::new(k)))
                });
            }
            state.preview_cache.evict(&result.trashed);
            state.series.remove_paths(&app_handle, &result.trashed);
        }
    }

    if result.trashed.is_empty() && !result.failed.is_empty() {
        return Err(format!(
            "Failed to move {} file(s) to Trash.",
            result.failed.len()
        ));
    }

    Ok(result)
}

fn parse_cli_folder() -> Option<String> {
    let arg = std::env::args().nth(1)?;
    let path = PathBuf::from(&arg);
    if path.is_dir() {
        return Some(canonicalize_or_self(&path).to_string_lossy().into_owned());
    }
    if path.is_file() {
        return path
            .parent()
            .map(|p| canonicalize_or_self(p).to_string_lossy().into_owned());
    }
    None
}

#[cfg(target_os = "macos")]
fn build_macos_menu(app: &tauri::App) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{MenuBuilder, SubmenuBuilder};
    let app_menu = SubmenuBuilder::new(app, "RapidSelect")
        .hide()
        .hide_others()
        .show_all()
        .separator()
        .quit()
        .build()?;
    // Native Edit items enable Cmd+C/V/X/A in WKWebView inputs while leaving Cmd+Z to app culling undo
    let edit_menu = SubmenuBuilder::new(app, "Edit")
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    let window_menu = SubmenuBuilder::new(app, "Window")
        .minimize()
        .close_window()
        .build()?;
    MenuBuilder::new(app)
        .items(&[&app_menu, &edit_menu, &window_menu])
        .build()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let initial_folder = parse_cli_folder();
    let initial_settings = load_settings();
    let active_root = Arc::new(Mutex::new(None::<PathBuf>));
    let protocol_root = Arc::clone(&active_root);
    let preview_cache = Arc::new(PreviewCache::new());
    let protocol_cache = Arc::clone(&preview_cache);
    let immich_state = Arc::new(ImmichState::new());
    let protocol_immich = Arc::clone(&immich_state);
    let series_state = Arc::new(SeriesState::new(SeriesConfig::effective(
        initial_settings.shooting_profile,
        &initial_settings.series_overrides,
    )));

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|_app| {
            #[cfg(target_os = "macos")]
            {
                if let Ok(menu) = build_macos_menu(_app) {
                    let _ = _app.set_menu(menu);
                }
            }
            Ok(())
        })
        .manage(AppState {
            initial_folder: Mutex::new(initial_folder),
            active_root,
            last_batch_target: Mutex::new(None),
            last_scan: Arc::new(Mutex::new(None)),
            preview_cache,
            settings: Mutex::new(initial_settings),
            watcher: FolderWatcher::new(),
            immich: immich_state,
            series: series_state,
            source_coord: Arc::new(SourceCoord::new()),
        })
        .register_asynchronous_uri_scheme_protocol("rapidselect", move |ctx, request, responder| {
            let uri = request.uri().to_string();
            let req_origin = request
                .headers()
                .get("origin")
                .map(|v| v.to_str().unwrap_or(""));
            let req_referer = request
                .headers()
                .get("referer")
                .map(|v| v.to_str().unwrap_or(""));
            let cors_origin = match validate_protocol_request_origin(
                ctx.webview_label(),
                req_origin,
                req_referer,
            ) {
                Ok(origin) => origin,
                Err(msg) => {
                    responder.respond(
                        tauri::http::Response::builder()
                            .status(403)
                            .header("Content-Type", "text/plain")
                            .header("Cache-Control", "private, no-store")
                            .body(msg.as_bytes().to_vec())
                            .unwrap_or_else(|_| tauri::http::Response::new(Vec::new())),
                    );
                    return;
                }
            };
            let cache = Arc::clone(&protocol_cache);
            let root_lock = Arc::clone(&protocol_root);
            let immich = Arc::clone(&protocol_immich);

            let build_res =
                move |status: u16, mime: &str, body: Vec<u8>, cache_header: Option<&str>| {
                    let mut b = tauri::http::Response::builder()
                        .status(status)
                        .header("Content-Type", mime);
                    if let Some(origin) = cors_origin {
                        b = b
                            .header("Access-Control-Allow-Origin", origin)
                            .header("Vary", "Origin");
                    }
                    if let Some(cc) = cache_header {
                        b = b.header("Cache-Control", cc);
                    }
                    b.body(body)
                        .unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
                };

            let Some(proto_req) = decode_protocol_request(&uri) else {
                responder.respond(build_res(
                    400,
                    "text/plain",
                    b"Invalid rapidselect URI".to_vec(),
                    Some("private, no-store"),
                ));
                return;
            };

            match proto_req {
                ProtocolRequest::Immich { kind, asset_id } => {
                    if !immich.is_asset_allowed(&asset_id) {
                        responder.respond(build_res(
                            403,
                            "text/plain",
                            b"Immich asset outside active scope".to_vec(),
                            Some("private, no-store"),
                        ));
                        return;
                    }

                    // Immich serves two sizes (`thumbnail` for strip & grid, `preview` for loupe).
                    // Sharing RAM cache between Strip and Thumb halves Immich network requests,
                    // while `private, no-store` prevents WebView from serving stale images across
                    // refreshes or server changes (RS-046).
                    let cache_kind = match kind {
                        ProtocolKind::Preview => ProtocolKind::Preview,
                        ProtocolKind::Strip | ProtocolKind::Thumb => ProtocolKind::Strip,
                    };
                    let immich_size = match kind {
                        ProtocolKind::Preview => "preview",
                        ProtocolKind::Strip | ProtocolKind::Thumb => "thumbnail",
                    };

                    tauri::async_runtime::spawn(async move {
                        if let Some(hit) = immich
                            .try_get_cached_image(&cache, cache_kind, &asset_id)
                            .await
                        {
                            let mime = hit.mime;
                            responder.respond(build_res(
                                200,
                                mime,
                                hit.into_bytes(),
                                Some("private, no-store"),
                            ));
                            return;
                        }

                        let _permit = match kind {
                            ProtocolKind::Strip => {
                                cache.strip_sem.clone().acquire_owned().await.ok()
                            }
                            ProtocolKind::Thumb => {
                                cache.thumb_sem.clone().acquire_owned().await.ok()
                            }
                            ProtocolKind::Preview => {
                                cache.preview_sem.clone().acquire_owned().await.ok()
                            }
                        };
                        let response = match immich
                            .fetch_image_cached(&cache, cache_kind, &asset_id, immich_size)
                            .await
                        {
                            Ok(img) => {
                                let mime = img.mime;
                                build_res(200, mime, img.into_bytes(), Some("private, no-store"))
                            }
                            Err(e) if e == "Immich session unavailable" => build_res(
                                503,
                                "text/plain",
                                e.into_bytes(),
                                Some("private, no-store"),
                            ),
                            Err(e)
                                if e.contains("outside active scope")
                                    || e.contains("no longer in active scope") =>
                            {
                                build_res(
                                    403,
                                    "text/plain",
                                    e.into_bytes(),
                                    Some("private, no-store"),
                                )
                            }
                            Err(e) => build_res(
                                404,
                                "text/plain",
                                e.into_bytes(),
                                Some("private, no-store"),
                            ),
                        };
                        responder.respond(response);
                    });
                }
                ProtocolRequest::Local { kind, path } => {
                    // Enforce regular non-symlink media file strictly inside active folder and
                    // pass canonicalized paths into the worker with re-verification (RS-010)
                    let validated = root_lock
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .and_then(|root| canonicalize_clean(&root).ok())
                        .and_then(|canon_root| {
                            if !path_utils::is_regular_non_symlink(&path) {
                                return None;
                            }
                            let canon_path = canonicalize_clean(&path).ok()?;
                            if !canon_path.starts_with(&canon_root)
                                || !path_utils::is_regular_non_symlink(&canon_path)
                                || !is_supported_media_path(&canon_path)
                            {
                                return None;
                            }
                            Some((canon_root, canon_path))
                        });
                    let Some((canon_root, canon_path)) = validated else {
                        responder.respond(build_res(
                            403,
                            "text/plain",
                            b"Path outside active folder".to_vec(),
                            Some("private, no-store"),
                        ));
                        return;
                    };

                    let path_str = canon_path.to_string_lossy().into_owned();

                    // Instant O(1) RAM cache hit -> respond immediately without touching worker queue.
                    // Uses versioned local key and `private, no-store` so WebView never serves
                    // stale images after external file edits, deletions, or folder switches (RS-053).
                    if let Some(hit) = cache.try_get_cached_local(kind, &canon_path) {
                        let mime = hit.mime;
                        responder.respond(build_res(
                            200,
                            mime,
                            hit.into_bytes(),
                            Some("private, no-store"),
                        ));
                        return;
                    }

                    let expected_gen = cache.current_generation();
                    let root_lock_worker = Arc::clone(&root_lock);
                    tauri::async_runtime::spawn(async move {
                        let _permit = match kind {
                            ProtocolKind::Strip => {
                                cache.strip_sem.clone().acquire_owned().await.ok()
                            }
                            ProtocolKind::Thumb => {
                                cache.thumb_sem.clone().acquire_owned().await.ok()
                            }
                            ProtocolKind::Preview => {
                                cache.preview_sem.clone().acquire_owned().await.ok()
                            }
                        };

                        if cache.current_generation() != expected_gen {
                            responder.respond(build_res(
                                409,
                                "text/plain",
                                b"Folder changed before preview decode".to_vec(),
                                Some("private, no-store"),
                            ));
                            return;
                        }

                        let cache_inner = Arc::clone(&cache);
                        let result =
                            tauri::async_runtime::spawn_blocking(move || {
                                if cache_inner.current_generation() != expected_gen {
                                    return Err(anyhow::anyhow!(
                                        "Preview cache invalidated before decode"
                                    ));
                                }
                                // Re-verify against the LIVE active root (not a stale pre-spawn
                                // snapshot) so queued tasks from an old folder cannot decode or
                                // repopulate the cache after switching folders (RS-010, RS-053).
                                let live_root = root_lock_worker
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.clone())
                                    .and_then(|r| canonicalize_clean(&r).ok())
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("Active folder is no longer open")
                                    })?;
                                if live_root != canon_root
                                    || !path_utils::is_regular_non_symlink(&canon_path)
                                    || !canonicalize_clean(&canon_path)
                                        .is_ok_and(|c| c.starts_with(&live_root))
                                {
                                    return Err(anyhow::anyhow!(
                                        "Path became invalid or escaped active folder"
                                    ));
                                }
                                match kind {
                                    ProtocolKind::Strip => cache_inner
                                        .get_strip_for_generation(&path_str, expected_gen),
                                    ProtocolKind::Thumb => cache_inner
                                        .get_thumb_for_generation(&path_str, expected_gen),
                                    ProtocolKind::Preview => cache_inner
                                        .get_preview_for_generation(&path_str, expected_gen),
                                }
                            })
                            .await;

                        let response = match result {
                            Ok(Ok(img)) => {
                                let mime = img.mime;
                                build_res(200, mime, img.into_bytes(), Some("private, no-store"))
                            }
                            Ok(Err(e)) => build_res(
                                404,
                                "text/plain",
                                e.to_string().into_bytes(),
                                Some("private, no-store"),
                            ),
                            Err(e) => build_res(
                                500,
                                "text/plain",
                                e.to_string().into_bytes(),
                                Some("private, no-store"),
                            ),
                        };
                        responder.respond(response);
                    });
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_initial_folder,
            get_settings,
            update_settings,
            record_folder_position,
            toggle_fullscreen,
            immich_commands::get_immich_status,
            immich_commands::save_immich_config,
            immich_commands::clear_immich_api_key,
            immich_commands::test_immich_connection,
            immich_commands::immich_list_albums,
            immich_commands::immich_list_timeline,
            immich_commands::open_immich_source,
            immich_commands::immich_create_album,
            immich_commands::immich_add_to_album,
            immich_commands::immich_remove_from_album,
            check_rapidraw,
            open_in_rapidraw,
            scan_folder,
            project_shots,
            prefetch_previews,
            get_exif_info,
            set_flag,
            set_rating,
            set_color_label,
            batch_process_picked,
            resolve_trash_targets,
            trash_files,
            series_commands::get_series_presets,
            series_commands::set_series_config,
            series_commands::analyze_series,
            series_commands::confirm_series,
            series_commands::dissolve_series,
            series_commands::refresh_confirmed_series,
            series_commands::split_series_at,
            series_commands::merge_series_pair,
        ])
        .run(tauri::generate_context!())
        .expect("error while running RapidSelect");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn is_path_within_root_blocks_sibling_prefix_and_missing_paths() {
        let base = std::env::temp_dir().join(format!(
            "rapidselect_root_check_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let root_dir = base.join("album");
        let nested_dir = root_dir.join("day1");
        let sibling_dir = base.join("album_other");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::create_dir_all(&sibling_dir).unwrap();

        let inside_file = nested_dir.join("DSC0001.ARW");
        let sibling_file = sibling_dir.join("DSC0002.ARW");
        let missing_file = root_dir.join("missing.ARW");
        fs::write(&inside_file, b"x").unwrap();
        fs::write(&sibling_file, b"x").unwrap();

        let canon_root = canonicalize_or_self(&root_dir);
        assert!(is_path_within_root(&inside_file, &canon_root));
        assert!(is_path_within_root(&root_dir, &canon_root));
        assert!(
            !is_path_within_root(&sibling_file, &canon_root),
            "sibling folder sharing string prefix must be rejected"
        );
        assert!(
            !is_path_within_root(&missing_file, &canon_root),
            "non-existent path cannot be canonicalized and must be rejected"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn allowed_cors_origin_allows_only_known_webview_origins() {
        assert_eq!(
            allowed_cors_origin(Some("http://localhost:1420")),
            Some("http://localhost:1420")
        );
        assert_eq!(
            allowed_cors_origin(Some("tauri://localhost")),
            Some("tauri://localhost")
        );
        assert_eq!(allowed_cors_origin(Some("https://evil.example")), None);
        assert_eq!(
            allowed_cors_origin(Some("http://localhost:1420.evil.com")),
            None
        );
        assert_eq!(allowed_cors_origin(None), None);
    }

    #[test]
    fn validate_protocol_request_origin_enforces_origin_and_referer_strictly() {
        // Valid explicit Origins from main webview -> allowed and echoed for ACAO
        assert_eq!(
            validate_protocol_request_origin("main", Some("http://localhost:1420"), None),
            Ok(Some("http://localhost:1420"))
        );
        assert_eq!(
            validate_protocol_request_origin("main", Some("http://127.0.0.1:1420"), None),
            Ok(Some("http://127.0.0.1:1420"))
        );
        assert_eq!(
            validate_protocol_request_origin("main", Some("tauri://localhost"), None),
            Ok(Some("tauri://localhost"))
        );
        assert_eq!(
            validate_protocol_request_origin("main", Some("http://tauri.localhost"), None),
            Ok(Some("http://tauri.localhost"))
        );
        assert_eq!(
            validate_protocol_request_origin("main", Some("https://tauri.localhost"), None),
            Ok(Some("https://tauri.localhost"))
        );

        // Non-main webview -> always rejected even with valid Origin or absent headers
        assert!(
            validate_protocol_request_origin("popup", Some("tauri://localhost"), None).is_err()
        );
        assert!(validate_protocol_request_origin("popup", None, None).is_err());

        // Unauthorized explicit Origin -> rejected even if Referer is valid
        assert!(
            validate_protocol_request_origin(
                "main",
                Some("https://evil.example"),
                Some("tauri://localhost/index.html")
            )
            .is_err()
        );
        assert!(
            validate_protocol_request_origin("main", Some("http://localhost:1420.evil.com"), None)
                .is_err()
        );
        assert!(validate_protocol_request_origin("main", Some("null"), None).is_err());
        assert!(validate_protocol_request_origin("main", Some(""), None).is_err());

        // Missing both Origin and Referer on main webview (production WebKitGTK/WKWebView
        // no-cors <img> from tauri://localhost/) -> allowed strictly WITHOUT ACAO
        assert_eq!(
            validate_protocol_request_origin("main", None, None),
            Ok(None)
        );

        // Missing Origin + valid Referer (non-CORS <img> loads) -> allowed without ACAO
        assert_eq!(
            validate_protocol_request_origin("main", None, Some("tauri://localhost/")),
            Ok(None)
        );
        assert_eq!(
            validate_protocol_request_origin(
                "main",
                None,
                Some("http://localhost:1420/index.html")
            ),
            Ok(None)
        );
        assert_eq!(
            validate_protocol_request_origin("main", None, Some("https://tauri.localhost/gallery")),
            Ok(None)
        );
        assert_eq!(
            validate_protocol_request_origin("main", None, Some("http://tauri.localhost:80/")),
            Ok(None)
        );

        // Missing Origin + evil or malformed Referer -> rejected
        assert!(
            validate_protocol_request_origin("main", None, Some("https://evil.example/")).is_err()
        );
        assert!(
            validate_protocol_request_origin("main", None, Some("http://localhost:1420.evil.com/"))
                .is_err()
        );
        assert!(
            validate_protocol_request_origin(
                "main",
                None,
                Some("http://user:pass@localhost:1420/")
            )
            .is_err()
        );
        assert!(validate_protocol_request_origin("main", None, Some("not-a-url")).is_err());
        assert!(validate_protocol_request_origin("main", None, Some("")).is_err());
    }

    #[test]
    fn is_supported_media_path_matches_raw_and_standard_case_insensitively() {
        assert!(is_supported_media_path(Path::new("/photos/DSC0001.ARW")));
        assert!(is_supported_media_path(Path::new("/photos/DSC0001.cr3")));
        assert!(is_supported_media_path(Path::new("/photos/photo.JpEg")));
        assert!(!is_supported_media_path(Path::new(
            "/photos/photo.ARW.rrdata"
        )));
        assert!(!is_supported_media_path(Path::new("/photos/notes.txt")));
        assert!(!is_supported_media_path(Path::new("/photos/no_extension")));
    }

    #[test]
    fn validate_media_paths_rejects_directories_symlinks_and_case_distinct_outside_root() {
        let base = std::env::temp_dir().join(format!(
            "rapidselect_media_validate_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let root_dir = base.join("Album");
        let outside_case_dir = base.join("album");
        fs::create_dir_all(&root_dir).unwrap();
        fs::create_dir_all(&outside_case_dir).unwrap();

        let valid_img = root_dir.join("DSC0001.ARW");
        let dir_as_img = root_dir.join("Fake.ARW");
        let outside_img = outside_case_dir.join("DSC0002.ARW");
        fs::write(&valid_img, b"raw").unwrap();
        fs::create_dir(&dir_as_img).unwrap();
        fs::write(&outside_img, b"outside").unwrap();

        let active_root = Arc::new(Mutex::new(Some(canonicalize_or_self(&root_dir))));

        // Valid regular image inside root succeeds and returns canonical PathBuf
        let (_, validated) = validate_media_paths_in_active_root(
            &[valid_img.to_string_lossy().into_owned()],
            &active_root,
        )
        .unwrap();
        assert_eq!(validated.len(), 1);
        assert_eq!(validated[0], canonicalize_clean(&valid_img).unwrap());

        // Directory disguised with .ARW extension must be rejected (RS-010)
        assert!(
            validate_media_paths_in_active_root(
                &[dir_as_img.to_string_lossy().into_owned()],
                &active_root,
            )
            .is_err()
        );

        // Case-distinct outside folder (/base/album vs /base/Album) must be rejected on
        // case-sensitive filesystems without failing on default case-insensitive macOS APFS (RS-006)
        if canonicalize_clean(&root_dir).unwrap() != canonicalize_clean(&outside_case_dir).unwrap()
        {
            assert!(
                validate_media_paths_in_active_root(
                    &[outside_img.to_string_lossy().into_owned()],
                    &active_root,
                )
                .is_err()
            );
        }

        // Symlink inside root pointing outside must be rejected (RS-010)
        #[cfg(unix)]
        {
            let link_img = root_dir.join("linked.ARW");
            std::os::unix::fs::symlink(&outside_img, &link_img).unwrap();
            assert!(
                validate_media_paths_in_active_root(
                    &[link_img.to_string_lossy().into_owned()],
                    &active_root,
                )
                .is_err()
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn update_settings_transactional_does_not_mutate_memory_on_persist_failure() {
        let mut initial = AppSettings {
            theme: "dark".to_string(),
            auto_advance: false,
            ..AppSettings::default()
        };
        initial.touch_recent_folder("/photos/existing", Some("IMG_0001".to_string()));
        let settings_lock = Mutex::new(initial);

        let incoming = AppSettings {
            theme: "light".to_string(),
            auto_advance: true,
            // Empty recent_folders should preserve existing recent_folders during merge
            recent_folders: Vec::new(),
            ..AppSettings::default()
        };

        let err = update_settings_transactional(&settings_lock, incoming.clone(), |_| {
            Err("disk full".to_string())
        })
        .unwrap_err();
        assert_eq!(err, "disk full");

        // In-memory state must remain completely untouched after failed persist
        {
            let guard = settings_lock.lock().unwrap();
            assert_eq!(guard.theme, "dark");
            assert!(!guard.auto_advance);
            assert_eq!(guard.recent_folders.len(), 1);
            assert_eq!(guard.recent_folders[0].path, "/photos/existing");
        }

        // Subsequent successful persist updates memory and preserves recent_folders
        let mut persisted_snapshot = None;
        let saved = update_settings_transactional(&settings_lock, incoming, |s| {
            persisted_snapshot = Some(s.clone());
            Ok(())
        })
        .unwrap();

        assert_eq!(saved.theme, "light");
        assert!(saved.auto_advance);
        assert_eq!(saved.recent_folders.len(), 1);
        assert_eq!(saved.recent_folders[0].path, "/photos/existing");
        let snapshot = persisted_snapshot.unwrap();
        assert_eq!(snapshot.recent_folders.len(), 1);
        let guard = settings_lock.lock().unwrap();
        assert_eq!(guard.theme, "light");
        assert!(guard.auto_advance);
    }

    #[test]
    fn mutate_local_sidecars_batch_preserves_raw_shared_xmp_and_rolls_back_on_malformed_xmp() {
        let base = std::env::temp_dir().join(format!(
            "rapidselect_pair_xmp_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&base).unwrap();
        let canon_root = canonicalize_clean(&base).unwrap();

        let raw_path = canon_root.join("DSC0100.ARW");
        let jpg_path = canon_root.join("DSC0100.JPG");
        fs::write(&raw_path, b"raw").unwrap();
        fs::write(&jpg_path, b"jpg").unwrap();

        sidecar::update_rating(&raw_path, 5).unwrap();
        sidecar::update_rating(&jpg_path, 2).unwrap();

        let shared_xmp = sidecar::xmp::get_xmp_path(&raw_path);
        let raw_dt_xmp = sidecar::xmp::get_darktable_xmp_path(&raw_path);
        let initial_raw_summary = sidecar::rrdata::try_load_sidecar_summary(&raw_path).unwrap();
        sidecar::xmp::sync_summary_to_specific_xmp_paths(
            &raw_path,
            &[raw_dt_xmp.clone(), shared_xmp.clone()],
            &initial_raw_summary,
        )
        .unwrap();
        assert!(shared_xmp.exists());
        assert!(raw_dt_xmp.exists());

        let raw_str = raw_path.to_string_lossy().into_owned();
        let jpg_str = jpg_path.to_string_lossy().into_owned();

        // 1. Mutating [RAW, JPG] with enable_xmp = true keeps authoritative RAW summary in
        //    both `<stem>.xmp` and `<raw>.ARW.xmp`, while JPG keeps its own `.rrdata` rating.
        let batch = mutate_local_sidecars_batch(
            vec![
                (raw_str.clone(), raw_path.clone()),
                (jpg_str.clone(), jpg_path.clone()),
            ],
            &canon_root,
            true,
            |meta| {
                meta.flag = Some(ImageFlag::Pick);
            },
        );
        assert!(
            batch.failed.is_empty() && batch.errors.is_empty(),
            "unexpected batch errors: {:?}",
            batch.errors
        );
        assert_eq!(batch.succeeded.len(), 2);

        let shared_summary =
            sidecar::xmp::parse_xmp_summary(&fs::read_to_string(&shared_xmp).unwrap());
        assert_eq!(shared_summary.rating, 5);
        assert_eq!(shared_summary.flag, Some(ImageFlag::Pick));

        let raw_dt_summary =
            sidecar::xmp::parse_xmp_summary(&fs::read_to_string(&raw_dt_xmp).unwrap());
        assert_eq!(raw_dt_summary.rating, 5);
        assert_eq!(raw_dt_summary.flag, Some(ImageFlag::Pick));

        let jpg_rrdata_summary = sidecar::rrdata::try_load_sidecar_summary(&jpg_path).unwrap();
        assert_eq!(jpg_rrdata_summary.rating, 2);
        assert_eq!(jpg_rrdata_summary.flag, Some(ImageFlag::Pick));

        // 2. When `<stem>.xmp` is malformed XML, mutating `[RAW]` fails and leaves BOTH
        //    `DSC0100.ARW.rrdata` AND `DSC0100.ARW.xmp` completely unchanged.
        let raw_dt_before = fs::read_to_string(&raw_dt_xmp).unwrap();
        let malformed_xml = "<x:xmpmeta><rdf:RDF><unclosed";
        fs::write(&shared_xmp, malformed_xml).unwrap();

        let err_batch = mutate_local_sidecars_batch(
            vec![(raw_str.clone(), raw_path.clone())],
            &canon_root,
            true,
            |meta| {
                meta.flag = Some(ImageFlag::Reject);
                meta.rating = 1;
            },
        );
        assert!(err_batch.succeeded.is_empty());
        assert_eq!(err_batch.failed, vec![raw_str]);
        assert!(!err_batch.errors.is_empty());

        let raw_rrdata_after = sidecar::rrdata::try_load_sidecar_summary(&raw_path).unwrap();
        assert_eq!(raw_rrdata_after.rating, 5);
        assert_eq!(raw_rrdata_after.flag, Some(ImageFlag::Pick));
        assert_eq!(
            fs::read_to_string(&raw_dt_xmp).unwrap(),
            raw_dt_before,
            "darktable XMP must remain untouched when sibling shared XMP fails"
        );
        assert_eq!(fs::read_to_string(&shared_xmp).unwrap(), malformed_xml);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn update_settings_transactional_preserves_immich_connection_settings() {
        let initial = AppSettings {
            theme: "dark".to_string(),
            immich_url: Some("https://photos.example.com".to_string()),
            immich_allow_invalid_certs: false,
            ..AppSettings::default()
        };
        let settings_lock = Mutex::new(initial);

        let untrusted_incoming = AppSettings {
            theme: "light".to_string(),
            immich_url: Some("http://unnormalized.evil.local/api/".to_string()),
            immich_allow_invalid_certs: true,
            ..AppSettings::default()
        };

        let mut persisted_snapshot = None;
        let saved = update_settings_transactional(&settings_lock, untrusted_incoming, |s| {
            persisted_snapshot = Some(s.clone());
            Ok(())
        })
        .unwrap();

        assert_eq!(saved.theme, "light");
        assert_eq!(
            saved.immich_url.as_deref(),
            Some("https://photos.example.com")
        );
        assert!(!saved.immich_allow_invalid_certs);

        let snapshot = persisted_snapshot.unwrap();
        assert_eq!(
            snapshot.immich_url.as_deref(),
            Some("https://photos.example.com")
        );
        assert!(!snapshot.immich_allow_invalid_certs);

        let guard = settings_lock.lock().unwrap();
        assert_eq!(
            guard.immich_url.as_deref(),
            Some("https://photos.example.com")
        );
        assert!(!guard.immich_allow_invalid_certs);
    }
}
