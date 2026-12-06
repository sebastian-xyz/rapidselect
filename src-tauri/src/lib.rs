pub mod integration;
pub mod path_utils;
pub mod preview;
pub mod scanner;
pub mod series;
pub mod settings;
pub mod sidecar;
pub mod watcher;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, State};

use crate::integration::batch_ops::{
    BatchAction, BatchResult, execute_batch_action, move_files_to_trash,
};
use crate::integration::immich::{
    ImmichState, build_immich_shots, commands as immich_commands, immich_path, map_immich_exif,
    mutate_immich_metadata, parse_immich_path,
};
use crate::integration::rapidraw::{RapidRawDetection, detect_rapidraw, launch_rapidraw};
use crate::path_utils::{canonicalize_clean, canonicalize_or_self};
use crate::preview::{
    ExifInfo, PreviewCache, ProtocolKind, ProtocolRequest, decode_protocol_request, read_image_exif,
};
use crate::scanner::{FolderScanResult, Shot, SortBy, ViewMode, classify_extension};
use crate::series::config::SeriesConfig;
use crate::series::{SeriesState, commands as series_commands};
use crate::settings::{AppSettings, load_settings, save_settings};
use crate::sidecar::{
    ImageFlag, ImageMetadata, SidecarSummary, set_color_label as apply_color_label,
};
use crate::watcher::FolderWatcher;

const ALLOWED_ORIGINS: &[&str] = &[
    "http://localhost:1420",
    "http://127.0.0.1:1420",
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanFolderResponse {
    folder_path: String,
    shots: Vec<Shot>,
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
}

fn is_path_within_root(candidate: &Path, root: &Path) -> bool {
    let Ok(canon) = canonicalize_clean(candidate) else {
        return false;
    };
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        let c_comps: Vec<String> = canon
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        let r_comps: Vec<String> = root
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        c_comps.len() >= r_comps.len() && c_comps[..r_comps.len()] == r_comps[..]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        canon.starts_with(root)
    }
}

fn is_supported_media_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| classify_extension(ext).is_some())
}

fn validate_media_paths_in_active_root(
    paths: &[String],
    active_root: &Arc<Mutex<Option<PathBuf>>>,
) -> Result<PathBuf, String> {
    let root = active_root
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "No folder open.".to_string())?;

    for p in paths {
        let candidate = Path::new(p);
        if !is_path_within_root(candidate, &root) {
            return Err(format!("Access denied outside the opened folder: {p}"));
        }
        if !is_supported_media_path(candidate) {
            return Err(format!("Unsupported image format: {p}"));
        }
    }
    Ok(root)
}

fn allowed_cors_origin(request_origin: Option<&str>) -> Option<&'static str> {
    let origin = request_origin?;
    ALLOWED_ORIGINS.iter().copied().find(|&o| o == origin)
}

