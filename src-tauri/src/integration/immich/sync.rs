use serde::Serialize;
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinSet;

use crate::sidecar::{ImageMetadata, SidecarSummary};

use super::client::{ImmichClient, RAPIDRAW_METADATA_KEY};
use super::{ImmichState, parse_immich_path};

/// Per-path outcome of a local or Immich sidecar mutation batch (RS-011, RS-012, RS-015).
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SidecarMutationBatchResult {
    pub succeeded: Vec<(String, SidecarSummary)>,
    pub previous: Vec<(String, SidecarSummary)>,
    pub failed: Vec<String>,
    pub errors: Vec<String>,
}

const ASSET_LOCK_STRIPES: usize = 64;
const MUTATION_CONCURRENCY: usize = 6;
static ASSET_LOCKS: OnceLock<Vec<Arc<AsyncMutex<()>>>> = OnceLock::new();

fn asset_lock(asset_id: &str) -> Arc<AsyncMutex<()>> {
    let stripes = ASSET_LOCKS.get_or_init(|| {
        (0..ASSET_LOCK_STRIPES)
            .map(|_| Arc::new(AsyncMutex::new(())))
            .collect()
    });
    let mut hasher = DefaultHasher::new();
    asset_id.hash(&mut hasher);
    let idx = (hasher.finish() as usize) % ASSET_LOCK_STRIPES;
    Arc::clone(&stripes[idx])
}

/// Applies `mutate` non-destructively to an existing RapidRAW `"rapidraw"` metadata JSON value
/// and prepares the exact payload format expected by `CyberTimon/RapidRAW`:
/// - Preserves existing `adjustments`, non-color `tags`, `version`, and unknown `extra` fields.
/// - Strips `"exif"` before pushing (matching RapidRAW `sync.rs::shared()`).
/// - Avoids creating a brand-new empty entry when no remote metadata existed yet.
/// - When remote metadata already existed and culling fields are cleared, still writes the cleared
///   JSON so RapidRAW pulls a newer `updatedAt` and clears its local cached flag/rating cleanly.
pub fn prepare_shared_rapidraw_payload<F>(
    existing: Option<Value>,
    mutate: F,
) -> Result<(Option<Value>, SidecarSummary), String>
where
    F: FnOnce(&mut ImageMetadata),
{
    let had_existing = existing.is_some();
    let mut meta: ImageMetadata = match existing {
        Some(val) => serde_json::from_value(val)
            .map_err(|e| format!("Failed to parse existing Immich metadata: {e}"))?,
        None => ImageMetadata::default(),
    };

    mutate(&mut meta);
    let summary = meta.summary();

    if !had_existing && meta.is_strictly_empty() {
        return Ok((None, summary));
    }

    let mut value =
        serde_json::to_value(&meta).map_err(|e| format!("Failed to serialize metadata: {e}"))?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("exif");
    }

    Ok((Some(value), summary))
}

fn verify_mutation_fence(
    immich: &ImmichState,
    listing_gen: u64,
    session_epoch: u64,
    source_coord: Option<&(Arc<crate::source_coord::SourceCoord>, u64)>,
) -> Result<(), String> {
    if let Some((coord, expected_gen)) = source_coord {
        coord.verify_generation(Some(*expected_gen))?;
    }
    if immich.current_generation() != listing_gen || immich.current_session_epoch() != session_epoch
    {
        return Err("Immich view or session changed during metadata mutation.".to_string());
    }
    Ok(())
}

