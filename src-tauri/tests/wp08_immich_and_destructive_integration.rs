//! WP-08 End-to-End Integration Tests (`RS-084` & `RS-085`):
//! - `RS-084`: Real-filesystem and mock-Immich destructive operation safety, symlink confinement,
//!   partial-failure reconciliation, mid-confirmation source-switch fencing, and stack validation.
//! - `RS-085`: Offline, deterministic HTTP/1.1 mock-Immich server end-to-end tests covering
//!   `ImmichClient`, `browse`, `sync`, `ImmichState`, and `SourceCoord`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rapidselect_lib::integration::batch_ops::{
    BatchAction, collect_paths_with_sidecars, execute_batch_action,
    move_files_to_trash_detailed_with,
};
use rapidselect_lib::integration::immich::{
    ImmichClient, ImmichSourceFilter, ImmichState, RAPIDRAW_METADATA_KEY, build_immich_shots,
    fetch_listing, immich_path, map_immich_exif, mutate_immich_metadata,
};
use rapidselect_lib::scanner::{SortBy, ViewMode};
use rapidselect_lib::settings::AppSettings;
use rapidselect_lib::sidecar::{
    ImageFlag, ImageMetadata, SidecarSummary, set_color_label, set_series_tag,
};
use rapidselect_lib::source_coord::SourceCoord;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

// ============================================================================
// Shared Offline Test Infrastructure (Temp Dirs, Isolated Env, Mock HTTP Server)
// ============================================================================

const TEST_API_KEY: &str = "wp08-mock-immich-api-key-9f2a";
const USER_ME: &str = "user-me-0001";
const USER_OTHER: &str = "user-other-9999";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Moves a real group of files into a test-owned isolated trash directory on disk (no OS Trash
/// side effects, no `std::env::set_var` UB, works identically on Linux, macOS, and Windows).
fn move_group_into_isolated_trash(trash_dir: &Path, group: &[PathBuf]) -> std::io::Result<()> {
    fs::create_dir_all(trash_dir)?;
    for src in group {
        let name = src
            .file_name()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing name"))?;
        let mut dst = trash_dir.join(name);
        let mut n = 1usize;
        while dst.exists() {
            dst = trash_dir.join(format!("{}.{n}", name.to_string_lossy()));
            n += 1;
        }
        fs::rename(src, dst)?;
    }
    Ok(())
}

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rapidselect_wp08_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn mock_asset_json(
    id: &str,
    file_name: &str,
    owner_id: &str,
    visibility: &str,
    created_at: &str,
    exif: Option<Value>,
) -> Value {
    let mut obj = json!({
        "id": id,
        "type": "IMAGE",
        "originalFileName": file_name,
        "originalPath": format!("/library/shoot/{file_name}"),
        "fileModifiedAt": created_at,
        "fileCreatedAt": created_at,
        "localDateTime": created_at,
        "createdAt": created_at,
        "isTrashed": false,
        "ownerId": owner_id,
        "visibility": visibility,
    });
    if let Some(exif_val) = exif {
        obj["exifInfo"] = exif_val;
    }
    obj
}

#[derive(Clone, Debug)]
struct MockMetadataRecord {
    value: Value,
    updated_at: String,
    etag: String,
}

#[derive(Clone, Debug)]
enum MockMetadataGetAction {
    ReturnCurrent,
    Return500(String),
    MutateCurrentAndReturn(MockMetadataRecord),
}

#[derive(Clone, Debug)]
enum MockMetadataPutAction {
    Accept,
    EnforceIfMatch,
    ReturnStatus(u16, String),
}

#[derive(Clone, Debug)]
enum MockRouteFault {
    Status500(String),
    MalformedJson,
}

struct MockImmichState {
    version: (u32, u32, u32),
    user: Value,
    albums: Vec<Value>,
    album_assets: HashMap<String, Vec<String>>,
    assets: Vec<Value>,
    stacks: Vec<Value>,
    metadata: HashMap<String, MockMetadataRecord>,
    metadata_get_script: HashMap<String, VecDeque<MockMetadataGetAction>>,
    metadata_put_script: HashMap<String, VecDeque<MockMetadataPutAction>>,
    album_bulk_add_override: Option<Vec<Value>>,
    album_bulk_remove_override: Option<Vec<Value>>,
    route_faults: HashMap<String, MockRouteFault>,
    delete_asset_requests: Vec<Vec<String>>,
    put_metadata_requests: Vec<(String, Option<String>, Value)>,
    metadata_get_barrier: Option<(String, Arc<Notify>, Arc<Notify>)>,
    update_counter: u64,
}

impl Default for MockImmichState {
    fn default() -> Self {
        Self {
            version: (2, 5, 1),
            user: json!({
                "id": USER_ME,
                "name": "WP08 Photographer",
                "email": "wp08@example.com"
            }),
            albums: Vec::new(),
            album_assets: HashMap::new(),
            assets: Vec::new(),
            stacks: Vec::new(),
            metadata: HashMap::new(),
            metadata_get_script: HashMap::new(),
            metadata_put_script: HashMap::new(),
            album_bulk_add_override: None,
            album_bulk_remove_override: None,
            route_faults: HashMap::new(),
            delete_asset_requests: Vec::new(),
            put_metadata_requests: Vec::new(),
            metadata_get_barrier: None,
            update_counter: 0,
        }
    }
}

struct MockHttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockHttpResponse {
    fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(value).expect("serialize mock json"),
        }
    }

    fn json_with_etag(status: u16, value: &Value, etag: &str) -> Self {
        Self {
            status,
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("ETag".to_string(), etag.to_string()),
            ],
            body: serde_json::to_vec(value).expect("serialize mock json"),
        }
    }

    fn text(status: u16, text: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: text.into().into_bytes(),
        }
    }

    fn malformed_json() -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: b"{not-valid-json".to_vec(),
        }
    }
}

struct MockImmichServer {
    base_url: String,
    state: Arc<Mutex<MockImmichState>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockImmichServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockImmichServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock immich listener");
        let addr = listener.local_addr().expect("mock listener local_addr");
        let state = Arc::new(Mutex::new(MockImmichState::default()));
        let state_bg = Arc::clone(&state);

        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let state_conn = Arc::clone(&state_bg);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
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

                    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_text.split("\r\n");
                    let req_line = lines.next().unwrap_or_default();
                    let mut req_parts = req_line.split_whitespace();
                    let method = req_parts.next().unwrap_or_default().to_string();
                    let raw_target = req_parts.next().unwrap_or_default().to_string();
                    let path = raw_target
                        .split('?')
                        .next()
                        .unwrap_or(&raw_target)
                        .to_string();

                    let mut headers = HashMap::new();
                    let mut content_len = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vt = v.trim().to_string();
                            if kl == "content-length" {
                                content_len = vt.parse().unwrap_or(0);
                            }
                            headers.insert(kl, vt);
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

                    // Optional deterministic barrier for mid-flight GET testing (drops mutex before await).
                    let barrier = {
                        let mut guard = state_conn.lock().unwrap();
                        if method == "GET"
                            && let Some((ref target_id, _, _)) = guard.metadata_get_barrier
                            && path == format!("/api/assets/{target_id}/metadata/rapidraw")
                        {
                            guard
                                .metadata_get_barrier
                                .take()
                                .map(|(_, entered, release)| (entered, release))
                        } else {
                            None
                        }
                    };
                    if let Some((entered, release)) = barrier {
                        entered.notify_one();
                        release.notified().await;
                    }

                    let response = {
                        let mut guard = state_conn.lock().unwrap();
                        route_mock_request(&mut guard, &method, &path, &headers, &body)
                    };

                    let reason = match response.status {
                        200 => "OK",
                        204 => "No Content",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        409 => "Conflict",
                        412 => "Precondition Failed",
                        500 => "Internal Server Error",
                        _ => "Error",
                    };
                    let mut wire = format!(
                        "HTTP/1.1 {} {reason}\r\nConnection: close\r\n",
                        response.status
                    );
                    for (k, v) in response.headers {
                        wire.push_str(&format!("{k}: {v}\r\n"));
                    }
                    wire.push_str(&format!("Content-Length: {}\r\n\r\n", response.body.len()));
                    let _ = stream.write_all(wire.as_bytes()).await;
                    let _ = stream.write_all(&response.body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            state,
            handle,
        }
    }

    fn client(&self) -> ImmichClient {
        ImmichClient::new(&self.base_url, TEST_API_KEY, false).expect("create ImmichClient")
    }

    fn settings(&self) -> AppSettings {
        AppSettings {
            immich_url: Some(self.base_url.clone()),
            immich_allow_invalid_certs: false,
            ..AppSettings::default()
        }
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut MockImmichState) -> R) -> R {
        let mut guard = self.state.lock().unwrap();
        f(&mut guard)
    }

    fn delete_requests(&self) -> Vec<Vec<String>> {
        self.state.lock().unwrap().delete_asset_requests.clone()
    }

    fn put_metadata_requests(&self) -> Vec<(String, Option<String>, Value)> {
        self.state.lock().unwrap().put_metadata_requests.clone()
    }
}

