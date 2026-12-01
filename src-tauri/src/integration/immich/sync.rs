use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinSet;

use crate::sidecar::{ImageMetadata, SidecarSummary};

use super::client::RAPIDRAW_METADATA_KEY;
use super::{ImmichState, parse_immich_path};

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

/// Mutates RapidRAW `"rapidraw"` metadata on one or more active Immich assets (`immich://<uuid>`),
/// using bounded parallelism for multi-select batches and marking mutated paths so slower
/// background metadata fetches never overwrite newer user actions.
pub async fn mutate_immich_metadata<F>(
    immich: &Arc<ImmichState>,
    paths: Vec<String>,
    mutate: F,
) -> Result<Vec<(String, SidecarSummary)>, String>
where
    F: Fn(&mut ImageMetadata) + Send + Sync + 'static,
{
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
                "Shared photo owned by another Immich user — metadata is read-only.".to_string(),
            );
        }
    }

    // Mark paths mutated immediately so in-flight background metadata loads cannot overwrite them
    for p in &paths {
        immich.mark_mutated(p);
    }

    let mutate = Arc::new(mutate);
    let sem = Arc::new(Semaphore::new(MUTATION_CONCURRENCY));
    let mut set = JoinSet::new();

    for (idx, (path, asset_id)) in paths.into_iter().zip(asset_ids).enumerate() {
        let sem_inner = Arc::clone(&sem);
        let immich_inner = Arc::clone(immich);
        let client = session.client.clone();
        let mutate_inner = Arc::clone(&mutate);

        set.spawn(async move {
            let _permit = sem_inner.acquire_owned().await.map_err(|e| e.to_string())?;
            let lock = asset_lock(&asset_id);
            let _guard = lock.lock().await;

            let existing = client
                .get_metadata(&asset_id, RAPIDRAW_METADATA_KEY)
                .await?
                .map(|entry| entry.value);

            let (payload, summary) =
                prepare_shared_rapidraw_payload(existing, |meta| mutate_inner(meta))?;
            if let Some(val) = payload {
                client
                    .set_metadata(&asset_id, RAPIDRAW_METADATA_KEY, &val)
                    .await?;
            }

            immich_inner.with_listing_mut(|opt| {
                if let Some(l) = opt {
                    l.sidecars.insert(path.clone(), summary.clone());
                }
            });
            Ok::<(usize, String, SidecarSummary), String>((idx, path, summary))
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        let item = joined.map_err(|e| format!("Metadata sync aborted: {e}"))??;
        ordered.push(item);
    }
    ordered.sort_by_key(|(idx, _, _)| *idx);

    Ok(ordered
        .into_iter()
        .map(|(_, path, summary)| (path, summary))
        .collect())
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
}
