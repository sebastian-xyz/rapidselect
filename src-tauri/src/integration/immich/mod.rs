pub mod browse;
pub mod client;
pub mod commands;
pub mod config;
pub mod sync;

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Mutex as AsyncMutex;

use crate::preview::{CachedImage, PreviewCache, ProtocolKind};
use crate::settings::AppSettings;
use crate::sidecar::SidecarSummary;

pub use browse::{
    ImmichEntry, ImmichMetadataBatchEvent, ImmichMetadataUpdate, ImmichSourceFilter,
    OpenImmichResponse, build_immich_shots, fetch_listing, map_immich_exif, spawn_metadata_loader,
};
pub use client::{
    ImmichAlbum, ImmichAsset, ImmichClient, ImmichConnectionInfo, ImmichExifInfo, ImmichStack,
    ImmichTimelineBucket, MIN_IMMICH_VERSION, RAPIDRAW_METADATA_KEY, is_valid_uuid,
};
pub use config::{
    ImmichConfigStatus, clear_api_key, config_status, load_api_key, normalize_server_url,
    save_api_key,
};
pub use sync::mutate_immich_metadata;

pub const IMMICH_PATH_PREFIX: &str = "immich://";
const THUMB_LOCK_STRIPES: usize = 64;

pub fn immich_path(asset_id: &str) -> String {
    format!("{IMMICH_PATH_PREFIX}{asset_id}")
}

pub fn parse_immich_path(path: &str) -> Option<&str> {
    let id = path.strip_prefix(IMMICH_PATH_PREFIX)?;
    is_valid_uuid(id).then_some(id)
}

#[derive(Clone)]
pub struct ImmichSession {
    pub client: ImmichClient,
    pub server_url: String,
    pub allow_invalid_certs: bool,
    pub user_id: String,
}

#[derive(Clone, Debug, Default)]
pub struct ActiveImmichListing {
    pub source_label: String,
    pub album_id: Option<String>,
    pub entries: Vec<ImmichEntry>,
    pub sidecars: HashMap<String, SidecarSummary>,
    pub assets_by_id: HashMap<String, ImmichAsset>,
    /// Tracks `immich://<id>` paths actively modified by the user during this session
    /// so slower in-flight background metadata fetches never overwrite newer user edits.
    pub mutated_paths: HashSet<String>,
}

pub struct ImmichState {
    session: AsyncMutex<Option<Arc<ImmichSession>>>,
    listing: Mutex<Option<ActiveImmichListing>>,
    allowed_assets: Mutex<HashSet<String>>,
    allowed_covers: Mutex<HashSet<String>>,
    thumb_locks: Vec<Arc<AsyncMutex<()>>>,
    generation: AtomicU64,
}

impl Default for ImmichState {
    fn default() -> Self {
        Self::new()
    }
}

impl ImmichState {
    pub fn new() -> Self {
        Self {
            session: AsyncMutex::new(None),
            listing: Mutex::new(None),
            allowed_assets: Mutex::new(HashSet::new()),
            allowed_covers: Mutex::new(HashSet::new()),
            thumb_locks: (0..THUMB_LOCK_STRIPES)
                .map(|_| Arc::new(AsyncMutex::new(())))
                .collect(),
            generation: AtomicU64::new(0),
        }
    }

    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub async fn current_session(&self) -> Option<Arc<ImmichSession>> {
        self.session.lock().await.clone()
    }

    pub fn thumb_lock_for(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let idx = (hasher.finish() as usize) % self.thumb_locks.len();
        Arc::clone(&self.thumb_locks[idx])
    }