fn route_mock_request(
    state: &mut MockImmichState,
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: &str,
) -> MockHttpResponse {
    if headers.get("x-api-key").map(String::as_str) != Some(TEST_API_KEY) {
        return MockHttpResponse::text(401, "Missing or invalid x-api-key");
    }

    let exact_key = format!("{method} {path}");
    if let Some(fault) = state.route_faults.get(&exact_key).cloned() {
        return match fault {
            MockRouteFault::Status500(msg) => MockHttpResponse::text(500, msg),
            MockRouteFault::MalformedJson => MockHttpResponse::malformed_json(),
        };
    }

    match (method, path) {
        ("GET", "/api/server/version") => MockHttpResponse::json(
            200,
            &json!({
                "major": state.version.0,
                "minor": state.version.1,
                "patch": state.version.2,
            }),
        ),
        ("GET", "/api/server/about") => MockHttpResponse::json(
            200,
            &json!({
                "version": format!("v{}.{}.{}", state.version.0, state.version.1, state.version.2),
            }),
        ),
        ("GET", "/api/users/me") => MockHttpResponse::json(200, &state.user),
        ("GET", "/api/albums") => MockHttpResponse::json(200, &Value::Array(state.albums.clone())),
        ("GET", "/api/stacks") => MockHttpResponse::json(200, &Value::Array(state.stacks.clone())),
        ("POST", "/api/search/metadata") => {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            let page = req["page"].as_u64().unwrap_or(1);
            if page > 1 {
                return MockHttpResponse::json(
                    200,
                    &json!({ "assets": { "items": [], "nextPage": null } }),
                );
            }

            let requested_albums: Option<HashSet<String>> = req["albumIds"].as_array().map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            });
            let requested_visibility = req["visibility"].as_str();

            let allowed_ids: Option<HashSet<String>> = requested_albums.map(|albums| {
                let mut ids = HashSet::new();
                for album_id in albums {
                    if let Some(list) = state.album_assets.get(&album_id) {
                        ids.extend(list.iter().cloned());
                    }
                }
                ids
            });

            let items: Vec<Value> = state
                .assets
                .iter()
                .filter(|asset| {
                    let id = asset["id"].as_str().unwrap_or_default();
                    if let Some(ref allowed) = allowed_ids
                        && !allowed.contains(id)
                    {
                        return false;
                    }
                    if let Some(vis) = requested_visibility {
                        let asset_vis = asset["visibility"].as_str().unwrap_or("timeline");
                        if asset_vis != vis {
                            return false;
                        }
                    }
                    true
                })
                .cloned()
                .collect();

            MockHttpResponse::json(
                200,
                &json!({
                    "assets": {
                        "items": items,
                        "nextPage": null
                    }
                }),
            )
        }
        ("DELETE", "/api/assets") => {
            let req: Value = serde_json::from_str(body).unwrap_or_default();
            let ids: Vec<String> = req["ids"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            state.delete_asset_requests.push(ids);
            MockHttpResponse::text(204, "")
        }
        _ => route_dynamic_mock_request(state, method, path, headers, body),
    }
}

fn route_dynamic_mock_request(
    state: &mut MockImmichState,
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: &str,
) -> MockHttpResponse {
    // GET /api/albums/{id}
    if method == "GET"
        && let Some(album_id) = path.strip_prefix("/api/albums/")
        && !album_id.contains('/')
    {
        if let Some(mut album) = state
            .albums
            .iter()
            .find(|a| a["id"].as_str() == Some(album_id))
            .cloned()
        {
            let ids = state
                .album_assets
                .get(album_id)
                .cloned()
                .unwrap_or_default();
            let assets: Vec<Value> = state
                .assets
                .iter()
                .filter(|a| {
                    a["id"]
                        .as_str()
                        .is_some_and(|id| ids.iter().any(|x| x == id))
                })
                .cloned()
                .collect();
            album["assets"] = Value::Array(assets);
            return MockHttpResponse::json(200, &album);
        }
        return MockHttpResponse::text(404, "Album not found");
    }

    // PUT /api/albums/{id}/assets & DELETE /api/albums/{id}/assets
    if (method == "PUT" || method == "DELETE")
        && let Some(rest) = path.strip_prefix("/api/albums/")
        && rest.ends_with("/assets")
    {
        let override_items = if method == "PUT" {
            state.album_bulk_add_override.clone()
        } else {
            state.album_bulk_remove_override.clone()
        };
        if let Some(items) = override_items {
            return MockHttpResponse::json(200, &Value::Array(items));
        }
        let req: Value = serde_json::from_str(body).unwrap_or_default();
        let items: Vec<Value> = req["ids"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|id| json!({ "id": id, "success": true }))
                    .collect()
            })
            .unwrap_or_default();
        return MockHttpResponse::json(200, &Value::Array(items));
    }

    // GET /api/assets/{id}/metadata/{key}
    if method == "GET"
        && let Some(rest) = path.strip_prefix("/api/assets/")
        && let Some((asset_id, key)) = rest.split_once("/metadata/")
    {
        if key != RAPIDRAW_METADATA_KEY {
            return MockHttpResponse::text(404, "Metadata key not found");
        }
        if let Some(action) = state
            .metadata_get_script
            .get_mut(asset_id)
            .and_then(VecDeque::pop_front)
        {
            match action {
                MockMetadataGetAction::ReturnCurrent => {}
                MockMetadataGetAction::Return500(msg) => {
                    return MockHttpResponse::text(500, msg);
                }
                MockMetadataGetAction::MutateCurrentAndReturn(new_rec) => {
                    state.metadata.insert(asset_id.to_string(), new_rec);
                }
            }
        }
        return match state.metadata.get(asset_id) {
            Some(rec) => MockHttpResponse::json_with_etag(
                200,
                &json!({
                    "key": RAPIDRAW_METADATA_KEY,
                    "value": rec.value,
                    "updatedAt": rec.updated_at,
                }),
                &rec.etag,
            ),
            None => MockHttpResponse::text(404, "Metadata key not found"),
        };
    }

    // PUT /api/assets/{id}/metadata
    if method == "PUT"
        && let Some(rest) = path.strip_prefix("/api/assets/")
        && let Some(asset_id) = rest.strip_suffix("/metadata")
    {
        let req: Value = serde_json::from_str(body).unwrap_or_default();
        let incoming_value = req["items"][0]["value"].clone();
        let if_match = headers.get("if-match").cloned();
        state.put_metadata_requests.push((
            asset_id.to_string(),
            if_match.clone(),
            incoming_value.clone(),
        ));

        let action = state
            .metadata_put_script
            .get_mut(asset_id)
            .and_then(VecDeque::pop_front)
            .unwrap_or(MockMetadataPutAction::Accept);

        match action {
            MockMetadataPutAction::ReturnStatus(code, msg) => {
                return MockHttpResponse::text(code, msg);
            }
            MockMetadataPutAction::EnforceIfMatch => {
                if let Some(existing) = state.metadata.get(asset_id)
                    && if_match.as_deref() != Some(existing.etag.as_str())
                {
                    return MockHttpResponse::text(412, "ETag mismatch");
                }
            }
            MockMetadataPutAction::Accept => {}
        }

        state.update_counter += 1;
        let updated_at = format!("2026-12-21T12:00:{:02}.000Z", state.update_counter % 60);
        let etag = format!("\"etag-gen-{}\"", state.update_counter);
        state.metadata.insert(
            asset_id.to_string(),
            MockMetadataRecord {
                value: incoming_value.clone(),
                updated_at: updated_at.clone(),
                etag: etag.clone(),
            },
        );
        return MockHttpResponse::json_with_etag(
            200,
            &json!([{
                "key": RAPIDRAW_METADATA_KEY,
                "value": incoming_value,
                "updatedAt": updated_at,
            }]),
            &etag,
        );
    }

    // GET /api/assets/{id}
    if method == "GET"
        && let Some(asset_id) = path.strip_prefix("/api/assets/")
        && !asset_id.contains('/')
    {
        if let Some(asset) = state
            .assets
            .iter()
            .find(|a| a["id"].as_str() == Some(asset_id))
        {
            return MockHttpResponse::json(200, asset);
        }
        return MockHttpResponse::text(404, "Asset not found");
    }

    MockHttpResponse::text(404, format!("Unhandled mock route: {method} {path}"))
}

// ============================================================================
// RS-084: Real-Filesystem & Mock-Immich Destructive End-to-End Tests
// ============================================================================