#[tauri::command]
fn get_initial_folder(state: State<'_, AppState>) -> Option<String> {
    state.initial_folder.lock().ok().and_then(|g| g.clone())
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> AppSettings {
    state.settings.lock().map(|g| g.clone()).unwrap_or_default()
}

#[tauri::command]
fn update_settings(
    settings: AppSettings,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<AppSettings, String> {
    let merged = if let Ok(mut guard) = state.settings.lock() {
        let mut next = settings;
        if next.recent_folders.is_empty() && !guard.recent_folders.is_empty() {
            next.recent_folders = guard.recent_folders.clone();
        }
        *guard = next.clone();
        next
    } else {
        settings
    };
    save_settings(&merged).map_err(|e| e.to_string())?;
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
fn open_in_rapidraw(target_path: Option<String>, state: State<'_, AppState>) -> Result<(), String> {
    if let Some(ref p) = target_path {
        let target = Path::new(p);
        let in_active = state
            .active_root
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .is_some_and(|root| is_path_within_root(target, &root));
        let in_batch = state
            .last_batch_target
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .is_some_and(|root| is_path_within_root(target, &root));

        if (!in_active && !in_batch) || (!target.is_dir() && !is_supported_media_path(target)) {
            return Err("Path is outside the opened folder.".to_string());
        }
    }

    let custom = state
        .settings
        .lock()
        .ok()
        .and_then(|s| s.rapidraw_command.clone());
    launch_rapidraw(target_path.as_deref(), custom.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
async fn scan_folder(
    folder_path: String,
    view_mode: ViewMode,
    sort_by: SortBy,
    recursive: bool,
    clear_cache: Option<bool>,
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
    let scan_root = canon_root.clone();
    let watch_path = canon_root.clone();

    let scan = tokio::task::spawn_blocking(move || scanner::scan_folder(&scan_root, recursive))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    // Only clear cache after the new folder was scanned successfully
    state.series.cancel_active();
    state.immich.clear_active_listing();
    if clear_cache.unwrap_or(true) {
        state.preview_cache.clear();
    }

    let shots = scanner::pairing::build_shots(&scan.files, &scan.sidecars, view_mode, sort_by);
    let canon_str = canon_root.to_string_lossy().into_owned();
    if let Ok(mut guard) = state.active_root.lock() {
        *guard = Some(canon_root);
    }
    if let Ok(mut guard) = state.last_scan.lock() {
        *guard = Some(scan);
    }

    state.watcher.watch(
        app_handle,
        &watch_path,
        recursive,
        Arc::clone(&state.last_scan),
    );

    Ok(ScanFolderResponse {
        folder_path: canon_str,
        shots,
    })
}

#[tauri::command]
fn project_shots(
    view_mode: ViewMode,
    sort_by: SortBy,
    state: State<'_, AppState>,
) -> Result<Vec<Shot>, String> {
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
        if let Some(root) = root {
            let safe_paths: Vec<String> = local_candidates
                .into_iter()
                .filter(|p| {
                    let candidate = Path::new(p);
                    is_path_within_root(candidate, &root) && is_supported_media_path(candidate)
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
        let asset = session.client.asset(asset_id).await?;
        let mapped = map_immich_exif(asset.exif_info.as_ref());
        state.immich.with_listing_mut(|opt| {
            if let Some(l) = opt {
                l.assets_by_id.insert(asset_id.to_string(), asset);
            }
        });
        return Ok(mapped);
    }

    validate_media_paths_in_active_root(std::slice::from_ref(&path), &state.active_root)?;
    let p = PathBuf::from(path);
    tokio::task::spawn_blocking(move || read_image_exif(&p))
        .await
        .map_err(|e| e.to_string())
}

pub(crate) async fn mutate_sidecars_inner<F>(
    paths: Vec<String>,
    state: &AppState,
    mutate: F,
) -> Result<Vec<(String, SidecarSummary)>, String>
where
    F: Fn(&mut ImageMetadata) + Send + Sync + 'static,
{
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    if paths.iter().all(|p| parse_immich_path(p).is_some()) {
        return mutate_immich_metadata(&state.immich, paths, mutate).await;
    }

    validate_media_paths_in_active_root(&paths, &state.active_root)?;
    let enable_xmp = state
        .settings
        .lock()
        .map(|s| s.enable_xmp_sync)
        .unwrap_or(false);
    for p in &paths {
        state.watcher.mark_self_write(Path::new(p));
    }

    let results = tokio::task::spawn_blocking(move || {
        let mut out = Vec::with_capacity(paths.len());
        for p in paths {
            let path_ref = Path::new(&p);
            let summary = sidecar::update_sidecar(path_ref, |meta| mutate(meta))?;
            if enable_xmp {
                sidecar::sync_summary_to_xmp(path_ref, &summary)?;
            }
            out.push((p, summary));
        }
        Ok::<_, anyhow::Error>(out)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if let Ok(mut guard) = state.last_scan.lock()
        && let Some(scan) = guard.as_mut()
    {
        for (p, s) in &results {
            scan.sidecars.insert(p.clone(), s.clone());
        }
    }

    Ok(results)
}

async fn mutate_sidecars<F>(
    paths: Vec<String>,
    state: State<'_, AppState>,
    mutate: F,
) -> Result<Vec<(String, SidecarSummary)>, String>
where
    F: Fn(&mut ImageMetadata) + Send + Sync + 'static,
{
    mutate_sidecars_inner(paths, &state, mutate).await
}

#[tauri::command]
async fn set_flag(
    paths: Vec<String>,
    flag: Option<ImageFlag>,
    state: State<'_, AppState>,
) -> Result<Vec<(String, SidecarSummary)>, String> {
    mutate_sidecars(paths, state, move |meta| {
        meta.flag = flag;
    })
    .await
}

#[tauri::command]
async fn set_rating(
    paths: Vec<String>,
    rating: u8,
    state: State<'_, AppState>,
) -> Result<Vec<(String, SidecarSummary)>, String> {
    mutate_sidecars(paths, state, move |meta| {
        meta.rating = rating.min(5);
    })
    .await
}

#[tauri::command]
async fn set_color_label(
    paths: Vec<String>,
    color: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<(String, SidecarSummary)>, String> {
    mutate_sidecars(paths, state, move |meta| {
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
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<BatchResult, String> {
    let base_root = validate_media_paths_in_active_root(&paths, &state.active_root)?;
    if action == BatchAction::Move {
        for p in &paths {
            state.watcher.mark_self_write(Path::new(p));
        }
    }

    let moved_candidates = if action == BatchAction::Move {
        Some(paths.clone())
    } else {
        None
    };

    let res = tokio::task::spawn_blocking(move || {
        execute_batch_action(&base_root, &paths, &target_dir, action, include_sidecars)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if let Some(moved) = moved_candidates {
        state.preview_cache.evict(&moved);
        state.series.remove_paths(&app_handle, &moved);
    }

    if let Ok(mut guard) = state.last_batch_target.lock() {
        *guard = canonicalize_clean(Path::new(&res.target_dir)).ok();
    }
    Ok(res)
}

#[tauri::command]
async fn trash_files(
    paths: Vec<String>,
    app_handle: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    if paths.iter().all(|p| parse_immich_path(p).is_some()) {
        let session = state
            .immich
            .current_session()
            .await
            .ok_or_else(|| "No active Immich connection.".to_string())?;

        let requested_set: std::collections::HashSet<&str> =
            paths.iter().map(String::as_str).collect();
        let mut ids_to_trash: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();

        for p in &paths {
            let id =
                parse_immich_path(p).ok_or_else(|| format!("Invalid Immich asset path: {p}"))?;
            if !state.immich.is_active_listing_asset(id) {
                return Err("Immich asset is outside the active view.".to_string());
            }
            if seen.insert(id.to_string()) {
                ids_to_trash.push(id.to_string());
            }

            // Include full stack members when trashing a primary stacked asset (matches RapidRAW trash.rs)
            let stack_members = state.immich.with_listing(|opt| {
                opt.and_then(|l| {
                    l.entries
                        .iter()
                        .find(|e| e.source.path == *p)
                        .filter(|e| {
                            e.companion_std
                                .as_ref()
                                .is_none_or(|c| requested_set.contains(c.path.as_str()))
                        })
                        .map(|e| e.stack_member_ids.clone())
                })
                .unwrap_or_default()
            });
            for mid in stack_members {
                if seen.insert(mid.clone()) {
                    ids_to_trash.push(mid);
                }
            }
        }

        session.client.trash_assets(&ids_to_trash).await?;

        let trashed_id_set: std::collections::HashSet<String> =
            ids_to_trash.iter().cloned().collect();
        let evict_keys: Vec<String> = ids_to_trash
            .iter()
            .map(|id| format!("immich::{id}"))
            .collect();
        state.preview_cache.evict(&evict_keys);

        state.immich.with_listing_mut(|opt| {
            if let Some(l) = opt {
                for id in &ids_to_trash {
                    l.assets_by_id.remove(id);
                    l.sidecars.remove(&immich_path(id));
                }
                l.entries.retain_mut(|e| {
                    let source_trashed = parse_immich_path(&e.source.path)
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
                    true
                });
            }
        });

        state.immich.prune_allowed_assets(&trashed_id_set);
        state.series.remove_paths(&app_handle, &paths);

        return Ok(paths);
    }

    validate_media_paths_in_active_root(&paths, &state.active_root)?;
    for p in &paths {
        state.watcher.mark_self_write(Path::new(p));
    }

    let deleted = tokio::task::spawn_blocking(move || move_files_to_trash(&paths))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    if let Ok(mut guard) = state.last_scan.lock()
        && let Some(scan) = guard.as_mut()
    {
        scan.files.retain(|f| !deleted.contains(&f.path));
        for p in &deleted {
            scan.sidecars.remove(p);
        }
    }
    state.preview_cache.evict(&deleted);
    state.series.remove_paths(&app_handle, &deleted);

    Ok(deleted)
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
        })
        .register_asynchronous_uri_scheme_protocol(
            "rapidselect",
            move |_ctx, request, responder| {
                let uri = request.uri().to_string();
                let req_origin = request
                    .headers()
                    .get("origin")
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                let cors_origin = allowed_cors_origin(req_origin.as_deref());
                let cache = Arc::clone(&protocol_cache);
                let root_lock = Arc::clone(&protocol_root);
                let immich = Arc::clone(&protocol_immich);

                let build_res = move |status: u16, mime: &str, body: Vec<u8>, cache_ctrl: bool| {
                    let mut b = tauri::http::Response::builder()
                        .status(status)
                        .header("Content-Type", mime);
                    if let Some(origin) = cors_origin {
                        b = b
                            .header("Access-Control-Allow-Origin", origin)
                            .header("Vary", "Origin");
                    }
                    if cache_ctrl {
                        b = b.header("Cache-Control", "public, max-age=3600");
                    }
                    b.body(body)
                        .unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
                };

                let Some(proto_req) = decode_protocol_request(&uri) else {
                    responder.respond(build_res(
                        400,
                        "text/plain",
                        b"Invalid rapidselect URI".to_vec(),
                        false,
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
                                false,
                            ));
                            return;
                        }

                        // Immich serves two sizes (`thumbnail` for strip & grid, `preview` for loupe).
                        // Sharing RAM cache between Strip and Thumb halves Immich network requests!
                        let cache_kind = match kind {
                            ProtocolKind::Preview => ProtocolKind::Preview,
                            ProtocolKind::Strip | ProtocolKind::Thumb => ProtocolKind::Strip,
                        };
                        let cache_key = format!("immich::{asset_id}");
                        if let Some(hit) = cache.try_get_cached(cache_kind, &cache_key) {
                            responder.respond(build_res(200, hit.mime, (*hit.bytes).clone(), true));
                            return;
                        }

                        let immich_size = match kind {
                            ProtocolKind::Preview => "preview",
                            ProtocolKind::Strip | ProtocolKind::Thumb => "thumbnail",
                        };

                        tauri::async_runtime::spawn(async move {
                            let _permit = match kind {
                                ProtocolKind::Strip => {
                                    cache.strip_sem.clone().acquire_owned().await.ok()
                                }
                                ProtocolKind::Thumb => {
                                    cache.thumb_sem.clone().acquire_owned().await.ok()
                                }
                                ProtocolKind::Preview => None,
                            };
                            let response = match immich
                                .fetch_image_cached(&cache, cache_kind, &asset_id, immich_size)
                                .await
                            {
                                Ok(img) => build_res(200, img.mime, (*img.bytes).clone(), true),
                                Err(e) if e == "Immich session unavailable" => {
                                    build_res(503, "text/plain", e.into_bytes(), false)
                                }
                                Err(e) => build_res(404, "text/plain", e.into_bytes(), false),
                            };
                            responder.respond(response);
                        });
                    }
                    ProtocolRequest::Local { kind, path } => {
                        // Enforce active folder scope + supported image extension (defense in depth)
                        let allowed = is_supported_media_path(&path)
                            && root_lock
                                .lock()
                                .ok()
                                .and_then(|g| g.clone())
                                .is_some_and(|root| is_path_within_root(&path, &root));
                        if !allowed {
                            responder.respond(build_res(
                                403,
                                "text/plain",
                                b"Path outside active folder".to_vec(),
                                false,
                            ));
                            return;
                        }

                        let path_str = path.to_string_lossy().into_owned();

                        // Instant O(1) RAM cache hit -> respond immediately without touching worker queue
                        if let Some(hit) = cache.try_get_cached(kind, &path_str) {
                            responder.respond(build_res(200, hit.mime, (*hit.bytes).clone(), true));
                            return;
                        }

                        tauri::async_runtime::spawn(async move {
                            let _permit = match kind {
                                ProtocolKind::Strip => {
                                    cache.strip_sem.clone().acquire_owned().await.ok()
                                }
                                ProtocolKind::Thumb => {
                                    cache.thumb_sem.clone().acquire_owned().await.ok()
                                }
                                ProtocolKind::Preview => None,
                            };

                            let cache_inner = Arc::clone(&cache);
                            let result = tauri::async_runtime::spawn_blocking(move || match kind {
                                ProtocolKind::Strip => cache_inner.get_strip(&path_str),
                                ProtocolKind::Thumb => cache_inner.get_thumb(&path_str),
                                ProtocolKind::Preview => cache_inner.get_preview(&path_str),
                            })
                            .await;

                            let response = match result {
                                Ok(Ok(img)) => build_res(200, img.mime, (*img.bytes).clone(), true),
                                Ok(Err(e)) => {
                                    build_res(404, "text/plain", e.to_string().into_bytes(), false)
                                }
                                Err(e) => {
                                    build_res(500, "text/plain", e.to_string().into_bytes(), false)
                                }
                            };
                            responder.respond(response);
                        });
                    }
                }
            },
        )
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
}