/// Performs a single-asset read-modify-check-write cycle under `asset_lock(&asset_id)` with
/// optimistic concurrency verification (`updatedAt`/value/ETag freshness check + `If-Match`)
/// and post-await generation/epoch fencing (RS-048, RS-050).
///
/// The optional `between_get_and_put` hook runs between the initial `GET` and the pre-`PUT`
/// freshness check so tests can deterministically inject concurrent remote edits or source switches.
#[allow(clippy::too_many_arguments)]
async fn mutate_single_asset_with_hook<F, H, HFut>(
    client: &ImmichClient,
    immich: &ImmichState,
    listing_gen: u64,
    session_epoch: u64,
    source_coord: Option<&(Arc<crate::source_coord::SourceCoord>, u64)>,
    asset_id: &str,
    mutate: &F,
    between_get_and_put: Option<H>,
) -> Result<(SidecarSummary, SidecarSummary), String>
where
    F: Fn(&mut ImageMetadata),
    H: FnOnce() -> HFut,
    HFut: std::future::Future<Output = ()>,
{
    let lock = asset_lock(asset_id);
    let _guard = lock.lock().await;

    // 1. Re-verify source/view/session fence before issuing initial GET.
    verify_mutation_fence(immich, listing_gen, session_epoch, source_coord)?;

    // 2. Perform initial GET and capture updatedAt, ETag, and JSON value.
    let initial_entry = client.get_metadata(asset_id, RAPIDRAW_METADATA_KEY).await?;
    let initial_updated_at = initial_entry.as_ref().map(|e| e.updated_at.clone());
    let initial_etag = initial_entry.as_ref().and_then(|e| e.etag.clone());
    let initial_value = initial_entry.map(|e| e.value);

    // 3. Parse prev_summary fail-closed and build the updated RapidRAW payload.
    let prev_summary = match initial_value.as_ref() {
        Some(val) => serde_json::from_value::<ImageMetadata>(val.clone())
            .map_err(|e| format!("Failed to parse existing Immich metadata: {e}"))?
            .summary(),
        None => SidecarSummary::default(),
    };

    let (payload, summary) =
        prepare_shared_rapidraw_payload(initial_value.clone(), |meta| mutate(meta))?;

    // 4. If a write is needed, verify fence & remote freshness immediately before PUT.
    if let Some(val) = payload {
        if let Some(hook) = between_get_and_put {
            hook().await;
        }

        verify_mutation_fence(immich, listing_gen, session_epoch, source_coord)?;

        let latest_entry = client.get_metadata(asset_id, RAPIDRAW_METADATA_KEY).await?;
        let latest_updated_at = latest_entry.as_ref().map(|e| e.updated_at.clone());
        let latest_etag = latest_entry.as_ref().and_then(|e| e.etag.clone());
        let latest_value = latest_entry.map(|e| e.value);

        if latest_updated_at != initial_updated_at
            || latest_value != initial_value
            || latest_etag != initial_etag
        {
            return Err(format!(
                "Conflict: remote RapidRAW metadata for {asset_id} was modified externally between read and write — aborting to preserve newer remote edits."
            ));
        }

        verify_mutation_fence(immich, listing_gen, session_epoch, source_coord)?;

        client
            .set_metadata_conditional(
                asset_id,
                RAPIDRAW_METADATA_KEY,
                &val,
                initial_etag.as_deref(),
            )
            .await?;
    }

    Ok((prev_summary, summary))
}

/// Mutates RapidRAW `"rapidraw"` metadata on Immich for the given `immich://<uuid>` paths,
/// collecting ALL task outcomes (never aborting on first error), unmarking failed paths so
/// background sync is not permanently blocked, detecting concurrent remote RapidRAW edits
/// (`RS-048`), and fencing all pre-PUT / post-await writes against source/session changes (`RS-050`).
pub async fn mutate_immich_metadata<F>(
    immich: &Arc<ImmichState>,
    source_coord: Option<(&Arc<crate::source_coord::SourceCoord>, u64)>,
    paths: Vec<String>,
    mutate: F,
) -> Result<SidecarMutationBatchResult, String>
where
    F: Fn(&mut ImageMetadata) + Send + Sync + 'static,
{
    mutate_immich_metadata_with_hook(
        immich,
        source_coord,
        paths,
        mutate,
        None::<Arc<fn(String) -> std::future::Ready<()>>>,
    )
    .await
}