#[test]
fn rs084_raw_jpg_pair_preserves_raw_and_shared_xmp_for_jpg_only_and_processes_full_pair() {
    let dir = TempTestDir::new("rs084_raw_jpg_pair");

    // --- Part A: execute_batch_action (Move) on ONLY JPG vs FULL PAIR ---
    let raw_a = dir.path().join("DSC0100.ARW");
    let raw_a_rr = dir.path().join("DSC0100.ARW.rrdata");
    let raw_a_vc = dir.path().join("DSC0100.ARW.a1b2c3.rrdata");
    let jpg_a = dir.path().join("DSC0100.JPG");
    let jpg_a_rr = dir.path().join("DSC0100.JPG.rrdata");
    let xmp_a = dir.path().join("DSC0100.xmp");

    fs::write(&raw_a, b"raw-a-payload").unwrap();
    fs::write(&raw_a_rr, br#"{"version":1,"flag":"pick","rating":5}"#).unwrap();
    fs::write(&raw_a_vc, br#"{"version":1,"rating":4}"#).unwrap();
    fs::write(&jpg_a, b"jpg-a-payload").unwrap();
    fs::write(&jpg_a_rr, br#"{"version":1,"flag":"reject"}"#).unwrap();
    fs::write(&xmp_a, b"<x:xmpmeta>shared-a</x:xmpmeta>").unwrap();

    let move_jpg_only = execute_batch_action(
        dir.path(),
        &[path_str(&jpg_a)],
        "_moved_jpg_only",
        BatchAction::Move,
        true,
    )
    .expect("move only JPG");

    assert_eq!(move_jpg_only.processed, 1);
    assert_eq!(move_jpg_only.sidecars_processed, 2); // JPG.rrdata + copied shared .xmp
    assert_eq!(move_jpg_only.succeeded_paths, vec![path_str(&jpg_a)]);
    assert!(move_jpg_only.failed_paths.is_empty());

    // JPG + JPG.rrdata moved; RAW + RAW sidecars + shared .xmp MUST remain intact in source folder.
    assert!(!jpg_a.exists());
    assert!(!jpg_a_rr.exists());
    assert!(raw_a.is_file());
    assert!(raw_a_rr.is_file());
    assert!(raw_a_vc.is_file());
    assert!(xmp_a.is_file());
    assert_eq!(fs::read(&raw_a).unwrap(), b"raw-a-payload");
    assert_eq!(
        fs::read(&xmp_a).unwrap(),
        b"<x:xmpmeta>shared-a</x:xmpmeta>"
    );

    let target_jpg_only = dir.path().join("_moved_jpg_only");
    assert!(target_jpg_only.join("DSC0100.JPG").is_file());
    assert!(target_jpg_only.join("DSC0100.JPG.rrdata").is_file());
    assert!(target_jpg_only.join("DSC0100.xmp").is_file());

    // Full pair move: both RAW and JPG plus their .rrdata and shared .xmp move cleanly.
    let raw_b = dir.path().join("DSC0200.ARW");
    let raw_b_rr = dir.path().join("DSC0200.ARW.rrdata");
    let jpg_b = dir.path().join("DSC0200.JPG");
    let jpg_b_rr = dir.path().join("DSC0200.JPG.rrdata");
    let xmp_b = dir.path().join("DSC0200.xmp");

    fs::write(&raw_b, b"raw-b-payload").unwrap();
    fs::write(&raw_b_rr, br#"{"version":1,"flag":"pick"}"#).unwrap();
    fs::write(&jpg_b, b"jpg-b-payload").unwrap();
    fs::write(&jpg_b_rr, br#"{"version":1,"flag":"pick"}"#).unwrap();
    fs::write(&xmp_b, b"<x:xmpmeta>shared-b</x:xmpmeta>").unwrap();

    let move_pair = execute_batch_action(
        dir.path(),
        &[path_str(&raw_b), path_str(&jpg_b)],
        "_moved_full_pair",
        BatchAction::Move,
        true,
    )
    .expect("move full RAW+JPG pair");

    assert_eq!(move_pair.processed, 2);
    assert_eq!(move_pair.sidecars_processed, 3); // raw.rrdata + shared .xmp + jpg.rrdata
    assert_eq!(
        move_pair.succeeded_paths,
        vec![path_str(&raw_b), path_str(&jpg_b)]
    );
    assert!(move_pair.failed_paths.is_empty());

    assert!(!raw_b.exists());
    assert!(!raw_b_rr.exists());
    assert!(!jpg_b.exists());
    assert!(!jpg_b_rr.exists());
    assert!(!xmp_b.exists());

    let target_pair = dir.path().join("_moved_full_pair");
    assert_eq!(
        fs::read(target_pair.join("DSC0200.ARW")).unwrap(),
        b"raw-b-payload"
    );
    assert_eq!(
        fs::read(target_pair.join("DSC0200.JPG")).unwrap(),
        b"jpg-b-payload"
    );
    assert!(target_pair.join("DSC0200.ARW.rrdata").is_file());
    assert!(target_pair.join("DSC0200.JPG.rrdata").is_file());
    assert_eq!(
        fs::read(target_pair.join("DSC0200.xmp")).unwrap(),
        b"<x:xmpmeta>shared-b</x:xmpmeta>"
    );

    // --- Part B: move_files_to_trash_detailed on ONLY JPG vs FULL PAIR ---
    let raw_c = dir.path().join("DSC0300.ARW");
    let raw_c_rr = dir.path().join("DSC0300.ARW.rrdata");
    let jpg_c = dir.path().join("DSC0300.JPG");
    let jpg_c_rr = dir.path().join("DSC0300.JPG.rrdata");
    let xmp_c = dir.path().join("DSC0300.xmp");

    fs::write(&raw_c, b"raw-c-payload").unwrap();
    fs::write(&raw_c_rr, br#"{"version":1,"rating":5}"#).unwrap();
    fs::write(&jpg_c, b"jpg-c-payload").unwrap();
    fs::write(&jpg_c_rr, br#"{"version":1,"rating":2}"#).unwrap();
    fs::write(&xmp_c, b"<x:xmpmeta>shared-c</x:xmpmeta>").unwrap();

    let collected_jpg_only = collect_paths_with_sidecars(&[path_str(&jpg_c)]);
    assert!(collected_jpg_only.contains(&jpg_c));
    assert!(collected_jpg_only.contains(&jpg_c_rr));
    assert!(!collected_jpg_only.contains(&raw_c));
    assert!(!collected_jpg_only.contains(&xmp_c));

    let isolated_trash = dir.path().join("_isolated_trash");
    let trash_jpg = move_files_to_trash_detailed_with(&[path_str(&jpg_c)], |group| {
        move_group_into_isolated_trash(&isolated_trash, group)
    });
    // RAW and shared .xmp MUST survive when trashing only JPG; JPG + JPG .rrdata MUST be trashed.
    assert_eq!(trash_jpg.trashed, vec![path_str(&jpg_c)]);
    assert!(trash_jpg.failed.is_empty());
    assert!(!jpg_c.exists());
    assert!(!jpg_c_rr.exists());
    assert!(isolated_trash.join("DSC0300.JPG").is_file());
    assert!(isolated_trash.join("DSC0300.JPG.rrdata").is_file());
    assert!(raw_c.is_file());
    assert!(raw_c_rr.is_file());
    assert!(xmp_c.is_file());
    assert_eq!(
        fs::read(&xmp_c).unwrap(),
        b"<x:xmpmeta>shared-c</x:xmpmeta>"
    );

    // Fresh full pair for trash: deleting both MUST remove both images, both .rrdata, and shared .xmp.
    let raw_d = dir.path().join("DSC0400.ARW");
    let raw_d_rr = dir.path().join("DSC0400.ARW.rrdata");
    let jpg_d = dir.path().join("DSC0400.JPG");
    let jpg_d_rr = dir.path().join("DSC0400.JPG.rrdata");
    let xmp_d = dir.path().join("DSC0400.xmp");

    fs::write(&raw_d, b"raw-d-payload").unwrap();
    fs::write(&raw_d_rr, br#"{"version":1,"rating":3}"#).unwrap();
    fs::write(&jpg_d, b"jpg-d-payload").unwrap();
    fs::write(&jpg_d_rr, br#"{"version":1,"rating":3}"#).unwrap();
    fs::write(&xmp_d, b"<x:xmpmeta>shared-d</x:xmpmeta>").unwrap();

    let collected_full = collect_paths_with_sidecars(&[path_str(&raw_d), path_str(&jpg_d)]);
    assert!(collected_full.contains(&raw_d));
    assert!(collected_full.contains(&jpg_d));
    assert!(collected_full.contains(&raw_d_rr));
    assert!(collected_full.contains(&jpg_d_rr));
    assert!(collected_full.contains(&xmp_d));

    let trash_full =
        move_files_to_trash_detailed_with(&[path_str(&raw_d), path_str(&jpg_d)], |group| {
            move_group_into_isolated_trash(&isolated_trash, group)
        });
    assert_eq!(trash_full.trashed, vec![path_str(&raw_d), path_str(&jpg_d)]);
    assert!(trash_full.failed.is_empty());
    assert!(!raw_d.exists());
    assert!(!raw_d_rr.exists());
    assert!(!jpg_d.exists());
    assert!(!jpg_d_rr.exists());
    assert!(!xmp_d.exists());
    assert!(isolated_trash.join("DSC0400.ARW").is_file());
    assert!(isolated_trash.join("DSC0400.JPG").is_file());
    assert!(isolated_trash.join("DSC0400.xmp").is_file());
}

#[cfg(unix)]
#[test]
fn rs084_symlink_targets_and_symlink_sidecars_fail_closed_without_touching_outside_files() {
    use rapidselect_lib::sidecar::{
        get_sidecar_path, get_xmp_path, sync_summary_to_xmp, update_flag,
    };
    use std::os::unix::fs::symlink;

    let root = TempTestDir::new("rs084_symlinks");
    let album = root.path().join("opened_album");
    let outside = root.path().join("outside_secret");
    fs::create_dir_all(&album).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let outside_raw = outside.join("external_master.ARW");
    let outside_rrdata = outside.join("external_meta.rrdata");
    let outside_xmp = outside.join("external_meta.xmp");
    let outside_dir = outside.join("escape_dest");
    fs::create_dir_all(&outside_dir).unwrap();

    let raw_sentinel = b"OUTSIDE-MASTER-RAW-DO-NOT-TOUCH";
    let rrdata_sentinel = br#"{"version":1,"rating":1,"tags":["user:untouched"]}"#;
    let xmp_sentinel = concat!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">"#,
        r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">"#,
        r#"<rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="1"/>"#,
        r#"</rdf:RDF></x:xmpmeta>"#
    );

    fs::write(&outside_raw, raw_sentinel).unwrap();
    fs::write(&outside_rrdata, rrdata_sentinel).unwrap();
    fs::write(&outside_xmp, xmp_sentinel).unwrap();

    // 1. Symlink image pointing outside opened folder.
    let symlink_img = album.join("LINKED.ARW");
    symlink(&outside_raw, &symlink_img).unwrap();

    let batch_symlink_res = execute_batch_action(
        &album,
        &[path_str(&symlink_img)],
        "_out_link",
        BatchAction::Move,
        true,
    )
    .expect("execute_batch_action skips symlink source cleanly");
    assert_eq!(batch_symlink_res.processed, 0);
    assert_eq!(batch_symlink_res.skipped, 1);
    assert!(batch_symlink_res.succeeded_paths.is_empty());
    assert!(outside_raw.is_file());
    assert_eq!(fs::read(&outside_raw).unwrap(), raw_sentinel);

    let trash_symlink_res =
        move_files_to_trash_detailed_with(&[path_str(&symlink_img)], |group| -> Result<(), &str> {
            panic!("trash backend must never be invoked for symlink path: {group:?}")
        });
    assert!(trash_symlink_res.trashed.is_empty());
    assert_eq!(trash_symlink_res.failed, vec![path_str(&symlink_img)]);
    assert!(outside_raw.is_file());
    assert_eq!(fs::read(&outside_raw).unwrap(), raw_sentinel);

    assert!(
        update_flag(&symlink_img, Some(ImageFlag::Pick)).is_err(),
        "sidecar writer must refuse symlink image"
    );
    assert!(!get_sidecar_path(&outside_raw).exists());

    // 2. Symlink target directory escaping opened folder.
    let legit_img = album.join("LEGIT.ARW");
    fs::write(&legit_img, b"legit-raw").unwrap();
    symlink(&outside_dir, album.join("_escape_target")).unwrap();

    assert!(
        execute_batch_action(
            &album,
            &[path_str(&legit_img)],
            "_escape_target",
            BatchAction::Copy,
            true,
        )
        .is_err(),
        "batch action must fail closed on symlink target directory"
    );
    assert_eq!(fs::read_dir(&outside_dir).unwrap().count(), 0);

    // 3. Regular image with symlinked .rrdata and .xmp pointing outside opened folder.
    let rr_link = get_sidecar_path(&legit_img);
    let xmp_link = get_xmp_path(&legit_img);
    symlink(&outside_rrdata, &rr_link).unwrap();
    symlink(&outside_xmp, &xmp_link).unwrap();

    assert!(
        update_flag(&legit_img, Some(ImageFlag::Pick)).is_err(),
        "rrdata writer must fail closed on symlink sidecar"
    );
    assert_eq!(fs::read(&outside_rrdata).unwrap(), rrdata_sentinel);

    let summary = SidecarSummary {
        flag: Some(ImageFlag::Pick),
        rating: 5,
        color_label: Some("green".to_string()),
        has_edits: false,
        series_tags: Vec::new(),
    };
    assert!(
        sync_summary_to_xmp(&legit_img, &summary).is_err(),
        "XMP writer must fail closed on symlink sidecar"
    );
    assert_eq!(fs::read_to_string(&outside_xmp).unwrap(), xmp_sentinel);

    let batch_sidecar_res = execute_batch_action(
        &album,
        &[path_str(&legit_img)],
        "_safe_copy",
        BatchAction::Copy,
        true,
    )
    .expect("batch action completes image while rejecting symlink sidecars");
    assert_eq!(batch_sidecar_res.processed, 1);
    assert_eq!(batch_sidecar_res.sidecars_processed, 0);
    assert!(
        batch_sidecar_res
            .failed_paths
            .iter()
            .any(|f| f.contains(".rrdata"))
    );
    assert!(
        batch_sidecar_res
            .failed_paths
            .iter()
            .any(|f| f.contains(".xmp"))
    );
    assert!(!album.join("_safe_copy/LEGIT.ARW.rrdata").exists());
    assert!(!album.join("_safe_copy/LEGIT.xmp").exists());
    assert_eq!(fs::read(&outside_rrdata).unwrap(), rrdata_sentinel);
    assert_eq!(fs::read_to_string(&outside_xmp).unwrap(), xmp_sentinel);
}

#[test]
fn rs084_partial_failure_reconciliation_matches_actual_filesystem_state() {
    let dir = TempTestDir::new("rs084_partial_reconcile");

    // --- Part A: execute_batch_action with existing + sidecar-collision + missing + directory ---
    let out_dir = dir.path().join("_batch_out");
    fs::create_dir_all(&out_dir).unwrap();

    let ok1 = dir.path().join("OK1.ARW");
    let ok1_rr = dir.path().join("OK1.ARW.rrdata");
    let ok2 = dir.path().join("OK2.ARW");
    let ok2_rr = dir.path().join("OK2.ARW.rrdata");
    let foreign_ok2_rr = out_dir.join("OK2.ARW.rrdata");
    let missing = dir.path().join("MISSING.ARW");
    let dir_target = dir.path().join("SUBDIR.ARW");

    fs::write(&ok1, b"ok1-bytes").unwrap();
    fs::write(&ok1_rr, br#"{"version":1,"rating":5}"#).unwrap();
    fs::write(&ok2, b"ok2-bytes").unwrap();
    fs::write(&ok2_rr, br#"{"version":1,"rating":4}"#).unwrap();
    fs::write(&foreign_ok2_rr, br#"{"version":1,"rating":1}"#).unwrap();
    fs::create_dir(&dir_target).unwrap();

    let batch = execute_batch_action(
        dir.path(),
        &[
            path_str(&ok1),
            path_str(&ok2),
            path_str(&missing),
            path_str(&dir_target),
        ],
        "_batch_out",
        BatchAction::Move,
        true,
    )
    .expect("batch move with partial issues");

    assert_eq!(batch.processed, 2);
    assert_eq!(batch.succeeded_paths, vec![path_str(&ok1), path_str(&ok2)]);
    assert!(!ok1.exists());
    assert!(!ok1_rr.exists());
    assert!(out_dir.join("OK1.ARW").is_file());
    assert!(out_dir.join("OK1.ARW.rrdata").is_file());

    // OK2 moved, but its sidecar collided with preexisting destination sidecar (not overwritten).
    assert!(!ok2.exists());
    assert!(out_dir.join("OK2.ARW").is_file());
    assert!(ok2_rr.is_file());
    assert_eq!(
        fs::read_to_string(&foreign_ok2_rr).unwrap(),
        r#"{"version":1,"rating":1}"#
    );
    assert!(
        batch
            .failed_paths
            .iter()
            .any(|f| f.contains("OK2.ARW") && f.contains(".rrdata"))
    );
    assert!(dir_target.is_dir());

    // --- Part B: move_files_to_trash_detailed with existing + missing + directory ---
    let trash_ok1 = dir.path().join("TRASH1.ARW");
    let trash_ok1_rr = dir.path().join("TRASH1.ARW.rrdata");
    let trash_ok2 = dir.path().join("TRASH2.JPG");
    let trash_missing = dir.path().join("TRASH_MISSING.ARW");
    let trash_dir = dir.path().join("TRASH_DIR.ARW");

    fs::write(&trash_ok1, b"trash1").unwrap();
    fs::write(&trash_ok1_rr, br#"{"version":1,"flag":"reject"}"#).unwrap();
    fs::write(&trash_ok2, b"trash2").unwrap();
    fs::create_dir(&trash_dir).unwrap();

    let inputs = vec![
        path_str(&trash_ok1),
        path_str(&trash_missing),
        path_str(&trash_dir),
        path_str(&trash_ok2),
    ];
    let isolated_trash = dir.path().join("_isolated_trash_partial");
    let trash_res = move_files_to_trash_detailed_with(&inputs, |group| {
        move_group_into_isolated_trash(&isolated_trash, group)
    });

    assert_eq!(
        trash_res.trashed,
        vec![path_str(&trash_ok1), path_str(&trash_ok2)]
    );
    assert_eq!(
        trash_res.failed,
        vec![path_str(&trash_missing), path_str(&trash_dir)]
    );
    assert!(trash_dir.is_dir());
    assert!(!trash_ok1.exists());
    assert!(!trash_ok1_rr.exists());
    assert!(!trash_ok2.exists());
    assert!(isolated_trash.join("TRASH1.ARW").is_file());
    assert!(isolated_trash.join("TRASH1.ARW.rrdata").is_file());
    assert!(isolated_trash.join("TRASH2.JPG").is_file());
}

#[tokio::test]
async fn rs084_source_switch_mid_confirmation_fences_disk_and_mock_immich_delete() {
    let dir = TempTestDir::new("rs084_source_switch");
    let folder_a = dir.path().join("folder_a");
    let folder_b = dir.path().join("folder_b");
    fs::create_dir_all(&folder_a).unwrap();
    fs::create_dir_all(&folder_b).unwrap();

    let file_a = folder_a.join("DSC0001.ARW");
    fs::write(&file_a, b"folder-a-master").unwrap();

    let coord = SourceCoord::new();
    let open_a = coord.begin_open_path(&folder_a).unwrap();
    let gen1 = coord.commit_open(open_a).unwrap();
    assert_eq!(coord.verify_generation(Some(gen1)).unwrap(), gen1);

    // Mid-confirmation source switch from folder A (G1) to folder B (G2).
    let open_b = coord.begin_open_path(&folder_b).unwrap();
    assert!(
        coord.verify_generation(Some(gen1)).is_err(),
        "in-flight open must immediately fence stale generation G1"
    );
    let gen2 = coord.commit_open(open_b).unwrap();
    assert!(gen2 > gen1);

    // Gated local destructive operation against stale G1 must reject BEFORE touching disk.
    let local_err = {
        let _io = coord.io_lock.write().await;
        match coord.verify_generation(Some(gen1)) {
            Ok(_) => {
                let _ = execute_batch_action(
                    &folder_a,
                    &[path_str(&file_a)],
                    "_moved",
                    BatchAction::Move,
                    true,
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
    .unwrap_err();
    assert!(local_err.contains("Source changed"), "got: {local_err}");
    assert!(file_a.is_file(), "stale generation must never touch disk");
    assert_eq!(fs::read(&file_a).unwrap(), b"folder-a-master");

    // Now test Immich source switch mid-confirmation against the live mock HTTP server.
    let server = MockImmichServer::start().await;
    let asset_a = "11111111-1111-4111-8111-111111111111";
    let asset_b = "22222222-2222-4222-8222-222222222222";
    let client = server.client();

    let open_immich_a = coord.begin_open_asset("immich:album:album-a").unwrap();
    let immich_g1 = coord.commit_open(open_immich_a).unwrap();
    assert!(coord.is_committed_asset());

    // Switch to album B while user confirmation dialog for album A (immich_g1) is open.
    let open_immich_b = coord.begin_open_asset("immich:album:album-b").unwrap();
    let immich_g2 = coord.commit_open(open_immich_b).unwrap();
    assert!(immich_g2 > immich_g1);

    async fn gated_immich_delete(
        coord: &SourceCoord,
        client: &ImmichClient,
        expected_gen: u64,
        ids: &[String],
    ) -> Result<(), String> {
        let _io = coord.io_lock.write().await;
        coord.verify_generation(Some(expected_gen))?;
        client.trash_assets(ids).await
    }

    let stale_err = gated_immich_delete(&coord, &client, immich_g1, &[asset_a.to_string()])
        .await
        .unwrap_err();
    assert!(stale_err.contains("Source changed"), "got: {stale_err}");
    assert!(
        server.delete_requests().is_empty(),
        "mock Immich server must receive 0 DELETE requests after source switch"
    );

    // Positive control: current generation G2 succeeds and sends the exact DELETE payload.
    gated_immich_delete(&coord, &client, immich_g2, &[asset_b.to_string()])
        .await
        .expect("current generation delete succeeds");
    assert_eq!(server.delete_requests(), vec![vec![asset_b.to_string()]]);
}

#[tokio::test]
async fn rs084_immich_stack_with_unconfirmed_or_foreign_member_rejects_before_http_delete() {
    let server = MockImmichServer::start().await;
    let album_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    // Stack 1 (owned by USER_ME): RAW + JPG + extra hidden RAW member.
    let s1_raw = "11111111-1111-4111-8111-111111111111";
    let s1_jpg = "22222222-2222-4222-8222-222222222222";
    let s1_extra = "33333333-3333-4333-8333-333333333333";

    // Stack 2 (mixed ownership): RAW owned by USER_ME, stacked with foreign member owned by USER_OTHER.
    let s2_mine = "44444444-4444-4444-8444-444444444444";
    let s2_foreign = "55555555-5555-4555-8555-555555555555";

    // Asset completely outside the active listing.
    let out_of_scope = "66666666-6666-4666-8666-666666666666";

    let a_s1_raw = mock_asset_json(
        s1_raw,
        "S1.ARW",
        USER_ME,
        "timeline",
        "2026-11-10T10:00:00Z",
        None,
    );
    let a_s1_jpg = mock_asset_json(
        s1_jpg,
        "S1.JPG",
        USER_ME,
        "timeline",
        "2026-11-10T10:00:00Z",
        None,
    );
    let a_s1_extra = mock_asset_json(
        s1_extra,
        "S1_ALT.DNG",
        USER_ME,
        "timeline",
        "2026-11-10T10:00:01Z",
        None,
    );
    let a_s2_mine = mock_asset_json(
        s2_mine,
        "S2.ARW",
        USER_ME,
        "timeline",
        "2026-11-10T11:00:00Z",
        None,
    );
    let a_s2_foreign = mock_asset_json(
        s2_foreign,
        "S2_SHARED.DNG",
        USER_OTHER,
        "timeline",
        "2026-11-10T11:00:01Z",
        None,
    );

    server.with_state(|st| {
        st.albums.push(json!({
            "id": album_id,
            "albumName": "Stack Guard Album",
            "assetCount": 5
        }));
        st.album_assets.insert(
            album_id.to_string(),
            vec![
                s1_raw.to_string(),
                s1_jpg.to_string(),
                s1_extra.to_string(),
                s2_mine.to_string(),
                s2_foreign.to_string(),
            ],
        );
        st.assets = vec![
            a_s1_raw.clone(),
            a_s1_jpg.clone(),
            a_s1_extra.clone(),
            a_s2_mine.clone(),
            a_s2_foreign.clone(),
        ];
        st.stacks = vec![
            json!({
                "primaryAssetId": s1_raw,
                "assets": [a_s1_raw, a_s1_jpg, a_s1_extra]
            }),
            json!({
                "primaryAssetId": s2_mine,
                "assets": [a_s2_mine, a_s2_foreign]
            }),
        ];
    });

    let client = server.client();
    let listing = fetch_listing(
        &client,
        &ImmichSourceFilter::Album {
            album_id: album_id.to_string(),
            album_name: "Stack Guard Album".to_string(),
        },
    )
    .await
    .expect("fetch listing from mock server");

    let immich = ImmichState::new();
    let _gen = immich.next_generation();
    immich.set_active_listing(listing);

    async fn guarded_immich_trash(
        immich: &ImmichState,
        client: &ImmichClient,
        paths: &[String],
        allow_unlisted: bool,
    ) -> Result<Vec<String>, String> {
        let ids = immich.resolve_and_validate_trash_ids(paths, USER_ME, allow_unlisted)?;
        client.trash_assets(&ids).await?;
        Ok(ids)
    }

    // 1. Stack 1 with extra unconfirmed member `s1_extra` must fail closed before HTTP DELETE.
    let unconfirmed_err = guarded_immich_trash(
        &immich,
        &client,
        &[immich_path(s1_raw), immich_path(s1_jpg)],
        false,
    )
    .await
    .unwrap_err();
    assert!(
        unconfirmed_err.contains("unconfirmed stack member"),
        "got: {unconfirmed_err}"
    );
    assert!(server.delete_requests().is_empty());

    // 2. Stack 2 with foreign-owned member `s2_foreign` must fail closed even if expansion is enabled.
    let foreign_err_strict = guarded_immich_trash(&immich, &client, &[immich_path(s2_mine)], false)
        .await
        .unwrap_err();
    assert!(
        foreign_err_strict.contains("another user"),
        "got: {foreign_err_strict}"
    );
    let foreign_err_expanded =
        guarded_immich_trash(&immich, &client, &[immich_path(s2_mine)], true)
            .await
            .unwrap_err();
    assert!(
        foreign_err_expanded.contains("another user"),
        "got: {foreign_err_expanded}"
    );
    assert!(server.delete_requests().is_empty());

    // 3. Foreign/out-of-scope asset ID not in active listing must fail closed before HTTP DELETE.
    let scope_err = guarded_immich_trash(&immich, &client, &[immich_path(out_of_scope)], false)
        .await
        .unwrap_err();
    assert!(
        scope_err.contains("outside the active view"),
        "got: {scope_err}"
    );
    assert!(server.delete_requests().is_empty());

    // 4. Positive control: explicitly confirming all owned Stack 1 members executes HTTP DELETE.
    let confirmed = guarded_immich_trash(
        &immich,
        &client,
        &[
            immich_path(s1_raw),
            immich_path(s1_jpg),
            immich_path(s1_extra),
        ],
        false,
    )
    .await
    .expect("confirmed stack trash succeeds");
    assert_eq!(
        confirmed,
        vec![s1_raw.to_string(), s1_jpg.to_string(), s1_extra.to_string()]
    );
    assert_eq!(server.delete_requests(), vec![confirmed]);
}

// ============================================================================
// RS-085: Real Mock-Immich HTTP Server End-to-End Tests
// ============================================================================

#[tokio::test]
async fn rs085_end_to_end_metadata_loader_and_build_immich_shots_from_mock_http() {
    let server = MockImmichServer::start().await;
    let album_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    let raw1_id = "11111111-1111-4111-8111-111111111111";
    let jpg1_id = "22222222-2222-4222-8222-222222222222";
    let raw2_archived_id = "33333333-3333-4333-8333-333333333333";
    let jpg3_unrated_id = "44444444-4444-4444-8444-444444444444";

    let exif1 = json!({
        "make": "SONY",
        "model": "ILCE-7M4",
        "lensModel": "FE 35mm F1.4 GM",
        "fNumber": 2.0,
        "exposureTime": "1/500",
        "iso": 400,
        "focalLength": 35.0,
        "exifImageWidth": 7008,
        "exifImageHeight": 4672,
        "fileSizeInByte": 42_000_000,
        "dateTimeOriginal": "2026-11-29T10:15:30+00:00",
        "orientation": "1"
    });

    let a_raw1 = mock_asset_json(
        raw1_id,
        "DSC0001.ARW",
        USER_ME,
        "timeline",
        "2026-11-29T10:15:30Z",
        Some(exif1),
    );
    let a_jpg1 = mock_asset_json(
        jpg1_id,
        "DSC0001.JPG",
        USER_ME,
        "timeline",
        "2026-11-29T10:15:30Z",
        None,
    );
    let a_raw2_archived = mock_asset_json(
        raw2_archived_id,
        "DSC0002.CR3",
        USER_ME,
        "archive",
        "2026-11-29T10:20:00Z",
        None,
    );
    let a_jpg3 = mock_asset_json(
        jpg3_unrated_id,
        "DSC0003.JPG",
        USER_ME,
        "timeline",
        "2026-11-29T10:25:00Z",
        None,
    );

    server.with_state(|st| {
        st.albums.push(json!({
            "id": album_id,
            "albumName": "Autumn Shoot",
            "assetCount": 4
        }));
        st.album_assets.insert(
            album_id.to_string(),
            vec![
                raw1_id.to_string(),
                jpg1_id.to_string(),
                raw2_archived_id.to_string(),
                jpg3_unrated_id.to_string(),
            ],
        );
        st.assets = vec![a_raw1.clone(), a_jpg1.clone(), a_raw2_archived, a_jpg3];
        st.stacks = vec![json!({
            "primaryAssetId": raw1_id,
            "assets": [a_raw1, a_jpg1]
        })];
        st.metadata.insert(
            raw1_id.to_string(),
            MockMetadataRecord {
                value: json!({
                    "version": 1,
                    "flag": "pick",
                    "rating": 5,
                    "tags": [
                        "color:green",
                        "series:hdr:20261129-101530-000-a1b2",
                        "user:landscape"
                    ],
                    "adjustments": { "exposure": 0.45, "contrast": 12 }
                }),
                updated_at: "2026-11-29T11:00:00.000Z".to_string(),
                etag: "\"etag-raw1\"".to_string(),
            },
        );
        st.metadata.insert(
            raw2_archived_id.to_string(),
            MockMetadataRecord {
                value: json!({
                    "version": 1,
                    "flag": "reject",
                    "rating": 1,
                    "tags": [
                        "color:red",
                        "series:pano:20261129-102000-000-beef"
                    ],
                    "adjustments": null
                }),
                updated_at: "2026-11-29T11:05:00.000Z".to_string(),
                etag: "\"etag-raw2\"".to_string(),
            },
        );
    });

    // Connect via ImmichState::get_or_connect (exercises GET /api/server/version + GET /api/users/me).
    let immich = ImmichState::new();
    let session = immich
        .get_or_connect_with_api_key(&server.settings(), TEST_API_KEY)
        .await
        .expect("connect to mock Immich server");
    assert_eq!(session.user_id, USER_ME);

    // Verify GET /api/albums returns the expected album metadata.
    let albums = session.client.albums().await.expect("list albums");
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].album_name, "Autumn Shoot");

    // Verify GET /api/assets/{id} + EXIF mapping end-to-end.
    let fetched_asset = session.client.asset(raw1_id).await.expect("fetch asset");
    let mapped_exif = map_immich_exif(fetched_asset.exif_info.as_ref());
    assert_eq!(mapped_exif.lens.as_deref(), Some("FE 35mm F1.4 GM"));
    assert_eq!(mapped_exif.iso.as_deref(), Some("ISO 400"));
    assert_eq!(mapped_exif.shutter_speed.as_deref(), Some("1/500 s"));
    assert_eq!(mapped_exif.width, Some(7008));
    assert_eq!(mapped_exif.height, Some(4672));

    // Fetch album listing (timeline + archive + stacks) and install into ImmichState.
    let listing = fetch_listing(
        &session.client,
        &ImmichSourceFilter::Album {
            album_id: album_id.to_string(),
            album_name: "Autumn Shoot".to_string(),
        },
    )
    .await
    .expect("fetch_listing");
    assert_eq!(
        listing.entries.len(),
        3,
        "stacked pair + archived RAW + standalone JPG"
    );

    let target_ids: Vec<String> = listing
        .entries
        .iter()
        .flat_map(|e| {
            let mut ids = vec![e.source.path.clone()];
            if let Some(comp) = &e.companion_std {
                ids.push(comp.path.clone());
            }
            ids
        })
        .filter_map(|p| p.strip_prefix("immich://").map(String::from))
        .collect();

    let generation = immich.next_generation();
    immich.set_active_listing(listing);

    // Load rapidraw metadata strictly from the mock HTTP server (NO manual sidecar injection!).
    for id in target_ids {
        if let Some(entry) = session
            .client
            .get_metadata(&id, RAPIDRAW_METADATA_KEY)
            .await
            .expect("GET metadata from mock server")
        {
            let meta: ImageMetadata =
                serde_json::from_value(entry.value).expect("parse ImageMetadata JSON");
            assert!(immich.apply_background_metadata(
                generation,
                &immich_path(&id),
                meta.summary()
            ));
        }
    }

    // Build shots from the loaded listing and verify every culling/series/edit field.
    let shots = immich.with_listing(|opt| {
        build_immich_shots(
            opt.expect("active listing"),
            ViewMode::SmartPair,
            SortBy::NameAsc,
        )
    });
    assert_eq!(shots.len(), 3);

    // Shot 0: DSC0001 stacked RAW+JPG pair
    assert!(shots[0].is_pair);
    assert_eq!(shots[0].display_name, "DSC0001.ARW");
    assert_eq!(shots[0].flag, Some(ImageFlag::Pick));
    assert_eq!(shots[0].rating, 5);
    assert_eq!(shots[0].color_label.as_deref(), Some("green"));
    assert!(shots[0].has_edits);
    assert_eq!(
        shots[0].raw_summary.as_ref().unwrap().series_tags,
        vec!["series:hdr:20261129-101530-000-a1b2".to_string()]
    );

    // Shot 1: DSC0002 archived RAW
    assert!(!shots[1].is_pair);
    assert_eq!(shots[1].display_name, "DSC0002.CR3");
    assert_eq!(shots[1].flag, Some(ImageFlag::Reject));
    assert_eq!(shots[1].rating, 1);
    assert_eq!(shots[1].color_label.as_deref(), Some("red"));
    assert!(!shots[1].has_edits);
    assert_eq!(
        shots[1].raw_summary.as_ref().unwrap().series_tags,
        vec!["series:pano:20261129-102000-000-beef".to_string()]
    );

    // Shot 2: DSC0003 unrated JPG (404 metadata -> defaults)
    assert!(!shots[2].is_pair);
    assert_eq!(shots[2].display_name, "DSC0003.JPG");
    assert_eq!(shots[2].flag, None);
    assert_eq!(shots[2].rating, 0);
    assert_eq!(shots[2].color_label, None);
    assert!(!shots[2].has_edits);
    assert!(
        shots[2]
            .jpg_summary
            .as_ref()
            .unwrap()
            .series_tags
            .is_empty()
    );
}

#[tokio::test]
async fn rs085_http_500_and_malformed_json_fail_closed_across_client_methods() {
    let server = MockImmichServer::start().await;
    let client = server.client();
    let asset_id = "11111111-1111-4111-8111-111111111111";
    let album_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    // --- Phase 1: HTTP 500 across endpoints ---
    server.with_state(|st| {
        for route in [
            "GET /api/server/version",
            "GET /api/users/me",
            "GET /api/albums",
            "POST /api/search/metadata",
            &format!("GET /api/assets/{asset_id}"),
            &format!("GET /api/assets/{asset_id}/metadata/rapidraw"),
            &format!("PUT /api/assets/{asset_id}/metadata"),
            &format!("PUT /api/albums/{album_id}/assets"),
            "DELETE /api/assets",
        ] {
            st.route_faults.insert(
                route.to_string(),
                MockRouteFault::Status500("upstream database offline".to_string()),
            );
        }
    });

    let err_ver = client.version_numbers().await.unwrap_err();
    assert!(
        err_ver.contains("500") && err_ver.contains("database offline"),
        "got: {err_ver}"
    );

    let err_me = client.me().await.unwrap_err();
    assert!(err_me.contains("500"), "got: {err_me}");

    let err_albums = client.albums().await.unwrap_err();
    assert!(err_albums.contains("500"), "got: {err_albums}");

    let err_search = client
        .search_metadata(json!({"order": "desc"}))
        .await
        .unwrap_err();
    assert!(err_search.contains("500"), "got: {err_search}");

    let err_asset = client.asset(asset_id).await.unwrap_err();
    assert!(err_asset.contains("500"), "got: {err_asset}");

    let err_get_meta = client
        .get_metadata(asset_id, RAPIDRAW_METADATA_KEY)
        .await
        .unwrap_err();
    assert!(err_get_meta.contains("500"), "got: {err_get_meta}");

    let err_set_meta = client
        .set_metadata(asset_id, RAPIDRAW_METADATA_KEY, &json!({"flag": "pick"}))
        .await
        .unwrap_err();
    assert!(err_set_meta.contains("500"), "got: {err_set_meta}");

    let err_add = client
        .add_to_album(album_id, &[asset_id.to_string()])
        .await
        .unwrap_err();
    assert!(err_add.contains("500"), "got: {err_add}");

    let err_trash = client
        .trash_assets(&[asset_id.to_string()])
        .await
        .unwrap_err();
    assert!(err_trash.contains("500"), "got: {err_trash}");

    // --- Phase 2: HTTP 200 with malformed JSON across endpoints ---
    server.with_state(|st| {
        st.route_faults.clear();
        for route in [
            "GET /api/server/version",
            "GET /api/users/me",
            "GET /api/albums",
            "POST /api/search/metadata",
            &format!("GET /api/assets/{asset_id}"),
            &format!("GET /api/assets/{asset_id}/metadata/rapidraw"),
            &format!("PUT /api/assets/{asset_id}/metadata"),
            &format!("PUT /api/albums/{album_id}/assets"),
        ] {
            st.route_faults
                .insert(route.to_string(), MockRouteFault::MalformedJson);
        }
    });

    assert!(
        client
            .version_numbers()
            .await
            .unwrap_err()
            .contains("Unexpected")
    );
    assert!(client.me().await.unwrap_err().contains("Unexpected"));
    assert!(client.albums().await.unwrap_err().contains("Unexpected"));
    assert!(
        client
            .search_metadata(json!({"order": "desc"}))
            .await
            .unwrap_err()
            .contains("Unexpected")
    );
    assert!(
        client
            .asset(asset_id)
            .await
            .unwrap_err()
            .contains("Unexpected")
    );
    assert!(
        client
            .get_metadata(asset_id, RAPIDRAW_METADATA_KEY)
            .await
            .unwrap_err()
            .contains("Unexpected")
    );
    assert!(
        client
            .set_metadata(asset_id, RAPIDRAW_METADATA_KEY, &json!({"flag": "pick"}))
            .await
            .unwrap_err()
            .contains("Unexpected")
    );
    assert!(
        client
            .add_to_album(album_id, &[asset_id.to_string()])
            .await
            .unwrap_err()
            .contains("Unexpected")
    );
}

#[tokio::test]
async fn rs085_bulk_album_add_remove_handles_partial_errors_omissions_and_contradictory_duplicates()
{
    let server = MockImmichServer::start().await;
    let client = server.client();

    let album_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let id_ok = "11111111-1111-4111-8111-111111111111";
    let id_err = "22222222-2222-4222-8222-222222222222";
    let id_contradictory = "33333333-3333-4333-8333-333333333333";
    let id_omitted = "44444444-4444-4444-8444-444444444444";
    let id_unrequested = "55555555-5555-4555-8555-555555555555";

    server.with_state(|st| {
        // PUT /api/albums/{id}/assets: contradictory duplicate has success first, then failure.
        st.album_bulk_add_override = Some(vec![
            json!({ "id": id_ok, "success": true }),
            json!({ "id": id_err, "success": false, "error": "duplicate" }),
            json!({ "id": id_contradictory, "success": true }),
            json!({ "id": id_contradictory, "success": false, "error": "no_permission" }),
            json!({ "id": id_unrequested, "success": true }),
        ]);
        // DELETE /api/albums/{id}/assets: contradictory duplicate has failure first, then success.
        st.album_bulk_remove_override = Some(vec![
            json!({ "id": id_contradictory, "success": false, "error": "not_found" }),
            json!({ "id": id_contradictory, "success": true }),
            json!({ "id": id_ok, "success": true }),
            json!({ "id": id_err, "success": false, "error": "no_permission" }),
            json!({ "id": id_unrequested, "success": true }),
        ]);
    });

    let requested = vec![
        id_ok.to_string(),
        id_err.to_string(),
        id_contradictory.to_string(),
        id_omitted.to_string(),
    ];

    let add_res = client
        .add_to_album(album_id, &requested)
        .await
        .expect("bulk add response parsed");
    assert_eq!(add_res.succeeded_ids, vec![id_ok.to_string()]);
    assert_eq!(
        add_res.failed,
        vec![
            (id_err.to_string(), "duplicate".to_string()),
            (id_contradictory.to_string(), "no_permission".to_string()),
            (id_omitted.to_string(), "unconfirmed by server".to_string()),
        ]
    );

    let remove_res = client
        .remove_from_album(album_id, &requested)
        .await
        .expect("bulk remove response parsed");
    assert_eq!(remove_res.succeeded_ids, vec![id_ok.to_string()]);
    assert_eq!(
        remove_res.failed,
        vec![
            (id_contradictory.to_string(), "not_found".to_string()),
            (id_err.to_string(), "no_permission".to_string()),
            (id_omitted.to_string(), "unconfirmed by server".to_string()),
        ]
    );
}

#[tokio::test]
async fn rs085_mutate_immich_metadata_handles_updated_at_and_if_match_412_409_conflicts_and_preserves_adjustments()
 {
    let server = MockImmichServer::start().await;
    let id_updated_at = "11111111-1111-4111-8111-111111111111";
    let id_412 = "22222222-2222-4222-8222-222222222222";
    let id_409 = "33333333-3333-4333-8333-333333333333";

    server.with_state(|st| {
        st.assets = vec![
            mock_asset_json(
                id_updated_at,
                "A.ARW",
                USER_ME,
                "timeline",
                "2026-11-29T10:00:00Z",
                None,
            ),
            mock_asset_json(
                id_412,
                "B.ARW",
                USER_ME,
                "timeline",
                "2026-11-29T10:01:00Z",
                None,
            ),
            mock_asset_json(
                id_409,
                "C.ARW",
                USER_ME,
                "timeline",
                "2026-11-29T10:02:00Z",
                None,
            ),
        ];

        // Case A: initial GET returns v1, pre-PUT freshness GET returns concurrent external RapidRAW edit v2.
        st.metadata.insert(
            id_updated_at.to_string(),
            MockMetadataRecord {
                value: json!({ "version": 1, "rating": 2 }),
                updated_at: "2026-11-29T10:00:00.000Z".to_string(),
                etag: "\"etag-a-v1\"".to_string(),
            },
        );
        st.metadata_get_script.insert(
            id_updated_at.to_string(),
            VecDeque::from([
                MockMetadataGetAction::ReturnCurrent,
                MockMetadataGetAction::MutateCurrentAndReturn(MockMetadataRecord {
                    value: json!({
                        "version": 1,
                        "rating": 2,
                        "adjustments": { "exposure": 1.35, "highlights": -40 },
                        "tags": ["rapidraw:external-edit"]
                    }),
                    updated_at: "2026-11-29T10:01:00.000Z".to_string(),
                    etag: "\"etag-a-v2\"".to_string(),
                }),
            ]),
        );

        // Case B: PUT returns 412 Precondition Failed on first attempt, then succeeds on retry.
        st.metadata.insert(
            id_412.to_string(),
            MockMetadataRecord {
                value: json!({
                    "version": 1,
                    "rating": 3,
                    "adjustments": { "contrast": 22 },
                    "tags": ["user:keep"]
                }),
                updated_at: "2026-11-29T10:05:00.000Z".to_string(),
                etag: "\"etag-b-v1\"".to_string(),
            },
        );
        st.metadata_put_script.insert(
            id_412.to_string(),
            VecDeque::from([
                MockMetadataPutAction::ReturnStatus(412, "ETag mismatch".to_string()),
                MockMetadataPutAction::EnforceIfMatch,
            ]),
        );

        // Case C: PUT returns 409 Conflict.
        st.metadata.insert(
            id_409.to_string(),
            MockMetadataRecord {
                value: json!({
                    "version": 1,
                    "rating": 1,
                    "adjustments": { "shadows": 18 }
                }),
                updated_at: "2026-11-29T10:06:00.000Z".to_string(),
                etag: "\"etag-c-v1\"".to_string(),
            },
        );
        st.metadata_put_script.insert(
            id_409.to_string(),
            VecDeque::from([MockMetadataPutAction::ReturnStatus(
                409,
                "Concurrent metadata write".to_string(),
            )]),
        );
    });

    let immich = Arc::new(ImmichState::new());
    let session = immich
        .get_or_connect_with_api_key(&server.settings(), TEST_API_KEY)
        .await
        .expect("connect to mock server");
    let listing = fetch_listing(
        &session.client,
        &ImmichSourceFilter::NotInAlbum { label: None },
    )
    .await
    .expect("fetch listing");
    let _gen = immich.next_generation();
    immich.set_active_listing(listing);

    // --- Case A: updatedAt conflict aborts BEFORE PUT, then clean retry preserves remote adjustments ---
    let path_a = immich_path(id_updated_at);
    let err_a = mutate_immich_metadata(&immich, None, vec![path_a.clone()], |meta| {
        meta.flag = Some(ImageFlag::Pick);
        set_color_label(meta, Some("blue"));
    })
    .await
    .unwrap_err();
    assert!(err_a.contains("Conflict"), "got: {err_a}");
    assert!(
        server
            .put_metadata_requests()
            .iter()
            .all(|(id, _, _)| id != id_updated_at),
        "PUT must not be sent after updatedAt conflict"
    );
    assert!(
        !immich.with_listing(|opt| opt.unwrap().mutated_paths.contains(&path_a)),
        "conflicted path must be unmarked"
    );

    // Retry succeeds on v2 and preserves remote adjustments + external tags.
    let retry_a = mutate_immich_metadata(&immich, None, vec![path_a], |meta| {
        meta.flag = Some(ImageFlag::Pick);
        set_color_label(meta, Some("blue"));
        assert!(set_series_tag(meta, "series:hdr:20261221-120000-000-1111"));
    })
    .await
    .expect("retry after updatedAt conflict succeeds");
    assert_eq!(retry_a.succeeded.len(), 1);
    assert!(retry_a.succeeded[0].1.has_edits);

    let (stored_a, sent_if_match_a) = server.with_state(|st| {
        let rec = st.metadata.get(id_updated_at).unwrap().value.clone();
        let hdr = st
            .put_metadata_requests
            .iter()
            .find(|(id, _, _)| id == id_updated_at)
            .and_then(|(_, h, _)| h.clone());
        (rec, hdr)
    });
    assert_eq!(sent_if_match_a.as_deref(), Some("\"etag-a-v2\""));
    assert_eq!(stored_a["flag"], "pick");
    assert_eq!(stored_a["adjustments"]["exposure"], 1.35);
    assert_eq!(stored_a["adjustments"]["highlights"], -40);
    let tags_a = stored_a["tags"].as_array().unwrap();
    assert!(tags_a.iter().any(|t| t == "rapidraw:external-edit"));
    assert!(tags_a.iter().any(|t| t == "color:blue"));
    assert!(
        tags_a
            .iter()
            .any(|t| t == "series:hdr:20261221-120000-000-1111")
    );

    // --- Case B: HTTP 412 Precondition Failed with If-Match, then successful retry ---
    let path_b = immich_path(id_412);
    let err_b = mutate_immich_metadata(&immich, None, vec![path_b.clone()], |meta| {
        meta.flag = Some(ImageFlag::Reject);
    })
    .await
    .unwrap_err();
    assert!(
        err_b.contains("Conflict") && err_b.contains("412"),
        "got: {err_b}"
    );
    assert!(!immich.with_listing(|opt| opt.unwrap().mutated_paths.contains(&path_b)));

    let retry_b = mutate_immich_metadata(&immich, None, vec![path_b], |meta| {
        meta.flag = Some(ImageFlag::Reject);
    })
    .await
    .expect("retry after 412 succeeds with matching If-Match");
    assert_eq!(retry_b.succeeded.len(), 1);
    let stored_b = server.with_state(|st| st.metadata.get(id_412).unwrap().value.clone());
    assert_eq!(stored_b["flag"], "reject");
    assert_eq!(stored_b["adjustments"]["contrast"], 22);

    // --- Case C: HTTP 409 Conflict fails closed and preserves remote adjustments ---
    let path_c = immich_path(id_409);
    let err_c = mutate_immich_metadata(&immich, None, vec![path_c], |meta| {
        meta.rating = 5;
    })
    .await
    .unwrap_err();
    assert!(
        err_c.contains("Conflict") && err_c.contains("409"),
        "got: {err_c}"
    );
    let stored_c = server.with_state(|st| st.metadata.get(id_409).unwrap().value.clone());
    assert_eq!(stored_c["rating"], 1);
    assert_eq!(stored_c["adjustments"]["shadows"], 18);
}

#[tokio::test]
async fn rs085_mutate_immich_metadata_partial_failure_reports_exact_succeeded_and_failed_assets() {
    let server = MockImmichServer::start().await;
    let ok_id = "11111111-1111-4111-8111-111111111111";
    let fail_id = "22222222-2222-4222-8222-222222222222";

    server.with_state(|st| {
        st.assets = vec![
            mock_asset_json(
                ok_id,
                "OK.ARW",
                USER_ME,
                "timeline",
                "2026-11-29T10:00:00Z",
                None,
            ),
            mock_asset_json(
                fail_id,
                "FAIL.ARW",
                USER_ME,
                "timeline",
                "2026-11-29T10:01:00Z",
                None,
            ),
        ];
        st.metadata_get_script.insert(
            fail_id.to_string(),
            VecDeque::from([MockMetadataGetAction::Return500(
                "simulated metadata outage".to_string(),
            )]),
        );
    });

    let immich = Arc::new(ImmichState::new());
    let session = immich
        .get_or_connect_with_api_key(&server.settings(), TEST_API_KEY)
        .await
        .expect("connect to mock server");
    let listing = fetch_listing(
        &session.client,
        &ImmichSourceFilter::NotInAlbum { label: None },
    )
    .await
    .expect("fetch listing");

    let coord = Arc::new(SourceCoord::new());
    let ticket = coord.begin_open_asset("immich:not-in-album").unwrap();
    let source_gen = coord.commit_open(ticket).unwrap();
    let _listing_gen = immich.next_generation();
    immich.set_active_listing(listing);

    let ok_path = immich_path(ok_id);
    let fail_path = immich_path(fail_id);

    let batch = mutate_immich_metadata(
        &immich,
        Some((&coord, source_gen)),
        vec![ok_path.clone(), fail_path.clone()],
        |meta| {
            meta.flag = Some(ImageFlag::Pick);
            meta.rating = 4;
        },
    )
    .await
    .expect("partial failure returns detailed batch result");

    assert_eq!(batch.succeeded.len(), 1);
    assert_eq!(batch.succeeded[0].0, ok_path);
    assert_eq!(batch.succeeded[0].1.flag, Some(ImageFlag::Pick));
    assert_eq!(batch.succeeded[0].1.rating, 4);
    assert_eq!(batch.failed, vec![fail_path.clone()]);
    assert_eq!(batch.errors.len(), 1);
    assert!(batch.errors[0].contains("500"), "got: {:?}", batch.errors);

    // Succeeded path stays cached and marked; failed path is unmarked for future background sync.
    let (ok_marked, fail_marked, ok_cached_rating) = immich.with_listing(|opt| {
        let l = opt.unwrap();
        (
            l.mutated_paths.contains(&ok_path),
            l.mutated_paths.contains(&fail_path),
            l.sidecars.get(&ok_path).map(|s| s.rating),
        )
    });
    assert!(ok_marked);
    assert!(!fail_marked);
    assert_eq!(ok_cached_rating, Some(4));
}

#[tokio::test]
async fn rs085_session_and_album_switch_mid_mutation_fences_put_and_prevents_cross_listing_pollution()
 {
    let server = MockImmichServer::start().await;
    let album_1 = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let album_2 = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let asset_1 = "11111111-1111-4111-8111-111111111111";
    let asset_2 = "22222222-2222-4222-8222-222222222222";

    let get_entered = Arc::new(Notify::new());
    let release_get = Arc::new(Notify::new());

    server.with_state(|st| {
        st.albums = vec![
            json!({ "id": album_1, "albumName": "Album 1", "assetCount": 1 }),
            json!({ "id": album_2, "albumName": "Album 2", "assetCount": 1 }),
        ];
        st.album_assets
            .insert(album_1.to_string(), vec![asset_1.to_string()]);
        st.album_assets
            .insert(album_2.to_string(), vec![asset_2.to_string()]);
        st.assets = vec![
            mock_asset_json(
                asset_1,
                "A1.ARW",
                USER_ME,
                "timeline",
                "2026-11-29T10:00:00Z",
                None,
            ),
            mock_asset_json(
                asset_2,
                "A2.ARW",
                USER_ME,
                "timeline",
                "2026-11-29T10:05:00Z",
                None,
            ),
        ];
        st.metadata_get_barrier = Some((
            asset_1.to_string(),
            Arc::clone(&get_entered),
            Arc::clone(&release_get),
        ));
    });

    let immich = Arc::new(ImmichState::new());
    let session = immich
        .get_or_connect_with_api_key(&server.settings(), TEST_API_KEY)
        .await
        .expect("connect to mock server");
    let listing_1 = fetch_listing(
        &session.client,
        &ImmichSourceFilter::Album {
            album_id: album_1.to_string(),
            album_name: "Album 1".to_string(),
        },
    )
    .await
    .expect("fetch album 1");
    let listing_2 = fetch_listing(
        &session.client,
        &ImmichSourceFilter::Album {
            album_id: album_2.to_string(),
            album_name: "Album 2".to_string(),
        },
    )
    .await
    .expect("fetch album 2");

    let coord = Arc::new(SourceCoord::new());
    let t1 = coord.begin_open_asset("immich:album:album-1").unwrap();
    let gen1 = coord.commit_open(t1).unwrap();
    let epoch1 = immich.current_session_epoch();
    let listing_gen1 = immich.next_generation();
    immich.set_active_listing(listing_1);

    let path_1 = immich_path(asset_1);
    let path_2 = immich_path(asset_2);

    // Start mutation against Album 1 (G1); mock server pauses its initial GET on `get_entered`.
    let immich_bg = Arc::clone(&immich);
    let coord_bg = Arc::clone(&coord);
    let path_1_bg = path_1.clone();
    let mutation_task = tokio::spawn(async move {
        mutate_immich_metadata(
            &immich_bg,
            Some((&coord_bg, gen1)),
            vec![path_1_bg],
            |meta| meta.flag = Some(ImageFlag::Pick),
        )
        .await
    });

    // Deterministically wait until the mutation task is mid-flight inside GET.
    get_entered.notified().await;

    // Switch to Album 2 (G2) mid-mutation.
    let t2 = coord.begin_open_asset("immich:album:album-2").unwrap();
    let gen2 = coord.commit_open(t2).unwrap();
    assert!(gen2 > gen1);
    let _listing_gen2 = immich.next_generation();
    immich.set_active_listing(listing_2);

    // Stale `mark_mutated_if_current` with old listing_gen1 must reject without polluting Album 2.
    assert!(
        immich
            .mark_mutated_if_current(listing_gen1, epoch1, &[path_1, path_2])
            .is_err()
    );

    // Release the paused GET; the stale mutation must abort BEFORE sending PUT.
    release_get.notify_one();
    let mutation_err = mutation_task
        .await
        .expect("join mutation task")
        .unwrap_err();
    assert!(
        mutation_err.contains("Source changed") || mutation_err.contains("changed"),
        "expected fence abort error, got: {mutation_err}"
    );
    assert!(
        server.put_metadata_requests().is_empty(),
        "stale mid-flight mutation must not send PUT after album switch"
    );

    // Album 2 listing must remain completely clean.
    let (label, sidecars_empty, mutated_empty) = immich.with_listing(|opt| {
        let l = opt.unwrap();
        (
            l.source_label.clone(),
            l.sidecars.is_empty(),
            l.mutated_paths.is_empty(),
        )
    });
    assert_eq!(label, "Album 2");
    assert!(sidecars_empty);
    assert!(mutated_empty);
    assert_eq!(coord.current_generation(), gen2);
}

#[tokio::test]
async fn rs085_generation_fencing_ignores_stale_or_pre_open_metadata_and_invalidated_sessions() {
    let server = MockImmichServer::start().await;
    let asset_b = "22222222-2222-4222-8222-222222222222";
    server.with_state(|st| {
        st.assets = vec![mock_asset_json(
            asset_b,
            "B.ARW",
            USER_ME,
            "timeline",
            "2026-11-29T12:00:00Z",
            None,
        )];
    });

    let coord = SourceCoord::new();
    let immich = ImmichState::new();

    // 1. Metadata arriving before any open completes is ignored.
    let pre_open_gen = immich.current_generation();
    let stale_summary = SidecarSummary {
        flag: Some(ImageFlag::Reject),
        rating: 1,
        color_label: Some("red".to_string()),
        has_edits: false,
        series_tags: Vec::new(),
    };
    assert!(!immich.apply_background_metadata(
        pre_open_gen,
        &immich_path(asset_b),
        stale_summary.clone()
    ));

    // 2. Slow open A starts, then fast open B supersedes and commits first.
    let slow_a = coord.begin_open_asset("immich:album:slow-a").unwrap();
    assert!(
        coord.verify_generation(None).is_err(),
        "pending open must fence mutations until commit"
    );

    let fast_b = coord.begin_open_asset("immich:album:fast-b").unwrap();
    let gen_b = coord.commit_open(fast_b).unwrap();
    assert!(
        coord.commit_open(slow_a).is_err(),
        "slow open A must fail to commit after fast open B won"
    );

    let session = immich
        .get_or_connect_with_api_key(&server.settings(), TEST_API_KEY)
        .await
        .expect("connect to mock server");
    let epoch_b = immich.current_session_epoch();
    let listing_b = fetch_listing(
        &session.client,
        &ImmichSourceFilter::NotInAlbum { label: None },
    )
    .await
    .expect("fetch listing B");
    let listing_gen_b = immich.next_generation();
    immich.set_active_listing(listing_b);

    // 3. Stale (pre-open) and future generations are ignored by ImmichState.
    let path_b = immich_path(asset_b);
    assert!(!immich.apply_background_metadata(pre_open_gen, &path_b, stale_summary.clone()));
    assert!(!immich.apply_background_metadata(listing_gen_b + 1, &path_b, stale_summary.clone()));
    assert!(immich.with_listing(|opt| opt.unwrap().sidecars.is_empty()));

    // 4. Matching generation applies cleanly, then user mutation blocks slower background overwrite.
    let valid_bg = SidecarSummary {
        flag: Some(ImageFlag::Pick),
        rating: 4,
        color_label: Some("green".to_string()),
        has_edits: true,
        series_tags: Vec::new(),
    };
    assert!(immich.apply_background_metadata(listing_gen_b, &path_b, valid_bg.clone()));
    assert_eq!(
        immich.with_listing(|opt| opt.unwrap().sidecars.get(&path_b).cloned()),
        Some(valid_bg)
    );

    assert_eq!(
        immich
            .mark_mutated_if_current(listing_gen_b, epoch_b, std::slice::from_ref(&path_b))
            .unwrap(),
        vec![true]
    );
    assert!(
        !immich.apply_background_metadata(listing_gen_b, &path_b, stale_summary.clone()),
        "background metadata must not overwrite user-mutated path"
    );

    // 5. Session invalidation bumps epoch + generation, clears active scope, and fences old state.
    immich.invalidate_session().await;
    assert_ne!(immich.current_session_epoch(), epoch_b);
    assert_ne!(immich.current_generation(), listing_gen_b);
    assert!(immich.current_session().await.is_none());
    assert!(!immich.is_active_listing_asset(asset_b));
    assert!(!immich.apply_background_metadata(listing_gen_b, &path_b, stale_summary));
    assert!(
        immich
            .mark_mutated_if_current(listing_gen_b, epoch_b, std::slice::from_ref(&path_b))
            .is_err()
    );

    // SourceCoord invalidation fences stale committed generation too.
    let inv_gen = coord.invalidate();
    assert!(inv_gen > gen_b);
    assert!(coord.verify_generation(Some(gen_b)).is_err());
    assert!(coord.verify_generation(Some(inv_gen)).is_err());
}