    /// Fetches an Immich thumbnail or preview with per-asset async in-flight deduplication
    /// so concurrent `strip`/`thumb` or `prefetch`/`preview` requests share a single HTTP call.
    pub async fn fetch_image_cached(
        &self,
        cache: &PreviewCache,
        cache_kind: ProtocolKind,
        asset_id: &str,
        immich_size: &str,
    ) -> Result<CachedImage, String> {
        let cache_key = format!("immich::{asset_id}");
        if let Some(hit) = cache.try_get_cached(cache_kind, &cache_key) {
            return Ok(hit);
        }

        let lock_key = format!("{immich_size}::{asset_id}");
        let lock = self.thumb_lock_for(&lock_key);
        let _guard = lock.lock().await;

        if let Some(hit) = cache.try_get_cached(cache_kind, &cache_key) {
            return Ok(hit);
        }

        let session = self
            .current_session()
            .await
            .ok_or_else(|| "Immich session unavailable".to_string())?;
        let (bytes, mime) = session
            .client
            .fetch_thumbnail(asset_id, immich_size)
            .await?;
        let img = CachedImage {
            bytes: Arc::new(bytes),
            mime,
        };
        cache.put_cached(cache_kind, cache_key, img.clone());
        Ok(img)
    }

    pub async fn get_or_connect(
        &self,
        settings: &AppSettings,
    ) -> Result<Arc<ImmichSession>, String> {
        let raw_url = settings.immich_url.as_deref().unwrap_or_default().trim();
        if raw_url.is_empty() {
            return Err(
                "Immich is not configured yet. Please set the server URL and API key in Settings."
                    .to_string(),
            );
        }
        let server_url = normalize_server_url(raw_url)?;
        let allow_invalid_certs = settings.immich_allow_invalid_certs;

        {
            let guard = self.session.lock().await;
            if let Some(existing) = guard.as_ref()
                && existing.server_url == server_url
                && existing.allow_invalid_certs == allow_invalid_certs
            {
                return Ok(Arc::clone(existing));
            }
        }

        let api_key = load_api_key().ok_or_else(|| {
            "No Immich API key saved. Please configure it in Settings.".to_string()
        })?;
        let client = ImmichClient::new(&server_url, &api_key, allow_invalid_certs)?;
        let info = client.verify_connection().await?;

        let session = Arc::new(ImmichSession {
            client,
            server_url,
            allow_invalid_certs,
            user_id: info.user_id,
        });

        let mut guard = self.session.lock().await;
        *guard = Some(Arc::clone(&session));
        Ok(session)
    }

    pub async fn invalidate_session(&self) {
        self.next_generation();
        let mut guard = self.session.lock().await;
        *guard = None;
        drop(guard);
        self.clear_active_listing();
        if let Ok(mut covers) = self.allowed_covers.lock() {
            covers.clear();
        }
    }