async fn mutate_immich_metadata_with_hook<F, H, HFut>(
    immich: &Arc<ImmichState>,
    source_coord: Option<(&Arc<crate::source_coord::SourceCoord>, u64)>,
    paths: Vec<String>,
    mutate: F,
    between_get_and_put: Option<Arc<H>>,
) -> Result<SidecarMutationBatchResult, String>
where
    F: Fn(&mut ImageMetadata) + Send + Sync + 'static,
    H: Fn(String) -> HFut + Send + Sync + 'static,
    HFut: std::future::Future<Output = ()> + Send + 'static,
{
    if let Some((coord, expected_gen)) = source_coord {
        coord.verify_generation(Some(expected_gen))?;
    }

    let listing_gen = immich.current_generation();
    let session_epoch = immich.current_session_epoch();
    let mut asset_ids = Vec::with_capacity(paths.len());
    for p in &paths {
        let id = parse_immich_path(p).ok_or_else(|| format!("Invalid Immich asset path: {p}"))?;
        if !immich.is_active_listing_asset(id) {
            return Err("Immich asset is outside the active view.".to_string());
        }
        asset_ids.push(id.to_string());
    }

    let session = immich
        .current_session()
        .await
        .ok_or_else(|| "No active Immich connection.".to_string())?;

    let coord_owned = source_coord.map(|(c, g)| (Arc::clone(c), g));

    // Atomically verify fence, check asset ownership, and mark paths mutated under
    // `state_commit_lock` (when available) so a concurrent `open_immich_source` can never
    // be polluted with stale `mutated_paths` (RS-012, RS-050).
    let newly_marked: Vec<bool> = {
        let _commit_guard = coord_owned.as_ref().map(|(coord, _)| {
            coord
                .state_commit_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });

        verify_mutation_fence(immich, listing_gen, session_epoch, coord_owned.as_ref())?;

        // Check asset ownership before mutating (shared assets owned by another user are read-only)
        if !session.user_id.is_empty() {
            let foreign = immich.with_listing(|opt| {
                let Some(l) = opt else {
                    return false;
                };
                asset_ids.iter().any(|id| {
                    l.assets_by_id
                        .get(id)
                        .is_some_and(|a| !a.owner_id.is_empty() && a.owner_id != session.user_id)
                })
            });
            if foreign {
                return Err(
                    "Shared photo owned by another Immich user — metadata is read-only."
                        .to_string(),
                );
            }
        }

        // Mark paths mutated immediately so in-flight background metadata loads cannot overwrite them.
        // Track which paths were newly marked so a failed write only clears its own mark (RS-012).
        immich.mark_mutated_if_current(listing_gen, session_epoch, &paths)?
    };

    let mutate = Arc::new(mutate);
    let sem = Arc::new(Semaphore::new(MUTATION_CONCURRENCY));
    let mut set = JoinSet::new();

    for (idx, ((path, asset_id), was_newly_marked)) in paths
        .into_iter()
        .zip(asset_ids)
        .zip(newly_marked)
        .enumerate()
    {
        let sem_inner = Arc::clone(&sem);
        let immich_inner = Arc::clone(immich);
        let client = session.client.clone();
        let mutate_inner = Arc::clone(&mutate);
        let coord_inner = coord_owned.clone();
        let hook_inner = between_get_and_put.clone();

        set.spawn(async move {
            let hook_for_asset = hook_inner.map(|h| {
                let id = asset_id.clone();
                move || h(id)
            });
            let result = async {
                let _permit = sem_inner.acquire_owned().await.map_err(|e| e.to_string())?;
                mutate_single_asset_with_hook(
                    &client,
                    &immich_inner,
                    listing_gen,
                    session_epoch,
                    coord_inner.as_ref(),
                    &asset_id,
                    mutate_inner.as_ref(),
                    hook_for_asset,
                )
                .await
            }
            .await;

            match result {
                Ok((prev_summary, summary)) => {
                    let _commit_guard = coord_inner.as_ref().map(|(coord, _)| {
                        coord
                            .state_commit_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    });
                    if verify_mutation_fence(
                        &immich_inner,
                        listing_gen,
                        session_epoch,
                        coord_inner.as_ref(),
                    )
                    .is_ok()
                    {
                        immich_inner.with_listing_mut(|opt| {
                            if immich_inner.current_generation() == listing_gen
                                && immich_inner.current_session_epoch() == session_epoch
                                && let Some(l) = opt
                            {
                                l.sidecars.insert(path.clone(), summary.clone());
                            }
                        });
                    }
                    (idx, path, Ok((prev_summary, summary)))
                }
                Err(err) => {
                    if was_newly_marked {
                        let _commit_guard = coord_inner.as_ref().map(|(coord, _)| {
                            coord
                                .state_commit_lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                        });
                        if verify_mutation_fence(
                            &immich_inner,
                            listing_gen,
                            session_epoch,
                            coord_inner.as_ref(),
                        )
                        .is_ok()
                        {
                            immich_inner.with_listing_mut(|opt| {
                                if immich_inner.current_generation() == listing_gen
                                    && immich_inner.current_session_epoch() == session_epoch
                                    && let Some(l) = opt
                                {
                                    l.mutated_paths.remove(&path);
                                }
                            });
                        }
                    }
                    (idx, path, Err(err))
                }
            }
        });
    }

    let mut ordered_ok = Vec::new();
    let mut failed = Vec::new();
    let mut errors = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((idx, path, Ok((prev_summary, summary)))) => {
                ordered_ok.push((idx, path, prev_summary, summary))
            }
            Ok((_, path, Err(err))) => {
                failed.push(path);
                errors.push(err);
            }
            Err(join_err) => {
                errors.push(format!("Metadata sync task aborted: {join_err}"));
            }
        }
    }
    ordered_ok.sort_by_key(|(idx, _, _, _)| *idx);

    let mut succeeded = Vec::with_capacity(ordered_ok.len());
    let mut previous = Vec::with_capacity(ordered_ok.len());
    for (_, path, prev_summary, summary) in ordered_ok {
        previous.push((path.clone(), prev_summary));
        succeeded.push((path, summary));
    }

    if succeeded.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }

    Ok(SidecarMutationBatchResult {
        succeeded,
        previous,
        failed,
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidecar::{ImageFlag, set_color_label};
    use serde_json::json;

    #[test]
    fn preserves_rapidraw_adjustments_and_strips_exif() {
        let remote = json!({
            "version": 1,
            "rating": 2,
            "adjustments": {
                "exposure": 0.65,
                "highlights": -30,
                "masks": [{"id": "sky", "enabled": true}]
            },
            "tags": ["user:holiday", "color:blue"],
            "exif": {"Model": "ILCE-7M4"},
            "title": "Sunset"
        });

        let (payload, summary) = prepare_shared_rapidraw_payload(Some(remote), |meta| {
            meta.flag = Some(ImageFlag::Pick);
            meta.rating = 5;
            set_color_label(meta, Some("green"));
        })
        .unwrap();

        assert_eq!(summary.flag, Some(ImageFlag::Pick));
        assert_eq!(summary.rating, 5);
        assert_eq!(summary.color_label.as_deref(), Some("green"));
        assert!(summary.has_edits);

        let val = payload.expect("must write updated payload");
        assert!(
            val.get("exif").is_none(),
            "exif must be stripped like RapidRAW sync.rs::shared()"
        );
        assert_eq!(val["flag"], "pick");
        assert_eq!(val["rating"], 5);
        assert_eq!(val["adjustments"]["exposure"], 0.65);
        assert_eq!(val["adjustments"]["masks"][0]["id"], "sky");
        assert_eq!(val["title"], "Sunset");
        let tags = val["tags"].as_array().unwrap();
        assert!(tags.iter().any(|t| t == "user:holiday"));
        assert!(tags.iter().any(|t| t == "color:green"));
        assert!(!tags.iter().any(|t| t == "color:blue"));
    }

    #[test]
    fn skips_writing_when_no_remote_exists_and_result_is_empty() {
        let (payload, summary) =
            prepare_shared_rapidraw_payload(None, |meta| meta.flag = None).unwrap();
        assert!(payload.is_none());
        assert_eq!(summary, SidecarSummary::default());
    }

    #[test]
    fn writes_cleared_payload_when_remote_existed_so_rapidraw_syncs_removal() {
        let remote = json!({
            "version": 1,
            "rating": 0,
            "flag": "pick",
            "adjustments": null
        });
        let (payload, summary) =
            prepare_shared_rapidraw_payload(Some(remote), |meta| meta.flag = None).unwrap();
        let val = payload.expect("must push cleared state so RapidRAW updates local cache");
        assert!(val.get("flag").is_none());
        assert_eq!(val["rating"], 0);
        assert_eq!(summary.flag, None);
    }

    #[tokio::test]
    async fn mutate_immich_metadata_returns_partial_results_and_unmarks_failed_paths() {
        use std::collections::{HashMap, HashSet};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        use crate::integration::immich::client::{ImmichAsset, ImmichClient};
        use crate::integration::immich::{ActiveImmichListing, ImmichSession, immich_path};

        let ok_id = "11111111-1111-4111-8111-111111111111";
        let fail_id = "22222222-2222-4222-8222-222222222222";

        // Tiny local HTTP mock server: ok_id returns 200, fail_id returns 500
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let ok_body = r#"[{"key":"rapidraw","value":{"flag":"pick"},"updatedAt":"2026-01-01T00:00:00Z"}]"#;
                    let response = if first_line.contains(fail_id) {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".to_string()
                    } else if first_line.starts_with("GET ") {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            ok_body.len(),
                            ok_body
                        )
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let immich = Arc::new(ImmichState::new());
        let client = ImmichClient::new(&format!("http://{addr}"), "test-key", false).unwrap();
        let epoch = immich.current_session_epoch();
        immich
            .install_session_if_current(
                epoch,
                Arc::new(ImmichSession {
                    client,
                    server_url: format!("http://{addr}"),
                    allow_invalid_certs: false,
                    user_id: "owner-1".to_string(),
                }),
            )
            .await
            .unwrap();

        let make_asset = |id: &str| ImmichAsset {
            id: id.to_string(),
            kind: "IMAGE".to_string(),
            original_file_name: format!("{id}.ARW"),
            original_path: None,
            file_modified_at: None,
            file_created_at: None,
            local_date_time: None,
            created_at: None,
            is_trashed: false,
            owner_id: "owner-1".to_string(),
            visibility: None,
            exif_info: None,
        };
        let mut assets_by_id = HashMap::new();
        assets_by_id.insert(ok_id.to_string(), make_asset(ok_id));
        assets_by_id.insert(fail_id.to_string(), make_asset(fail_id));
        immich.set_active_listing(ActiveImmichListing {
            source_label: "Test".to_string(),
            album_id: None,
            entries: Vec::new(),
            assets_by_id,
            sidecars: HashMap::new(),
            mutated_paths: HashSet::new(),
        });

        let ok_path = immich_path(ok_id);
        let fail_path = immich_path(fail_id);
        let res = mutate_immich_metadata(
            &immich,
            None,
            vec![ok_path.clone(), fail_path.clone()],
            |meta| meta.flag = Some(ImageFlag::Pick),
        )
        .await
        .unwrap();

        assert_eq!(res.succeeded.len(), 1);
        assert_eq!(res.succeeded[0].0, ok_path);
        assert_eq!(res.succeeded[0].1.flag, Some(ImageFlag::Pick));
        assert_eq!(res.failed, vec![fail_path.clone()]);
        assert_eq!(res.errors.len(), 1);

        // Succeeded path stays marked mutated; failed path must be unmarked so background sync can still populate it (RS-012)
        let (ok_marked, fail_marked) = immich.with_listing(|opt| {
            let l = opt.unwrap();
            (
                l.mutated_paths.contains(&ok_path),
                l.mutated_paths.contains(&fail_path),
            )
        });
        assert!(ok_marked);
        assert!(!fail_marked);

        server_task.abort();
    }

    async fn setup_test_immich(base_url: &str, asset_ids: &[&str]) -> Arc<ImmichState> {
        use crate::integration::immich::client::{ImmichAsset, ImmichClient};
        use crate::integration::immich::{ActiveImmichListing, ImmichSession};
        use std::collections::{HashMap, HashSet};

        let immich = Arc::new(ImmichState::new());
        let client = ImmichClient::new(base_url, "test-key", false).unwrap();
        let epoch = immich.current_session_epoch();
        immich
            .install_session_if_current(
                epoch,
                Arc::new(ImmichSession {
                    client,
                    server_url: base_url.to_string(),
                    allow_invalid_certs: false,
                    user_id: "owner-1".to_string(),
                }),
            )
            .await
            .unwrap();

        let mut assets_by_id = HashMap::new();
        for &id in asset_ids {
            assets_by_id.insert(
                id.to_string(),
                ImmichAsset {
                    id: id.to_string(),
                    kind: "IMAGE".to_string(),
                    original_file_name: format!("{id}.ARW"),
                    original_path: None,
                    file_modified_at: None,
                    file_created_at: None,
                    local_date_time: None,
                    created_at: None,
                    is_trashed: false,
                    owner_id: "owner-1".to_string(),
                    visibility: None,
                    exif_info: None,
                },
            );
        }
        immich.set_active_listing(ActiveImmichListing {
            source_label: "Test".to_string(),
            album_id: None,
            entries: Vec::new(),
            assets_by_id,
            sidecars: HashMap::new(),
            mutated_paths: HashSet::new(),
        });
        immich
    }

    async fn spawn_sync_mock_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(
                String,
                String,
                Vec<(String, String)>,
                String,
            ) -> (u16, Vec<(&'static str, String)>, Vec<u8>)
            + Send
            + Sync
            + 'static,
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

                    let mut headers = Vec::new();
                    let mut content_len = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vt = v.trim().to_string();
                            if kl == "content-length" {
                                content_len = vt.parse().unwrap_or(0);
                            }
                            headers.push((kl, vt));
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

                    let (status, resp_headers, resp_body) = handler(method, path, headers, body);
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        409 => "Conflict",
                        412 => "Precondition Failed",
                        _ => "Error",
                    };
                    let mut resp = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n");
                    for (k, v) in resp_headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str(&format!("Content-Length: {}\r\n\r\n", resp_body.len()));
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(&resp_body).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn detects_external_rapidraw_edit_between_get_and_put_and_aborts_without_put() {
        use crate::integration::immich::immich_path;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let asset_id = "33333333-3333-4333-8333-333333333333";
        let remote_state = Arc::new(Mutex::new(json!({
            "key": "rapidraw",
            "value": { "version": 1, "rating": 2 },
            "updatedAt": "2026-11-29T10:00:00.000Z"
        })));
        let put_count = Arc::new(AtomicUsize::new(0));

        let state_srv = Arc::clone(&remote_state);
        let puts_srv = Arc::clone(&put_count);
        let (base_url, server) = spawn_sync_mock_server(move |method, _path, _headers, body| {
            if method == "GET" {
                let current = state_srv.lock().unwrap().clone();
                return (
                    200,
                    vec![
                        ("Content-Type", "application/json".into()),
                        ("ETag", "\"etag-1\"".into()),
                    ],
                    serde_json::to_vec(&current).unwrap(),
                );
            }
            if method == "PUT" {
                puts_srv.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                *state_srv.lock().unwrap() = json!({
                    "key": "rapidraw",
                    "value": parsed["items"][0]["value"],
                    "updatedAt": "2026-11-29T10:05:00.000Z"
                });
                return (
                    200,
                    vec![("Content-Type", "application/json".into())],
                    br#"[{"key":"rapidraw","value":{},"updatedAt":"2026-11-29T10:05:00.000Z"}]"#
                        .to_vec(),
                );
            }
            (404, vec![], Vec::new())
        })
        .await;

        let immich = setup_test_immich(&base_url, &[asset_id]).await;
        let path = immich_path(asset_id);

        // Deterministically inject a concurrent external RapidRAW write between initial GET and pre-PUT check.
        let state_hook = Arc::clone(&remote_state);
        let hook = Arc::new(move |_id: String| {
            let state_hook = Arc::clone(&state_hook);
            async move {
                *state_hook.lock().unwrap() = json!({
                    "key": "rapidraw",
                    "value": {
                        "version": 1,
                        "rating": 2,
                        "adjustments": { "exposure": 1.25 },
                        "tags": ["rapidraw:external-edit"]
                    },
                    "updatedAt": "2026-11-29T10:01:00.000Z"
                });
            }
        });

        let err = mutate_immich_metadata_with_hook(
            &immich,
            None,
            vec![path.clone()],
            |meta| meta.flag = Some(ImageFlag::Pick),
            Some(hook),
        )
        .await
        .unwrap_err();

        assert!(
            err.contains("Conflict"),
            "expected conflict error, got: {err}"
        );
        assert_eq!(
            put_count.load(Ordering::SeqCst),
            0,
            "PUT must not be sent after external modification"
        );

        // Remote RapidRAW adjustments and tags must remain intact.
        let preserved = remote_state.lock().unwrap().clone();
        assert_eq!(preserved["value"]["adjustments"]["exposure"], 1.25);
        assert_eq!(preserved["value"]["tags"][0], "rapidraw:external-edit");

        // Failed path must be unmarked in active listing.
        let is_marked = immich.with_listing(|opt| opt.unwrap().mutated_paths.contains(&path));
        assert!(!is_marked, "conflicted path must be unmarked");

        server.abort();

        // Also verify `mutate_immich_metadata` directly detects `None -> Some` concurrent creation.
        let create_id = "66666666-6666-4666-8666-666666666666";
        let get_calls = Arc::new(AtomicUsize::new(0));
        let put_calls_2 = Arc::new(AtomicUsize::new(0));
        let gets_srv = Arc::clone(&get_calls);
        let puts_srv_2 = Arc::clone(&put_calls_2);
        let (base_url_2, server_2) =
            spawn_sync_mock_server(move |method, _path, _headers, _body| {
                if method == "GET" {
                    let n = gets_srv.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return (404, vec![], Vec::new());
                    }
                    return (
                        200,
                        vec![("Content-Type", "application/json".into())],
                        br#"{"key":"rapidraw","value":{"version":1,"adjustments":{"contrast":15},"tags":["rapidraw:created"]},"updatedAt":"2026-11-29T10:02:00.000Z"}"#.to_vec(),
                    );
                }
                if method == "PUT" {
                    puts_srv_2.fetch_add(1, Ordering::SeqCst);
                    return (
                        200,
                        vec![("Content-Type", "application/json".into())],
                        br#"[{"key":"rapidraw","value":{},"updatedAt":"2026-11-29T10:03:00.000Z"}]"#.to_vec(),
                    );
                }
                (404, vec![], Vec::new())
            })
            .await;

        let immich_2 = setup_test_immich(&base_url_2, &[create_id]).await;
        let path_2 = immich_path(create_id);
        let err_2 = mutate_immich_metadata(&immich_2, None, vec![path_2.clone()], |meta| {
            meta.flag = Some(ImageFlag::Pick);
        })
        .await
        .unwrap_err();
        assert!(err_2.contains("Conflict"), "got: {err_2}");
        assert_eq!(put_calls_2.load(Ordering::SeqCst), 0);
        let is_marked_2 = immich_2.with_listing(|opt| opt.unwrap().mutated_paths.contains(&path_2));
        assert!(!is_marked_2);

        server_2.abort();
    }

    #[tokio::test]
    async fn reports_conflict_on_http_412_precondition_failed_with_if_match() {
        use crate::integration::immich::immich_path;
        use std::sync::Mutex;

        let asset_id = "44444444-4444-4444-8444-444444444444";
        let seen_if_match = Arc::new(Mutex::new(None::<String>));
        let seen_srv = Arc::clone(&seen_if_match);

        let (base_url, server) = spawn_sync_mock_server(move |method, _path, headers, _body| {
            if method == "GET" {
                return (
                    200,
                    vec![
                        ("Content-Type", "application/json".into()),
                        ("ETag", "\"v42\"".into()),
                    ],
                    br#"{"key":"rapidraw","value":{"version":1,"rating":3},"updatedAt":"2026-11-29T10:00:00.000Z"}"#.to_vec(),
                );
            }
            if method == "PUT" {
                let hdr = headers
                    .iter()
                    .find(|(k, _)| k == "if-match")
                    .map(|(_, v)| v.clone());
                *seen_srv.lock().unwrap() = hdr;
                return (412, vec![], b"ETag mismatch".to_vec());
            }
            (404, vec![], Vec::new())
        })
        .await;

        let immich = setup_test_immich(&base_url, &[asset_id]).await;
        let path = immich_path(asset_id);

        let err = mutate_immich_metadata(&immich, None, vec![path.clone()], |meta| {
            meta.flag = Some(ImageFlag::Pick);
        })
        .await
        .unwrap_err();

        assert!(
            err.contains("Conflict") && err.contains("412"),
            "expected HTTP 412 conflict error, got: {err}"
        );
        assert_eq!(seen_if_match.lock().unwrap().as_deref(), Some("\"v42\""));

        let is_marked = immich.with_listing(|opt| opt.unwrap().mutated_paths.contains(&path));
        assert!(!is_marked);

        server.abort();
    }

    #[tokio::test]
    async fn aborts_before_put_when_source_generation_switches_while_awaiting() {
        use crate::integration::immich::{ActiveImmichListing, immich_path};
        use crate::source_coord::SourceCoord;
        use std::collections::{HashMap, HashSet};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let asset_id = "55555555-5555-4555-8555-555555555555";
        let put_count = Arc::new(AtomicUsize::new(0));
        let puts_srv = Arc::clone(&put_count);

        let (base_url, server) = spawn_sync_mock_server(move |method, _path, _headers, _body| {
            if method == "GET" {
                return (404, vec![], Vec::new());
            }
            if method == "PUT" {
                puts_srv.fetch_add(1, Ordering::SeqCst);
                return (
                    200,
                    vec![("Content-Type", "application/json".into())],
                    br#"[{"key":"rapidraw","value":{"flag":"pick"},"updatedAt":"2026-11-29T10:00:00Z"}]"#.to_vec(),
                );
            }
            (404, vec![], Vec::new())
        })
        .await;

        let immich = setup_test_immich(&base_url, &[asset_id]).await;
        let coord = Arc::new(SourceCoord::new());
        let t1 = coord.begin_open_asset("immich:album:A").unwrap();
        let gen1 = coord.commit_open(t1).unwrap();

        let path = immich_path(asset_id);

        // Simulate user switching to Album B while the mutation is awaiting between GET and PUT.
        let coord_hook = Arc::clone(&coord);
        let immich_hook = Arc::clone(&immich);
        let hook = Arc::new(move |_id: String| {
            let coord_hook = Arc::clone(&coord_hook);
            let immich_hook = Arc::clone(&immich_hook);
            async move {
                let t2 = coord_hook.begin_open_asset("immich:album:B").unwrap();
                let _gen2 = coord_hook.commit_open(t2).unwrap();
                immich_hook.next_generation();
                immich_hook.set_active_listing(ActiveImmichListing {
                    source_label: "Album B".to_string(),
                    album_id: None,
                    entries: Vec::new(),
                    assets_by_id: HashMap::new(),
                    sidecars: HashMap::new(),
                    mutated_paths: HashSet::new(),
                });
            }
        });

        let err = mutate_immich_metadata_with_hook(
            &immich,
            Some((&coord, gen1)),
            vec![path.clone()],
            |meta| meta.flag = Some(ImageFlag::Pick),
            Some(hook),
        )
        .await
        .unwrap_err();

        assert!(
            err.contains("Source changed") || err.contains("changed"),
            "expected generation-fence abort error, got: {err}"
        );
        assert_eq!(
            put_count.load(Ordering::SeqCst),
            0,
            "PUT must be aborted when source switches mid-flight (RS-050)"
        );

        // New Album B listing must remain completely untouched.
        let (label, sidecars_empty, mutated_empty) = immich.with_listing(|opt| {
            let l = opt.unwrap();
            (
                l.source_label.clone(),
                l.sidecars.is_empty(),
                l.mutated_paths.is_empty(),
            )
        });
        assert_eq!(label, "Album B");
        assert!(sidecars_empty);
        assert!(mutated_empty);

        server.abort();
    }
}
