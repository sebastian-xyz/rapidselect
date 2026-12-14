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
    AlbumBulkResult, BulkIdResponseItem, ImmichAlbum, ImmichAsset, ImmichClient,
    ImmichConnectionInfo, ImmichExifInfo, ImmichStack, ImmichTimelineBucket, MIN_IMMICH_VERSION,
    RAPIDRAW_METADATA_KEY, is_valid_uuid,
};
pub use config::{
    ImmichConfigStatus, clear_api_key, config_status, load_api_key, normalize_server_url,
    save_api_key,
};
pub use sync::{SidecarMutationBatchResult, mutate_immich_metadata};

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
    config_lock: AsyncMutex<()>,
    listing: Mutex<Option<ActiveImmichListing>>,
    allowed_assets: Mutex<HashSet<String>>,
    allowed_covers: Mutex<HashSet<String>>,
    thumb_locks: Vec<Arc<AsyncMutex<()>>>,
    generation: AtomicU64,
    session_epoch: AtomicU64,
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
            config_lock: AsyncMutex::new(()),
            listing: Mutex::new(None),
            allowed_assets: Mutex::new(HashSet::new()),
            allowed_covers: Mutex::new(HashSet::new()),
            thumb_locks: (0..THUMB_LOCK_STRIPES)
                .map(|_| Arc::new(AsyncMutex::new(())))
                .collect(),
            generation: AtomicU64::new(0),
            session_epoch: AtomicU64::new(0),
        }
    }

    pub fn config_lock(&self) -> &AsyncMutex<()> {
        &self.config_lock
    }

    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn current_session_epoch(&self) -> u64 {
        self.session_epoch.load(Ordering::SeqCst)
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

    /// Builds a server-, user-, version-, and generation-scoped preview cache key so
    /// cached Immich bytes can never collide across servers, accounts, modified assets,
    /// or refreshed views (RS-046). Always ends with `::{asset_id}` for targeted eviction.
    pub fn preview_cache_key(
        &self,
        session: &ImmichSession,
        asset_id: &str,
        listing_gen: u64,
    ) -> String {
        let (version, scope_tag) = self.with_listing(|opt| {
            if let Some(asset) = opt.and_then(|l| l.assets_by_id.get(asset_id)) {
                let ver = asset
                    .file_modified_at
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| asset.created_at.as_deref().filter(|s| !s.trim().is_empty()))
                    .unwrap_or("unknown")
                    .to_string();
                (ver, format!("lg{listing_gen}"))
            } else {
                (
                    "cover".to_string(),
                    format!("se{}", self.current_session_epoch()),
                )
            }
        });
        format!(
            "immich::{}::{}::{}::{}::{asset_id}",
            session.server_url, session.user_id, scope_tag, version
        )
    }

    /// Checks the RAM preview cache using the current versioned Immich key without
    /// acquiring download locks or network permits.
    pub async fn try_get_cached_image(
        &self,
        cache: &PreviewCache,
        cache_kind: ProtocolKind,
        asset_id: &str,
    ) -> Option<CachedImage> {
        if !self.is_asset_allowed(asset_id) {
            return None;
        }
        let session_epoch = self.current_session_epoch();
        let listing_gen = self.current_generation();
        let session = self.current_session().await?;
        if self.current_session_epoch() != session_epoch {
            return None;
        }
        let cache_key = self.preview_cache_key(&session, asset_id, listing_gen);
        cache.try_get_cached(cache_kind, &cache_key)
    }

    /// Fetches an Immich thumbnail or preview with per-asset async in-flight deduplication
    /// and generation/session fencing so concurrent requests share a single HTTP call and
    /// stale in-flight downloads never repopulate the cache after invalidation or clear (RS-046).
    pub async fn fetch_image_cached(
        &self,
        cache: &PreviewCache,
        cache_kind: ProtocolKind,
        asset_id: &str,
        immich_size: &str,
    ) -> Result<CachedImage, String> {
        self.fetch_image_cached_with(
            cache,
            cache_kind,
            asset_id,
            immich_size,
            |session, id, size| async move { session.client.fetch_thumbnail(&id, &size).await },
        )
        .await
    }

    async fn fetch_image_cached_with<F, Fut>(
        &self,
        cache: &PreviewCache,
        cache_kind: ProtocolKind,
        asset_id: &str,
        immich_size: &str,
        fetch: F,
    ) -> Result<CachedImage, String>
    where
        F: FnOnce(Arc<ImmichSession>, String, String) -> Fut,
        Fut: std::future::Future<Output = Result<(Vec<u8>, &'static str), String>>,
    {
        let cache_gen = cache.current_generation();
        let session_epoch = self.current_session_epoch();
        let listing_gen = self.current_generation();
        let was_active_listing = self.is_active_listing_asset(asset_id);
        if !self.is_asset_allowed(asset_id) {
            return Err("Immich asset outside active scope".to_string());
        }

        let session = self
            .current_session()
            .await
            .ok_or_else(|| "Immich session unavailable".to_string())?;
        if self.current_session_epoch() != session_epoch {
            return Err("Immich session changed".to_string());
        }
        if was_active_listing
            && (self.current_generation() != listing_gen || !self.is_active_listing_asset(asset_id))
        {
            return Err("Immich view changed".to_string());
        }

        let cache_key = self.preview_cache_key(&session, asset_id, listing_gen);
        if let Some(hit) = cache.try_get_cached(cache_kind, &cache_key) {
            return Ok(hit);
        }

        let lock_key = format!("{immich_size}::{cache_key}");
        let lock = self.thumb_lock_for(&lock_key);
        let _guard = lock.lock().await;

        if self.current_session_epoch() != session_epoch {
            return Err("Immich session changed".to_string());
        }
        if !self.is_asset_allowed(asset_id) {
            return Err("Immich asset outside active scope".to_string());
        }
        if was_active_listing
            && (self.current_generation() != listing_gen || !self.is_active_listing_asset(asset_id))
        {
            return Err("Immich view changed".to_string());
        }
        if let Some(hit) = cache.try_get_cached(cache_kind, &cache_key) {
            return Ok(hit);
        }

        let (bytes, mime) = fetch(session, asset_id.to_string(), immich_size.to_string()).await?;
        let img = CachedImage {
            bytes: Arc::new(bytes),
            mime,
            is_original_bytes: true,
        };

        if self.current_session_epoch() != session_epoch {
            return Err("Immich session changed during download".to_string());
        }
        if !self.is_asset_allowed(asset_id) {
            return Err("Immich asset no longer in active scope".to_string());
        }
        if was_active_listing
            && (self.current_generation() != listing_gen || !self.is_active_listing_asset(asset_id))
        {
            return Err("Immich view changed during download".to_string());
        }

        let _ = cache.put_cached_if_generation(cache_kind, cache_key, img.clone(), cache_gen);
        Ok(img)
    }

    pub(super) async fn install_session_if_current(
        &self,
        epoch: u64,
        session: Arc<ImmichSession>,
    ) -> Result<Arc<ImmichSession>, String> {
        let mut guard = self.session.lock().await;
        if self.session_epoch.load(Ordering::SeqCst) != epoch {
            return Err("Immich session changed while connecting. Please retry.".to_string());
        }
        *guard = Some(Arc::clone(&session));
        Ok(session)
    }

    pub async fn get_or_connect(
        &self,
        settings: &AppSettings,
    ) -> Result<Arc<ImmichSession>, String> {
        let api_key = load_api_key().ok_or_else(|| {
            "No Immich API key saved. Please configure it in Settings.".to_string()
        })?;
        self.get_or_connect_with_api_key(settings, &api_key).await
    }

    pub async fn get_or_connect_with_api_key(
        &self,
        settings: &AppSettings,
        api_key: &str,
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
        let epoch = self.session_epoch.load(Ordering::SeqCst);

        {
            let guard = self.session.lock().await;
            if let Some(existing) = guard.as_ref()
                && existing.server_url == server_url
                && existing.allow_invalid_certs == allow_invalid_certs
                && self.session_epoch.load(Ordering::SeqCst) == epoch
            {
                return Ok(Arc::clone(existing));
            }
        }

        let trimmed_key = api_key.trim();
        if trimmed_key.is_empty() {
            return Err("No Immich API key saved. Please configure it in Settings.".to_string());
        }
        let client = ImmichClient::new(&server_url, trimmed_key, allow_invalid_certs)?;
        let info = client.verify_connection().await?;

        let session = Arc::new(ImmichSession {
            client,
            server_url,
            allow_invalid_certs,
            user_id: info.user_id,
        });

        self.install_session_if_current(epoch, session).await
    }

    pub async fn invalidate_session(&self) {
        self.next_generation();
        let mut guard = self.session.lock().await;
        self.session_epoch.fetch_add(1, Ordering::SeqCst);
        *guard = None;
        drop(guard);
        self.clear_active_listing();
        if let Ok(mut covers) = self.allowed_covers.lock() {
            covers.clear();
        }
    }

    pub async fn invalidate_session_and_cache(&self, cache: &PreviewCache) {
        self.invalidate_session().await;
        cache.clear();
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

    /// Marks `path` as mutated by the user in the active listing.
    /// Returns `true` if `path` was newly added (had not been mutated earlier in this session).
    pub fn mark_mutated(&self, path: &str) -> bool {
        self.with_listing_mut(|opt| {
            opt.map(|l| l.mutated_paths.insert(path.to_string()))
                .unwrap_or(false)
        })
    }

    /// Atomically acquires the `listing` mutex, verifies `listing_gen` and `session_epoch`, and
    /// marks every path in `paths` as mutated, returning per-path newly-marked flags (RS-050).
    /// Returns `Err` without modifying `mutated_paths` if the view or session changed.
    pub fn mark_mutated_if_current(
        &self,
        listing_gen: u64,
        session_epoch: u64,
        paths: &[String],
    ) -> Result<Vec<bool>, String> {
        let mut guard = self.listing.lock().unwrap_or_else(PoisonError::into_inner);
        if self.current_generation() != listing_gen || self.current_session_epoch() != session_epoch
        {
            return Err("Immich view or session changed during metadata mutation.".to_string());
        }
        let Some(listing) = guard.as_mut() else {
            return Err("No active Immich view.".to_string());
        };
        let newly_marked = paths
            .iter()
            .map(|p| listing.mutated_paths.insert(p.clone()))
            .collect();
        Ok(newly_marked)
    }

    pub fn unmark_mutated(&self, path: &str) {
        self.with_listing_mut(|opt| {
            if let Some(l) = opt {
                l.mutated_paths.remove(path);
            }
        });
    }

    /// Resolves and strictly validates all Immich asset IDs to be trashed (RS-003):
    /// - Every requested ID must exist in the active listing and `allowed_assets`.
    /// - Every expanded stack member must ALSO exist in `allowed_assets`, have known asset
    ///   metadata, and not be owned by another Immich user.
    /// - When `allow_unlisted_stack_members` is `false`, any extra stack member not present in
    ///   `paths` causes an explicit error so hidden stack members are never silently deleted.
    pub fn resolve_and_validate_trash_ids(
        &self,
        paths: &[String],
        current_user_id: &str,
        allow_unlisted_stack_members: bool,
    ) -> Result<Vec<String>, String> {
        let requested_ids: HashSet<&str> =
            paths.iter().filter_map(|p| parse_immich_path(p)).collect();
        let allowed_snapshot = self
            .allowed_assets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();

        self.with_listing(|opt| {
            let listing = opt.ok_or_else(|| "No active Immich view.".to_string())?;
            let mut ids_to_trash = Vec::new();
            let mut seen = HashSet::new();
            let mut hidden_members = Vec::new();

            let validate_asset = |id: &str| -> Result<(), String> {
                if !allowed_snapshot.contains(id) {
                    return Err(format!("Immich asset is outside the active view: {id}"));
                }
                let asset = listing.assets_by_id.get(id).ok_or_else(|| {
                    format!("Missing metadata for Immich asset {id} — refusing destructive action.")
                })?;
                if !current_user_id.is_empty()
                    && !asset.owner_id.is_empty()
                    && asset.owner_id != current_user_id
                {
                    return Err(format!(
                        "Shared Immich asset {id} is owned by another user and cannot be trashed."
                    ));
                }
                Ok(())
            };

            for p in paths {
                let id = parse_immich_path(p)
                    .ok_or_else(|| format!("Invalid Immich asset path: {p}"))?;
                validate_asset(id)?;
                if seen.insert(id.to_string()) {
                    ids_to_trash.push(id.to_string());
                }

                // Check stack companions for primary stacked entries
                if let Some(entry) = listing.entries.iter().find(|e| e.source.path == *p)
                    && entry.companion_std.as_ref().is_none_or(|c| {
                        parse_immich_path(&c.path).is_some_and(|cid| requested_ids.contains(cid))
                    })
                {
                    for mid in &entry.stack_member_ids {
                        validate_asset(mid)?;
                        if !requested_ids.contains(mid.as_str()) {
                            hidden_members.push(mid.clone());
                        }
                        if seen.insert(mid.clone()) {
                            ids_to_trash.push(mid.clone());
                        }
                    }
                }
            }

            if !allow_unlisted_stack_members && !hidden_members.is_empty() {
                return Err(format!(
                    "Refusing to silently trash {} unconfirmed stack member(s): {}",
                    hidden_members.len(),
                    hidden_members.join(", ")
                ));
            }

            Ok(ids_to_trash)
        })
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

    fn fake_session() -> Arc<ImmichSession> {
        Arc::new(ImmichSession {
            client: ImmichClient::new("https://example.com", "test-key", false).unwrap(),
            server_url: "https://example.com".to_string(),
            allow_invalid_certs: false,
            user_id: "user-1".to_string(),
        })
    }

    fn fake_asset(id: &str) -> ImmichAsset {
        ImmichAsset {
            id: id.to_string(),
            kind: "IMAGE".to_string(),
            original_file_name: "DSC0001.ARW".to_string(),
            original_path: None,
            file_modified_at: None,
            file_created_at: None,
            local_date_time: None,
            created_at: None,
            is_trashed: false,
            owner_id: "u1".to_string(),
            visibility: None,
            exif_info: None,
        }
    }

    #[tokio::test]
    async fn session_epoch_rejects_stale_connection_install() {
        let state = ImmichState::new();
        let stale_epoch = state.session_epoch.load(Ordering::SeqCst);
        state
            .install_session_if_current(stale_epoch, fake_session())
            .await
            .unwrap();

        state.invalidate_session().await;
        assert!(state.current_session().await.is_none());
        assert!(
            state
                .install_session_if_current(stale_epoch, fake_session())
                .await
                .is_err(),
            "a connection that finished after invalidation must not be reinstalled"
        );
        assert!(state.current_session().await.is_none());

        let current_epoch = state.session_epoch.load(Ordering::SeqCst);
        state
            .install_session_if_current(current_epoch, fake_session())
            .await
            .unwrap();
        assert!(state.current_session().await.is_some());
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

    #[test]
    fn resolve_and_validate_trash_ids_blocks_unconfirmed_or_foreign_stack_members() {
        let state = ImmichState::new();
        let raw_id = "11111111-1111-4111-8111-111111111111";
        let hidden_id = "22222222-2222-4222-8222-222222222222";
        let foreign_id = "33333333-3333-4333-8333-333333333333";

        let make_asset = |id: &str, name: &str, owner: &str| ImmichAsset {
            id: id.to_string(),
            kind: "IMAGE".to_string(),
            original_file_name: name.to_string(),
            original_path: None,
            file_modified_at: None,
            file_created_at: None,
            local_date_time: None,
            created_at: None,
            is_trashed: false,
            owner_id: owner.to_string(),
            visibility: Some("timeline".to_string()),
            exif_info: None,
        };

        let mut assets_by_id = HashMap::new();
        assets_by_id.insert(raw_id.to_string(), make_asset(raw_id, "A.ARW", "me"));
        assets_by_id.insert(
            hidden_id.to_string(),
            make_asset(hidden_id, "A_2.JPG", "me"),
        );

        let listing = ActiveImmichListing {
            source_label: "Album".to_string(),
            album_id: None,
            entries: vec![ImmichEntry {
                source: crate::scanner::MediaFile {
                    path: immich_path(raw_id),
                    file_name: "A.ARW".to_string(),
                    stem: "A".to_string(),
                    ext: "ARW".to_string(),
                    kind: crate::scanner::MediaKind::Raw,
                    size_bytes: 10,
                    modified_ms: 1000,
                },
                companion_std: None,
                listed_asset_id: raw_id.to_string(),
                stack_member_ids: vec![raw_id.to_string(), hidden_id.to_string()],
                day_bucket: "2026-11-10".to_string(),
                camera_key: None,
                original_dir: None,
            }],
            sidecars: HashMap::new(),
            assets_by_id,
            mutated_paths: HashSet::new(),
        };
        state.set_active_listing(listing);

        // Unconfirmed extra stack member must be rejected when allow_unlisted_stack_members = false
        let err = state
            .resolve_and_validate_trash_ids(&[immich_path(raw_id)], "me", false)
            .unwrap_err();
        assert!(err.contains("unconfirmed stack member"));

        // Explicitly previewing/expanding stack returns both validated IDs
        let expanded = state
            .resolve_and_validate_trash_ids(&[immich_path(raw_id)], "me", true)
            .unwrap();
        assert_eq!(expanded, vec![raw_id.to_string(), hidden_id.to_string()]);

        // Confirming both explicit paths succeeds strictly
        let confirmed = state
            .resolve_and_validate_trash_ids(
                &[immich_path(raw_id), immich_path(hidden_id)],
                "me",
                false,
            )
            .unwrap();
        assert_eq!(confirmed, vec![raw_id.to_string(), hidden_id.to_string()]);

        // Adding a foreign-owned stack member must fail closed even with expansion enabled!
        state.with_listing_mut(|opt| {
            let l = opt.unwrap();
            l.assets_by_id.insert(
                foreign_id.to_string(),
                make_asset(foreign_id, "F.JPG", "other"),
            );
            l.entries[0].stack_member_ids.push(foreign_id.to_string());
        });
        state
            .allowed_assets
            .lock()
            .unwrap()
            .insert(foreign_id.to_string());
        let foreign_err = state
            .resolve_and_validate_trash_ids(&[immich_path(raw_id)], "me", true)
            .unwrap_err();
        assert!(foreign_err.contains("another user"));
    }

    #[tokio::test]
    async fn immich_invalidation_does_not_clobber_newly_committed_local_folder_and_fences_stale_open()
     {
        use crate::source_coord::SourceCoord;

        let coord = SourceCoord::new();
        let immich_state = ImmichState::new();

        // 1. Slow Immich open starts at epoch 0
        let epoch_before = immich_state.current_session_epoch();
        let slow_immich_ticket = coord.begin_open_asset("immich:album:A").unwrap();

        // 2. User clears/rotates Immich API key -> invalidates Immich session
        immich_state.invalidate_session().await;
        assert_ne!(immich_state.current_session_epoch(), epoch_before);

        // 3. User concurrently opens a local folder and commits it
        let local_ticket = coord.begin_open_path(&std::env::temp_dir()).unwrap();
        let local_gen = coord.commit_open(local_ticket).unwrap();
        assert!(!coord.is_committed_asset());

        // 4. Slow Immich open finishes -> fenced by both session_epoch AND source_coord
        assert!(coord.commit_open(slow_immich_ticket).is_err());

        // 5. Post-invalidation guard only invalidates when committed source is an Immich asset
        assert!(!coord.is_committed_asset());
        assert_eq!(coord.verify_generation(Some(local_gen)).unwrap(), local_gen);
    }

    #[test]
    fn preview_cache_key_distinguishes_server_user_mtime_and_listing_gen() {
        let state = ImmichState::new();
        let asset_id = "11111111-1111-4111-8111-111111111111";
        let cover_id = "22222222-2222-4222-8222-222222222222";

        let session_a_u1 = Arc::new(ImmichSession {
            client: ImmichClient::new("https://a.example.com", "k1", false).unwrap(),
            server_url: "https://a.example.com".to_string(),
            allow_invalid_certs: false,
            user_id: "user-1".to_string(),
        });
        let session_a_u2 = Arc::new(ImmichSession {
            client: ImmichClient::new("https://a.example.com", "k2", false).unwrap(),
            server_url: "https://a.example.com".to_string(),
            allow_invalid_certs: false,
            user_id: "user-2".to_string(),
        });
        let session_b_u1 = Arc::new(ImmichSession {
            client: ImmichClient::new("https://b.example.com", "k1", false).unwrap(),
            server_url: "https://b.example.com".to_string(),
            allow_invalid_certs: false,
            user_id: "user-1".to_string(),
        });

        let mut asset_v1 = fake_asset(asset_id);
        asset_v1.file_modified_at = Some("2026-11-10T10:00:00Z".to_string());
        let mut assets = HashMap::new();
        assets.insert(asset_id.to_string(), asset_v1);
        state.set_active_listing(ActiveImmichListing {
            source_label: "Test".to_string(),
            album_id: None,
            entries: Vec::new(),
            sidecars: HashMap::new(),
            assets_by_id: assets,
            mutated_paths: HashSet::new(),
        });

        let k_base = state.preview_cache_key(&session_a_u1, asset_id, 1);
        let k_other_user = state.preview_cache_key(&session_a_u2, asset_id, 1);
        let k_other_server = state.preview_cache_key(&session_b_u1, asset_id, 1);
        let k_other_gen = state.preview_cache_key(&session_a_u1, asset_id, 2);
        let k_cover = state.preview_cache_key(&session_a_u1, cover_id, 1);

        assert!(k_base.ends_with(&format!("::{asset_id}")));
        assert!(k_cover.ends_with(&format!("::{cover_id}")));
        assert_ne!(k_base, k_other_user);
        assert_ne!(k_base, k_other_server);
        assert_ne!(k_base, k_other_gen);
        assert_ne!(k_base, k_cover);

        // Changing asset modification timestamp produces a distinct key
        state.with_listing_mut(|opt| {
            let a = opt.unwrap().assets_by_id.get_mut(asset_id).unwrap();
            a.file_modified_at = Some("2026-11-10T11:00:00Z".to_string());
        });
        let k_new_mtime = state.preview_cache_key(&session_a_u1, asset_id, 1);
        assert_ne!(k_base, k_new_mtime);
    }

    #[tokio::test]
    async fn in_flight_fetch_does_not_repopulate_cache_after_invalidation_or_clear() {
        let asset_id = "11111111-1111-4111-8111-111111111111";

        // Case 1: session invalidation during an in-flight download fails the request and leaves cache empty
        {
            let state = Arc::new(ImmichState::new());
            let cache = Arc::new(PreviewCache::new());
            let session = fake_session();
            let epoch = state.current_session_epoch();
            state
                .install_session_if_current(epoch, Arc::clone(&session))
                .await
                .unwrap();

            let mut assets = HashMap::new();
            assets.insert(asset_id.to_string(), fake_asset(asset_id));
            let listing_gen = state.next_generation();
            state.set_active_listing(ActiveImmichListing {
                source_label: "Album".to_string(),
                album_id: None,
                entries: Vec::new(),
                sidecars: HashMap::new(),
                assets_by_id: assets,
                mutated_paths: HashSet::new(),
            });
            let expected_key = state.preview_cache_key(&session, asset_id, listing_gen);

            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();

            let state_bg = Arc::clone(&state);
            let cache_bg = Arc::clone(&cache);
            let handle = tokio::spawn(async move {
                state_bg
                    .fetch_image_cached_with(
                        &cache_bg,
                        ProtocolKind::Preview,
                        asset_id,
                        "preview",
                        |_s, _id, _sz| async move {
                            let _ = started_tx.send(());
                            let _ = resume_rx.await;
                            Ok((vec![1, 2, 3, 4], "image/jpeg"))
                        },
                    )
                    .await
            });

            started_rx.await.unwrap();
            state.invalidate_session_and_cache(&cache).await;
            let _ = resume_tx.send(());

            let res = handle.await.unwrap();
            assert!(
                res.is_err(),
                "download across session invalidation must return error"
            );
            assert!(
                cache
                    .try_get_cached(ProtocolKind::Preview, &expected_key)
                    .is_none(),
                "invalidated download must not repopulate cache"
            );
        }

        // Case 2: cache.clear() during an in-flight download must not repopulate the cache
        {
            let state = Arc::new(ImmichState::new());
            let cache = Arc::new(PreviewCache::new());
            let session = fake_session();
            let epoch = state.current_session_epoch();
            state
                .install_session_if_current(epoch, Arc::clone(&session))
                .await
                .unwrap();

            let mut assets = HashMap::new();
            assets.insert(asset_id.to_string(), fake_asset(asset_id));
            let listing_gen = state.next_generation();
            state.set_active_listing(ActiveImmichListing {
                source_label: "Album".to_string(),
                album_id: None,
                entries: Vec::new(),
                sidecars: HashMap::new(),
                assets_by_id: assets,
                mutated_paths: HashSet::new(),
            });
            let expected_key = state.preview_cache_key(&session, asset_id, listing_gen);

            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();

            let state_bg = Arc::clone(&state);
            let cache_bg = Arc::clone(&cache);
            let handle = tokio::spawn(async move {
                state_bg
                    .fetch_image_cached_with(
                        &cache_bg,
                        ProtocolKind::Preview,
                        asset_id,
                        "preview",
                        |_s, _id, _sz| async move {
                            let _ = started_tx.send(());
                            let _ = resume_rx.await;
                            Ok((vec![5, 6, 7, 8], "image/jpeg"))
                        },
                    )
                    .await
            });

            started_rx.await.unwrap();
            cache.clear();
            let _ = resume_tx.send(());

            let res = handle.await.unwrap();
            assert!(res.is_ok());
            assert!(
                cache
                    .try_get_cached(ProtocolKind::Preview, &expected_key)
                    .is_none(),
                "in-flight download started before cache.clear() must not repopulate cache"
            );
        }
    }

    #[tokio::test]
    async fn mark_mutated_if_current_rejects_stale_generation_without_polluting_new_listing() {
        let state = ImmichState::new();
        let id_old = "11111111-1111-4111-8111-111111111111";
        let id_new = "22222222-2222-4222-8222-222222222222";
        let p_old = immich_path(id_old);
        let p_new = immich_path(id_new);

        let epoch1 = state.current_session_epoch();
        let gen1 = state.next_generation();
        state.set_active_listing(ActiveImmichListing {
            source_label: "Album 1".to_string(),
            album_id: None,
            entries: Vec::new(),
            sidecars: HashMap::new(),
            assets_by_id: HashMap::from([(id_old.to_string(), fake_asset(id_old))]),
            mutated_paths: HashSet::new(),
        });

        // Matching generation/epoch marks paths and reports newly-marked flags accurately.
        let first = state
            .mark_mutated_if_current(gen1, epoch1, std::slice::from_ref(&p_old))
            .unwrap();
        assert_eq!(first, vec![true]);
        let second = state
            .mark_mutated_if_current(gen1, epoch1, std::slice::from_ref(&p_old))
            .unwrap();
        assert_eq!(second, vec![false]);

        // Switching to a new listing bumps generation; stale `gen1` must fail without polluting it.
        let gen2 = state.next_generation();
        state.set_active_listing(ActiveImmichListing {
            source_label: "Album 2".to_string(),
            album_id: None,
            entries: Vec::new(),
            sidecars: HashMap::new(),
            assets_by_id: HashMap::from([(id_new.to_string(), fake_asset(id_new))]),
            mutated_paths: HashSet::new(),
        });

        let err = state
            .mark_mutated_if_current(gen1, epoch1, &[p_old.clone(), p_new.clone()])
            .unwrap_err();
        assert!(err.contains("changed"), "unexpected error: {err}");
        let new_mutated_empty = state.with_listing(|opt| opt.unwrap().mutated_paths.is_empty());
        assert!(
            new_mutated_empty,
            "stale listing_gen must not pollute the new listing's mutated_paths"
        );

        // Session invalidation bumps session_epoch; stale epoch must also fail cleanly.
        state.invalidate_session().await;
        let gen3 = state.next_generation();
        state.set_active_listing(ActiveImmichListing {
            source_label: "Album 3".to_string(),
            album_id: None,
            entries: Vec::new(),
            sidecars: HashMap::new(),
            assets_by_id: HashMap::from([(id_new.to_string(), fake_asset(id_new))]),
            mutated_paths: HashSet::new(),
        });
        assert!(
            state
                .mark_mutated_if_current(gen3, epoch1, std::slice::from_ref(&p_new))
                .is_err()
        );
        assert!(state.with_listing(|opt| opt.unwrap().mutated_paths.is_empty()));

        // Fresh generation & epoch succeeds on the new listing.
        let epoch2 = state.current_session_epoch();
        assert_ne!(gen2, gen3);
        let ok = state
            .mark_mutated_if_current(gen3, epoch2, std::slice::from_ref(&p_new))
            .unwrap();
        assert_eq!(ok, vec![true]);
        assert!(state.with_listing(|opt| opt.unwrap().mutated_paths.contains(&p_new)));
    }
}