    pub fn clear_active_listing(&self) {
        self.next_generation();
        *self.listing.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.allowed_assets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub fn set_active_listing(&self, listing: ActiveImmichListing) {
        let mut allowed = HashSet::with_capacity(listing.assets_by_id.len());
        for id in listing.assets_by_id.keys() {
            allowed.insert(id.clone());
        }
        *self
            .allowed_assets
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = allowed;
        *self.listing.lock().unwrap_or_else(PoisonError::into_inner) = Some(listing);
    }

    pub fn prune_allowed_assets(&self, removed_ids: &HashSet<String>) {
        if removed_ids.is_empty() {
            return;
        }
        let mut allowed = self
            .allowed_assets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for id in removed_ids {
            allowed.remove(id);
        }
    }

    pub fn mark_mutated(&self, path: &str) {
        self.with_listing_mut(|opt| {
            if let Some(l) = opt {
                l.mutated_paths.insert(path.to_string());
            }
        });
    }

    /// Applies a background-loaded metadata summary ONLY if the generation still matches
    /// and the user has not already edited `path` in this session.
    pub fn apply_background_metadata(
        &self,
        generation: u64,
        path: &str,
        summary: SidecarSummary,
    ) -> bool {
        if self.current_generation() != generation {
            return false;
        }
        self.with_listing_mut(|opt| {
            let Some(l) = opt else {
                return false;
            };
            if l.mutated_paths.contains(path) {
                return false;
            }
            l.sidecars.insert(path.to_string(), summary);
            true
        })
    }

    pub fn register_cover_ids(&self, ids: impl IntoIterator<Item = String>) {
        let mut covers = self
            .allowed_covers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for id in ids {
            if is_valid_uuid(&id) {
                covers.insert(id);
            }
        }
    }

    pub fn is_asset_allowed(&self, asset_id: &str) -> bool {
        if !is_valid_uuid(asset_id) {
            return false;
        }
        let in_active = self
            .allowed_assets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(asset_id);
        if in_active {
            return true;
        }
        self.allowed_covers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(asset_id)
    }

    pub fn is_active_listing_asset(&self, asset_id: &str) -> bool {
        is_valid_uuid(asset_id)
            && self
                .allowed_assets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(asset_id)
    }

    pub fn with_listing<R>(&self, f: impl FnOnce(Option<&ActiveImmichListing>) -> R) -> R {
        let guard = self.listing.lock().unwrap_or_else(PoisonError::into_inner);
        f(guard.as_ref())
    }

    pub fn with_listing_mut<R>(&self, f: impl FnOnce(Option<&mut ActiveImmichListing>) -> R) -> R {
        let mut guard = self.listing.lock().unwrap_or_else(PoisonError::into_inner);
        f(guard.as_mut())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidecar::ImageFlag;

    fn fake_asset(id: &str) -> ImmichAsset {
        ImmichAsset {
            id: id.to_string(),
            kind: "IMAGE".to_string(),
            original_file_name: "DSC0001.ARW".to_string(),
            file_modified_at: None,
            file_created_at: None,
            created_at: None,
            is_trashed: false,
            owner_id: "u1".to_string(),
            visibility: None,
            exif_info: None,
        }
    }

    #[test]
    fn manages_allowed_scope_pruning_and_mutation_race_guard() {
        let state = ImmichState::new();
        let id1 = "11111111-1111-1111-1111-111111111111";
        let id2 = "22222222-2222-2222-2222-222222222222";
        let cover_id = "33333333-3333-3333-3333-333333333333";

        let mut assets = HashMap::new();
        assets.insert(id1.to_string(), fake_asset(id1));
        assets.insert(id2.to_string(), fake_asset(id2));

        let generation = state.next_generation();
        state.set_active_listing(ActiveImmichListing {
            source_label: "Test".to_string(),
            album_id: None,
            entries: Vec::new(),
            sidecars: HashMap::new(),
            assets_by_id: assets,
            mutated_paths: HashSet::new(),
        });
        state.register_cover_ids([cover_id.to_string(), "not-a-uuid".to_string()]);

        assert!(state.is_active_listing_asset(id1));
        assert!(state.is_asset_allowed(cover_id));
        assert!(!state.is_active_listing_asset(cover_id));
        assert!(!state.is_asset_allowed("not-a-uuid"));

        // Mark id1 mutated -> background metadata must NOT overwrite it
        let p1 = immich_path(id1);
        let p2 = immich_path(id2);
        state.mark_mutated(&p1);

        let bg = SidecarSummary {
            flag: Some(ImageFlag::Reject),
            rating: 1,
            color_label: None,
            has_edits: false,
            series_tags: Vec::new(),
        };
        assert!(!state.apply_background_metadata(generation, &p1, bg.clone()));
        assert!(state.apply_background_metadata(generation, &p2, bg.clone()));
        assert!(!state.apply_background_metadata(generation + 1, &p2, bg));

        // Prune id1 -> no longer allowed
        let mut pruned = HashSet::new();
        pruned.insert(id1.to_string());
        state.prune_allowed_assets(&pruned);
        assert!(!state.is_active_listing_asset(id1));
        assert!(state.is_active_listing_asset(id2));

        // Clear listing bumps generation and empties allowed assets
        state.clear_active_listing();
        assert_ne!(state.current_generation(), generation);
        assert!(!state.is_active_listing_asset(id2));
    }
}
