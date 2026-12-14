use anyhow::{Context, Result};
use image::ImageEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use lru::LruCache;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Cursor, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Semaphore;

use crate::path_utils::{canonicalize_clean, canonicalize_or_self};
use crate::preview::exif::{
    apply_orientation, read_exif_from_bytes, resolve_effective_orientation,
};
use crate::preview::jpeg_meta::{extract_jpeg_exif_thumb, extract_jpeg_mpf_preview};
use crate::preview::raw_extract::{
    extract_embedded_jpeg_with_orientation, extract_raw_thumb_with_orientation,
};
use crate::scanner::{MediaKind, classify_extension};

const STRIP_MAX_DIM: u32 = 220;
const GRID_MAX_DIM: u32 = 360;
const THUMB_JPEG_QUALITY: u8 = 76;
const PREVIEW_JPEG_QUALITY: u8 = 88;
const STRIP_CACHE_CAPACITY: usize = 800;
const GRID_CACHE_CAPACITY: usize = 500;
const PREVIEW_CACHE_CAPACITY: usize = 48;
const STRIP_MAX_BYTES: usize = 24 * 1024 * 1024;
const GRID_MAX_BYTES: usize = 48 * 1024 * 1024;
const PREVIEW_MAX_BYTES: usize = 256 * 1024 * 1024;
const ZERO_DECODE_GRID_MAX_BYTES: usize = 450 * 1024;
pub const MAX_STANDARD_IMAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DECODE_DIM: u32 = 24_000;
const MAX_DECODE_PIXELS: u64 = 250_000_000;
const MAX_DECODE_ALLOC_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CONCURRENT_PREFETCH: usize = 2;

/// Reads a file up to `max_bytes` using a bounded reader (`take(max_bytes + 1)`) so concurrent
/// file growth after `metadata()` cannot cause unbounded memory allocation (RS-052).
pub fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let file =
        fs::File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("Failed to stat {}", path.display()))?;
    if meta.len() > max_bytes {
        anyhow::bail!(
            "Image file {} exceeds safety limit ({} MB).",
            path.display(),
            max_bytes / (1024 * 1024)
        );
    }

    let initial_cap = (meta.len().min(max_bytes) as usize).min(64 * 1024 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .with_context(|| format!("Failed to read {}", path.display()))?;

    if (buf.len() as u64) > max_bytes {
        anyhow::bail!(
            "Image file {} exceeds safety limit ({} MB).",
            path.display(),
            max_bytes / (1024 * 1024)
        );
    }
    Ok(buf)
}

fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIM);
    limits.max_image_height = Some(MAX_DECODE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

fn build_image_reader(
    bytes: &[u8],
    format: Option<image::ImageFormat>,
) -> Result<image::ImageReader<Cursor<&[u8]>>> {
    let mut reader = match format {
        Some(fmt) => image::ImageReader::with_format(Cursor::new(bytes), fmt),
        None => image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .context("Failed to detect image format")?,
    };
    reader.limits(decode_limits());
    Ok(reader)
}

/// Decodes image bytes with strict dimension, pixel-count, and allocation limits to prevent
/// decompression-bomb OOMs (RS-052).
pub fn decode_image_bounded(
    bytes: &[u8],
    format: Option<image::ImageFormat>,
) -> Result<image::DynamicImage> {
    let (w, h) = build_image_reader(bytes, format)?
        .into_dimensions()
        .map_err(|e| anyhow::anyhow!("Failed to read image dimensions: {e}"))?;

    if w == 0 || h == 0 {
        anyhow::bail!("Image has invalid zero dimensions ({w}x{h}).");
    }
    if w > MAX_DECODE_DIM || h > MAX_DECODE_DIM {
        anyhow::bail!("Image dimensions ({w}x{h}) exceed safety limit ({MAX_DECODE_DIM} px).");
    }
    let pixels = u64::from(w).saturating_mul(u64::from(h));
    if pixels > MAX_DECODE_PIXELS {
        anyhow::bail!(
            "Image pixel count ({w}x{h} = {pixels} px) exceeds safety limit ({MAX_DECODE_PIXELS} px)."
        );
    }

    build_image_reader(bytes, format)?
        .decode()
        .context("Failed to decode image")
}

/// Checks JPEG header dimensions without decoding pixels so large-dimension, low-byte JPEGs
/// are never served unscaled through zero-decode thumbnail fast paths (RS-054).
fn jpeg_dimensions_within(bytes: &[u8], max_dim: u32) -> bool {
    let Ok((w, h)) = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Jpeg)
        .into_dimensions()
    else {
        return false;
    };
    w > 0 && h > 0 && w.max(h) <= max_dim
}

/// Builds a canonical, versioned cache key incorporating file length and modification time so
/// modified or replaced local files never hit stale cached renders (RS-053).
pub fn local_cache_key(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let len = meta.len();
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let canon = canonicalize_or_self(path);
    Some(format!(
        "local::{}::{len}::{mtime_nanos}",
        canon.to_string_lossy()
    ))
}

fn thumb_worker_permits() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 12)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolKind {
    Strip,
    Thumb,
    Preview,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolRequest {
    Local {
        kind: ProtocolKind,
        path: PathBuf,
    },
    Immich {
        kind: ProtocolKind,
        asset_id: String,
    },
}

#[derive(Clone)]
pub struct CachedImage {
    pub bytes: Arc<Vec<u8>>,
    pub mime: &'static str,
    /// `true` when `bytes` are unmodified original file or embedded-JPEG bytes (never lossily
    /// re-encoded), allowing feature extraction to reuse RAM hits without cache-warmth drift (RS-055).
    pub is_original_bytes: bool,
}

impl CachedImage {
    /// Extracts the underlying byte buffer without cloning when this `CachedImage` is the sole
    /// owner of the `Arc` (RS-054).
    pub fn into_bytes(self) -> Vec<u8> {
        Arc::try_unwrap(self.bytes).unwrap_or_else(|arc| (*arc).clone())
    }
}

struct ByteLru {
    map: LruCache<String, CachedImage>,
    total_bytes: usize,
    max_bytes: usize,
}

impl ByteLru {
    fn new(cap: usize, max_bytes: usize) -> Self {
        Self {
            map: LruCache::new(NonZeroUsize::new(cap).unwrap()),
            total_bytes: 0,
            max_bytes,
        }
    }

    fn get(&mut self, key: &str) -> Option<CachedImage> {
        self.map.get(key).cloned()
    }

    fn contains(&self, key: &str) -> bool {
        self.map.contains(key)
    }

    fn put(&mut self, key: String, value: CachedImage) {
        let added = value.bytes.len();
        if let Some(prev) = self.map.pop(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes.len());
        }
        // Strict hard byte budget: never cache an entry that alone exceeds `max_bytes` (RS-054).
        if added > self.max_bytes {
            return;
        }
        while self.total_bytes.saturating_add(added) > self.max_bytes {
            if let Some((_, evicted)) = self.map.pop_lru() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
            } else {
                break;
            }
        }
        if let Some((_, evicted)) = self.map.push(key, value) {
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
        }
        self.total_bytes = self.total_bytes.saturating_add(added);
    }

    fn remove(&mut self, key: &str) {
        if let Some(removed) = self.map.pop(key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes.len());
        }
    }

    fn remove_where<F: Fn(&str) -> bool>(&mut self, pred: &F) {
        let matching: Vec<String> = self
            .map
            .iter()
            .filter(|(k, _)| pred(k.as_str()))
            .map(|(k, _)| k.clone())
            .collect();
        for key in matching {
            self.remove(&key);
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.total_bytes = 0;
    }
}

const PREVIEW_LOCK_STRIPES: usize = 32;

pub struct PreviewCache {
    strips: Mutex<ByteLru>,
    thumbs: Mutex<ByteLru>,
    previews: Mutex<ByteLru>,
    preview_locks: Vec<Mutex<()>>,
    in_flight: Mutex<HashSet<String>>,
    generation: AtomicU64,
    pub strip_sem: Arc<Semaphore>,
    pub thumb_sem: Arc<Semaphore>,
    pub preview_sem: Arc<Semaphore>,
    prefetch_sem: Arc<Semaphore>,
}

impl Default for PreviewCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewCache {
    pub fn new() -> Self {
        let workers = thumb_worker_permits();
        let preview_workers = workers.clamp(2, 4);
        Self {
            strips: Mutex::new(ByteLru::new(STRIP_CACHE_CAPACITY, STRIP_MAX_BYTES)),
            thumbs: Mutex::new(ByteLru::new(GRID_CACHE_CAPACITY, GRID_MAX_BYTES)),
            previews: Mutex::new(ByteLru::new(PREVIEW_CACHE_CAPACITY, PREVIEW_MAX_BYTES)),
            preview_locks: (0..PREVIEW_LOCK_STRIPES).map(|_| Mutex::new(())).collect(),
            in_flight: Mutex::new(HashSet::new()),
            generation: AtomicU64::new(1),
            strip_sem: Arc::new(Semaphore::new(workers)),
            thumb_sem: Arc::new(Semaphore::new(workers)),
            preview_sem: Arc::new(Semaphore::new(preview_workers)),
            prefetch_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_PREFETCH)),
        }
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn lock_preview_stripe(&self, path: &str) -> std::sync::MutexGuard<'_, ()> {
        let mut hasher = DefaultHasher::new();
        path.hash(&mut hasher);
        let idx = (hasher.finish() as usize) % self.preview_locks.len();
        self.preview_locks[idx]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn try_get_cached(&self, kind: ProtocolKind, path: &str) -> Option<CachedImage> {
        let map = match kind {
            ProtocolKind::Strip => &self.strips,
            ProtocolKind::Thumb => &self.thumbs,
            ProtocolKind::Preview => &self.previews,
        };
        map.lock().ok()?.get(path)
    }

    pub fn try_get_cached_local(&self, kind: ProtocolKind, path: &Path) -> Option<CachedImage> {
        let key = local_cache_key(path)?;
        self.try_get_cached(kind, &key)
    }

    pub fn put_cached(&self, kind: ProtocolKind, key: String, img: CachedImage) {
        let map = match kind {
            ProtocolKind::Strip => &self.strips,
            ProtocolKind::Thumb => &self.thumbs,
            ProtocolKind::Preview => &self.previews,
        };
        if let Ok(mut guard) = map.lock() {
            guard.put(key, img);
        }
    }

    /// Inserts into the cache only if the cache generation still matches `expected_gen`
    /// while holding the map lock, preventing stale in-flight fills from repopulating
    /// entries after `clear()` (RS-046).
    pub fn put_cached_if_generation(
        &self,
        kind: ProtocolKind,
        key: String,
        img: CachedImage,
        expected_gen: u64,
    ) -> bool {
        let map = match kind {
            ProtocolKind::Strip => &self.strips,
            ProtocolKind::Thumb => &self.thumbs,
            ProtocolKind::Preview => &self.previews,
        };
        if let Ok(mut guard) = map.lock() {
            if self.generation.load(Ordering::SeqCst) != expected_gen {
                return false;
            }
            guard.put(key, img);
            return true;
        }
        false
    }

    pub fn evict(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        // Bump generation so any in-flight decode cannot repopulate after an external Modify
        // eviction even on coarse-mtime filesystems when byte length is unchanged (RS-053).
        self.generation.fetch_add(1, Ordering::SeqCst);
        let mut exact_keys: HashSet<String> = HashSet::with_capacity(paths.len() * 2);
        let mut prefixes: Vec<String> = Vec::with_capacity(paths.len() * 2);
        let mut add_target = |s: &str| {
            if exact_keys.insert(s.to_string()) {
                prefixes.push(format!("local::{s}::"));
            }
        };
        for p in paths {
            add_target(p);
            let path = Path::new(p);
            let canon = canonicalize_or_self(path);
            add_target(&canon.to_string_lossy());
            // When a file has already been deleted/moved, still resolve symlinked parent dirs.
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                && let Ok(canon_parent) = canonicalize_clean(parent)
            {
                let joined = canon_parent.join(name);
                add_target(&joined.to_string_lossy());
            }
        }

        self.evict_where(|key| {
            exact_keys.contains(key) || prefixes.iter().any(|prefix| key.starts_with(prefix))
        });
    }

    /// Evicts every cached entry whose key satisfies `pred` across strip, thumb, and preview caches.
    pub fn evict_where<F: Fn(&str) -> bool>(&self, pred: F) {
        if let Ok(mut g) = self.strips.lock() {
            g.remove_where(&pred);
        }
        if let Ok(mut g) = self.thumbs.lock() {
            g.remove_where(&pred);
        }
        if let Ok(mut g) = self.previews.lock() {
            g.remove_where(&pred);
        }
    }

    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut g) = self.strips.lock() {
            g.clear();
        }
        if let Ok(mut g) = self.thumbs.lock() {
            g.clear();
        }
        if let Ok(mut g) = self.previews.lock() {
            g.clear();
        }
    }

    pub fn get_strip(&self, path: &str) -> Result<CachedImage> {
        self.get_strip_for_generation(path, self.current_generation())
    }

    pub fn get_strip_for_generation(&self, path: &str, expected_gen: u64) -> Result<CachedImage> {
        if self.current_generation() != expected_gen {
            anyhow::bail!("Preview cache invalidated before strip decode");
        }
        let file_path = Path::new(path);
        let cache_key = local_cache_key(file_path);
        if let Some(ref key) = cache_key
            && let Some(hit) = self.try_get_cached(ProtocolKind::Strip, key)
        {
            return Ok(hit);
        }

        let built = build_thumbnail(file_path, true)?;
        if let Some(key) = cache_key
            && local_cache_key(file_path).as_deref() == Some(key.as_str())
        {
            let _ = self.put_cached_if_generation(
                ProtocolKind::Strip,
                key,
                built.clone(),
                expected_gen,
            );
        }
        Ok(built)
    }

    pub fn get_thumb(&self, path: &str) -> Result<CachedImage> {
        self.get_thumb_for_generation(path, self.current_generation())
    }

    pub fn get_thumb_for_generation(&self, path: &str, expected_gen: u64) -> Result<CachedImage> {
        if self.current_generation() != expected_gen {
            anyhow::bail!("Preview cache invalidated before thumbnail decode");
        }
        let file_path = Path::new(path);
        let cache_key = local_cache_key(file_path);
        if let Some(ref key) = cache_key
            && let Some(hit) = self.try_get_cached(ProtocolKind::Thumb, key)
        {
            return Ok(hit);
        }

        // If full preview for the exact same file version is already in RAM (e.g. just viewed
        // in Loupe), reuse its bytes directly instead of reading the file from disk again.
        let cached_preview = cache_key
            .as_deref()
            .and_then(|key| self.try_get_cached(ProtocolKind::Preview, key));

        let built = if let Some(prev) = cached_preview {
            build_thumb_from_cached_preview(&prev).or_else(|_| build_thumbnail(file_path, false))?
        } else {
            build_thumbnail(file_path, false)?
        };

        if let Some(key) = cache_key
            && local_cache_key(file_path).as_deref() == Some(key.as_str())
        {
            let _ = self.put_cached_if_generation(
                ProtocolKind::Thumb,
                key,
                built.clone(),
                expected_gen,
            );
        }
        Ok(built)
    }

    pub fn get_preview(&self, path: &str) -> Result<CachedImage> {
        self.get_preview_for_generation(path, self.current_generation())
    }

    pub fn get_preview_for_generation(&self, path: &str, expected_gen: u64) -> Result<CachedImage> {
        if self.current_generation() != expected_gen {
            anyhow::bail!("Preview cache invalidated before preview decode");
        }
        let file_path = Path::new(path);
        let cache_key = local_cache_key(file_path);
        if let Some(ref key) = cache_key
            && let Some(hit) = self.try_get_cached(ProtocolKind::Preview, key)
        {
            return Ok(hit);
        }

        // Deduplicate concurrent decodes of the same file version (e.g. prefetch + immediate navigation)
        let stripe_key = cache_key.as_deref().unwrap_or(path);
        let _stripe = self.lock_preview_stripe(stripe_key);
        if self.current_generation() != expected_gen {
            anyhow::bail!("Preview cache invalidated while waiting for preview lock");
        }
        let cache_key = local_cache_key(file_path);
        if let Some(ref key) = cache_key
            && let Some(hit) = self.try_get_cached(ProtocolKind::Preview, key)
        {
            return Ok(hit);
        }

        let built = build_preview(file_path)?;
        if let Some(key) = cache_key
            && local_cache_key(file_path).as_deref() == Some(key.as_str())
        {
            let _ = self.put_cached_if_generation(
                ProtocolKind::Preview,
                key,
                built.clone(),
                expected_gen,
            );
        }
        Ok(built)
    }

    pub fn prefetch_previews(self: &Arc<Self>, paths: Vec<String>) {
        // Capture cache generation BEFORE spawning so queued prefetch work from an old folder
        // aborts cleanly after `clear()` instead of decoding or repopulating stale previews (RS-053).
        let expected_gen = self.current_generation();
        for path in paths {
            let file_path = Path::new(&path);
            let Some(cache_key) = local_cache_key(file_path) else {
                continue;
            };
            let already_cached = self
                .previews
                .lock()
                .map(|c| c.contains(&cache_key))
                .unwrap_or(false);
            if already_cached {
                continue;
            }
            {
                let Ok(mut flight) = self.in_flight.lock() else {
                    continue;
                };
                if !flight.insert(cache_key.clone()) {
                    continue;
                }
            }

            let cache = Arc::clone(self);
            let sem = Arc::clone(&self.prefetch_sem);
            tauri::async_runtime::spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                if cache.current_generation() == expected_gen {
                    let cache_inner = Arc::clone(&cache);
                    let path_inner = path.clone();
                    let _ = tauri::async_runtime::spawn_blocking(move || {
                        let _ = cache_inner.get_preview_for_generation(&path_inner, expected_gen);
                    })
                    .await;
                }
                if let Ok(mut flight) = cache.in_flight.lock() {
                    flight.remove(&cache_key);
                }
            });
        }
    }

    pub fn prefetch_immich_previews(
        self: &Arc<Self>,
        immich: Arc<crate::integration::immich::ImmichState>,
        asset_ids: Vec<String>,
    ) {
        let session_epoch = immich.current_session_epoch();
        let listing_gen = immich.current_generation();
        for asset_id in asset_ids {
            let flight_key = format!("immich::{session_epoch}::{listing_gen}::{asset_id}");
            {
                let Ok(mut flight) = self.in_flight.lock() else {
                    continue;
                };
                if !flight.insert(flight_key.clone()) {
                    continue;
                }
            }

            let cache = Arc::clone(self);
            let sem = Arc::clone(&self.prefetch_sem);
            let immich_inner = Arc::clone(&immich);
            tauri::async_runtime::spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                let _ = immich_inner
                    .fetch_image_cached(&cache, ProtocolKind::Preview, &asset_id, "preview")
                    .await;
                if let Ok(mut flight) = cache.in_flight.lock() {
                    flight.remove(&flight_key);
                }
            });
        }
    }
}

fn encode_cached_jpeg(img: &image::DynamicImage, quality: u8) -> Result<CachedImage> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder.write_image(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(CachedImage {
        bytes: Arc::new(out),
        mime: "image/jpeg",
        is_original_bytes: false,
    })
}

/// Exact box/area downscaler for large scale-down ratios (> 2x, e.g. 6000x4000 -> 360x240).
/// Averages every source pixel in `[x0..x1) × [y0..y1)` per output pixel so fine 1 px lines
/// and high-frequency textures are cleanly anti-aliased without aliasing artifacts (RS-057).
pub(crate) fn fast_downscale(img: image::DynamicImage, max_dim: u32) -> image::DynamicImage {
    let sw = img.width();
    let sh = img.height();
    let longest = sw.max(sh);
    if longest <= max_dim || max_dim == 0 {
        return img;
    }
    if longest <= max_dim.saturating_mul(2) {
        return img.resize(max_dim, max_dim, FilterType::Triangle);
    }

    let (dw, dh) = if sw >= sh {
        (
            max_dim,
            ((sh as u64 * max_dim as u64) / sw as u64).max(1) as u32,
        )
    } else {
        (
            ((sw as u64 * max_dim as u64) / sh as u64).max(1) as u32,
            max_dim,
        )
    };

    let rgb = img.into_rgb8();
    let src = rgb.as_raw();
    let sw_u = sw as usize;
    let sh_u = sh as usize;
    let dw_u = dw as usize;
    let dh_u = dh as usize;
    let mut dst = vec![0u8; dw_u * dh_u * 3];

    for y in 0..dh_u {
        let y0 = ((y as u64 * sh as u64) / dh as u64) as usize;
        let y1 = ((((y + 1) as u64 * sh as u64) / dh as u64) as usize)
            .max(y0 + 1)
            .min(sh_u);
        let dst_row = y * dw_u * 3;

        for x in 0..dw_u {
            let x0 = ((x as u64 * sw as u64) / dw as u64) as usize;
            let x1 = ((((x + 1) as u64 * sw as u64) / dw as u64) as usize)
                .max(x0 + 1)
                .min(sw_u);

            let mut sum_r = 0u64;
            let mut sum_g = 0u64;
            let mut sum_b = 0u64;
            let mut cnt = 0u64;

            for sy in y0..y1 {
                let row_start = (sy * sw_u + x0) * 3;
                let row_end = (sy * sw_u + x1) * 3;
                for px in src[row_start..row_end].as_chunks::<3>().0 {
                    sum_r += u64::from(px[0]);
                    sum_g += u64::from(px[1]);
                    sum_b += u64::from(px[2]);
                }
                cnt += (x1 - x0) as u64;
            }

            let o = dst_row + x * 3;
            let half = cnt / 2;
            dst[o] = ((sum_r + half) / cnt).min(255) as u8;
            dst[o + 1] = ((sum_g + half) / cnt).min(255) as u8;
            dst[o + 2] = ((sum_b + half) / cnt).min(255) as u8;
        }
    }

    image::RgbImage::from_raw(dw, dh, dst)
        .map(image::DynamicImage::ImageRgb8)
        .unwrap_or_else(|| {
            image::DynamicImage::ImageRgb8(rgb).resize(max_dim, max_dim, FilterType::Triangle)
        })
}

/// Builds a crisp Grid thumbnail directly from an already-cached Loupe preview in RAM (zero disk I/O).
fn build_thumb_from_cached_preview(prev: &CachedImage) -> Result<CachedImage> {
    let emb_orient = read_exif_from_bytes(&prev.bytes).orientation;
    let eff_orient = resolve_effective_orientation(1, emb_orient);
    if prev.mime == "image/jpeg"
        && prev.bytes.len() <= ZERO_DECODE_GRID_MAX_BYTES
        && emb_orient == eff_orient
        && jpeg_dimensions_within(&prev.bytes, GRID_MAX_DIM * 2)
    {
        return Ok(prev.clone());
    }
    let decoded = decode_image_bounded(&prev.bytes, None)?;
    let resized = fast_downscale(decoded, GRID_MAX_DIM);
    let oriented = apply_orientation(resized, eff_orient);
    encode_cached_jpeg(&oriented, THUMB_JPEG_QUALITY)
}

fn file_kind(path: &Path) -> Option<MediaKind> {
    let ext = path.extension()?.to_str()?;
    classify_extension(ext)
}

fn build_preview(path: &Path) -> Result<CachedImage> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    match file_kind(path) {
        Some(MediaKind::Standard) => match ext.as_str() {
            "jpg" | "jpeg" => {
                let bytes = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
                Ok(CachedImage {
                    bytes: Arc::new(bytes),
                    mime: "image/jpeg",
                    is_original_bytes: true,
                })
            }
            "png" => {
                let bytes = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
                Ok(CachedImage {
                    bytes: Arc::new(bytes),
                    mime: "image/png",
                    is_original_bytes: true,
                })
            }
            "webp" => {
                let bytes = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
                Ok(CachedImage {
                    bytes: Arc::new(bytes),
                    mime: "image/webp",
                    is_original_bytes: true,
                })
            }
            _ => {
                let raw = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
                let orientation = read_exif_from_bytes(&raw).orientation;
                let img = decode_image_bounded(&raw, None)
                    .with_context(|| format!("Failed to decode {}", path.display()))?;
                let img = apply_orientation(img, orientation);
                encode_cached_jpeg(&img, PREVIEW_JPEG_QUALITY)
            }
        },
        Some(MediaKind::Raw) => {
            let extracted = extract_embedded_jpeg_with_orientation(path)
                .with_context(|| format!("No embedded JPEG preview found in {}", path.display()))?;
            let raw_orientation = extracted.orientation;
            let embedded = extracted.bytes;

            let embedded_orientation = read_exif_from_bytes(&embedded).orientation;
            let effective = resolve_effective_orientation(raw_orientation, embedded_orientation);
            if embedded_orientation != effective {
                let decoded = decode_image_bounded(&embedded, Some(image::ImageFormat::Jpeg))
                    .with_context(|| {
                        format!("Failed to decode embedded JPEG from {}", path.display())
                    })?;
                let rotated = apply_orientation(decoded, effective);
                encode_cached_jpeg(&rotated, PREVIEW_JPEG_QUALITY)
            } else {
                Ok(CachedImage {
                    bytes: Arc::new(embedded),
                    mime: "image/jpeg",
                    is_original_bytes: true,
                })
            }
        }
        None => anyhow::bail!("Unsupported file format: {}", path.display()),
    }
}

/// Fast thumbnail builder:
/// - `fast_strip = true` (Filmstrip): prioritizes sub-millisecond embedded EXIF/IFD thumbnails
///   (zero full-res decode when dimensions and orientation match).
/// - `fast_strip = false` (Grid): uses embedded MPF/RAW previews (zero-decode fast path when compact,
///   within dimension bounds, and orientation-consistent) and exact box/area downscaling.
fn build_thumbnail(path: &Path, fast_strip: bool) -> Result<CachedImage> {
    let max_dim = if fast_strip {
        STRIP_MAX_DIM
    } else {
        GRID_MAX_DIM
    };
    let zero_decode_max_dim = max_dim * 2;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    match file_kind(path) {
        Some(MediaKind::Standard) => {
            // Fast path 1 (Filmstrip JPEGs): serve embedded EXIF IFD1 thumbnail (< 0.5 ms!)
            if fast_strip
                && matches!(ext.as_str(), "jpg" | "jpeg")
                && let Some(exif_thumb) = extract_jpeg_exif_thumb(path)
            {
                let emb_orient = read_exif_from_bytes(&exif_thumb.bytes).orientation;
                let eff_orient = resolve_effective_orientation(exif_thumb.orientation, emb_orient);
                if emb_orient == eff_orient
                    && jpeg_dimensions_within(&exif_thumb.bytes, zero_decode_max_dim)
                {
                    return Ok(CachedImage {
                        bytes: Arc::new(exif_thumb.bytes),
                        mime: "image/jpeg",
                        is_original_bytes: false,
                    });
                }
                if let Ok(decoded) =
                    decode_image_bounded(&exif_thumb.bytes, Some(image::ImageFormat::Jpeg))
                {
                    let resized = fast_downscale(decoded, max_dim);
                    let rotated = apply_orientation(resized, eff_orient);
                    if let Ok(cached) = encode_cached_jpeg(&rotated, THUMB_JPEG_QUALITY) {
                        return Ok(cached);
                    }
                }
            }

            // Fast path 2 (Grid JPEGs): extract embedded MPF preview (typically 1080p ~100-400 KB)
            // instead of decoding a 24–60 MP full-resolution JPEG!
            if !fast_strip
                && matches!(ext.as_str(), "jpg" | "jpeg")
                && let Some(mpf) = extract_jpeg_mpf_preview(path)
            {
                let emb_orient = read_exif_from_bytes(&mpf.bytes).orientation;
                let eff_orient = resolve_effective_orientation(mpf.orientation, emb_orient);
                if mpf.bytes.len() <= ZERO_DECODE_GRID_MAX_BYTES
                    && emb_orient == eff_orient
                    && jpeg_dimensions_within(&mpf.bytes, zero_decode_max_dim)
                {
                    return Ok(CachedImage {
                        bytes: Arc::new(mpf.bytes),
                        mime: "image/jpeg",
                        is_original_bytes: false,
                    });
                }
                if let Ok(decoded) =
                    decode_image_bounded(&mpf.bytes, Some(image::ImageFormat::Jpeg))
                {
                    let resized = fast_downscale(decoded, max_dim);
                    let oriented = apply_orientation(resized, eff_orient);
                    if let Ok(cached) = encode_cached_jpeg(&oriented, THUMB_JPEG_QUALITY) {
                        return Ok(cached);
                    }
                }
            }

            // Single-read path for standard JPEGs (avoids opening file twice for EXIF + decode)
            if matches!(ext.as_str(), "jpg" | "jpeg") {
                let raw = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
                let emb_orient = read_exif_from_bytes(&raw).orientation;
                let eff_orient = resolve_effective_orientation(1, emb_orient);
                if !fast_strip
                    && raw.len() <= ZERO_DECODE_GRID_MAX_BYTES
                    && emb_orient == eff_orient
                    && jpeg_dimensions_within(&raw, zero_decode_max_dim)
                {
                    return Ok(CachedImage {
                        bytes: Arc::new(raw),
                        mime: "image/jpeg",
                        is_original_bytes: true,
                    });
                }
                let decoded = decode_image_bounded(&raw, Some(image::ImageFormat::Jpeg))
                    .with_context(|| format!("Failed to decode {}", path.display()))?;
                let resized = fast_downscale(decoded, max_dim);
                let oriented = apply_orientation(resized, eff_orient);
                return encode_cached_jpeg(&oriented, THUMB_JPEG_QUALITY);
            }

            // Non-JPEG standard images (PNG, WebP, TIFF)
            let raw = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
            let orientation = read_exif_from_bytes(&raw).orientation;
            let decoded = decode_image_bounded(&raw, None)
                .with_context(|| format!("Failed to decode {}", path.display()))?;
            let resized = fast_downscale(decoded, max_dim);
            let oriented = apply_orientation(resized, orientation);
            encode_cached_jpeg(&oriented, THUMB_JPEG_QUALITY)
        }
        Some(MediaKind::Raw) => {
            let prefer_min = if fast_strip { 3_000 } else { 25_000 };
            let extracted = extract_raw_thumb_with_orientation(path, prefer_min)
                .with_context(|| format!("No embedded preview in {}", path.display()))?;
            let raw_orient = extracted.orientation;
            let embedded = extracted.bytes;
            let emb_orient = read_exif_from_bytes(&embedded).orientation;
            let eff_orient = resolve_effective_orientation(raw_orient, emb_orient);

            // Zero-decode fast path: serve compact embedded RAW previews directly to WebKit's SIMD
            // decoder only when size, pixel dimensions, and orientation are all consistent.
            let zero_decode_limit = if fast_strip {
                180 * 1024
            } else {
                ZERO_DECODE_GRID_MAX_BYTES
            };
            if embedded.len() <= zero_decode_limit
                && emb_orient == eff_orient
                && jpeg_dimensions_within(&embedded, zero_decode_max_dim)
            {
                return Ok(CachedImage {
                    bytes: Arc::new(embedded),
                    mime: "image/jpeg",
                    is_original_bytes: true,
                });
            }

            let decoded = decode_image_bounded(&embedded, Some(image::ImageFormat::Jpeg))
                .with_context(|| {
                    format!("Failed to decode embedded preview in {}", path.display())
                })?;
            let resized = fast_downscale(decoded, max_dim);
            let oriented = apply_orientation(resized, eff_orient);
            encode_cached_jpeg(&oriented, THUMB_JPEG_QUALITY)
        }
        None => anyhow::bail!("Unsupported file format: {}", path.display()),
    }
}

pub fn read_image_exif(path: &Path) -> crate::preview::exif::ExifInfo {
    let mut info = crate::preview::exif::read_exif_from_path(path);
    if matches!(file_kind(path), Some(MediaKind::Raw))
        && info.has_missing_fields()
        && let Some(extracted) = extract_embedded_jpeg_with_orientation(path)
    {
        let mut emb_info = crate::preview::exif::read_exif_from_bytes(&extracted.bytes);
        emb_info.orientation =
            resolve_effective_orientation(extracted.orientation, emb_info.orientation);
        info.merge_missing_from(emb_info);
    }
    info
}

pub fn decode_protocol_request(uri: &str) -> Option<ProtocolRequest> {
    let (scheme, rest) = uri.split_once("://")?;
    let (authority, path_and_query) = rest.split_once('/')?;

    // Strictly allow only RapidSelect's own custom protocol origins before parsing routes or
    // touching the filesystem or network (RS-080):
    // - macOS/Linux: `rapidselect://localhost/...`
    // - Windows WebView2: `http://rapidselect.localhost/...`
    let scheme_lower = scheme.to_ascii_lowercase();
    let authority_lower = authority.to_ascii_lowercase();
    if !matches!(
        (scheme_lower.as_str(), authority_lower.as_str()),
        ("rapidselect", "localhost") | ("http", "rapidselect.localhost")
    ) {
        return None;
    }

    if path_and_query.contains('#') {
        return None;
    }

    let (route, query) = path_and_query.split_once('?')?;

    if let Some(immich_kind) = route.strip_prefix("immich/") {
        let kind = match immich_kind {
            "strip" => ProtocolKind::Strip,
            "thumb" => ProtocolKind::Thumb,
            "preview" => ProtocolKind::Preview,
            _ => return None,
        };
        for pair in query.split('&') {
            if let Some(encoded) = pair.strip_prefix("id=") {
                let decoded = urlencoding::decode(encoded).ok()?;
                let asset_id = decoded.into_owned();
                if crate::integration::immich::is_valid_uuid(&asset_id) {
                    return Some(ProtocolRequest::Immich { kind, asset_id });
                }
                return None;
            }
        }
        return None;
    }

    let kind = match route {
        "strip" => ProtocolKind::Strip,
        "thumb" => ProtocolKind::Thumb,
        "preview" => ProtocolKind::Preview,
        _ => return None,
    };

    for pair in query.split('&') {
        if let Some(encoded) = pair.strip_prefix("path=") {
            let decoded = urlencoding::decode(encoded).ok()?;
            let path_str = decoded.into_owned();
            if path_str.is_empty() || path_str.contains('\0') {
                return None;
            }
            return Some(ProtocolRequest::Local {
                kind,
                path: PathBuf::from(path_str),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_img(size: usize) -> CachedImage {
        CachedImage {
            bytes: Arc::new(vec![0u8; size]),
            mime: "image/jpeg",
            is_original_bytes: true,
        }
    }

    #[test]
    fn byte_lru_evicts_oldest_entries_when_over_budget() {
        let mut cache = ByteLru::new(16, 1000);
        cache.put("a".to_string(), fake_img(400));
        cache.put("b".to_string(), fake_img(400));
        assert_eq!(cache.total_bytes, 800);
        assert!(cache.contains("a"));
        assert!(cache.contains("b"));

        // Touch "a" so "b" becomes LRU, then insert "c" (400 bytes -> 1200 > 1000 -> evicts "b")
        assert!(cache.get("a").is_some());
        cache.put("c".to_string(), fake_img(400));
        assert!(cache.contains("a"));
        assert!(!cache.contains("b"));
        assert!(cache.contains("c"));
        assert_eq!(cache.total_bytes, 800);

        cache.remove("a");
        assert_eq!(cache.total_bytes, 400);
    }

    #[test]
    fn fast_downscale_preserves_aspect_and_bounds() {
        let big = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            3000,
            2000,
            image::Rgb([120, 80, 40]),
        ));
        let out = fast_downscale(big, 360);
        assert_eq!(out.width(), 360);
        assert_eq!(out.height(), 240);
        let px = out.to_rgb8().get_pixel(100, 100).0;
        assert_eq!(px, [120, 80, 40]);
    }

    #[test]
    fn decodes_local_and_immich_protocol_uris_strictly() {
        let id = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(
            decode_protocol_request(&format!("rapidselect://localhost/immich/preview?id={id}")),
            Some(ProtocolRequest::Immich {
                kind: ProtocolKind::Preview,
                asset_id: id.to_string(),
            })
        );
        assert_eq!(
            decode_protocol_request(&format!(
                "http://rapidselect.localhost/immich/strip?id={id}"
            )),
            Some(ProtocolRequest::Immich {
                kind: ProtocolKind::Strip,
                asset_id: id.to_string(),
            })
        );
        // Rejects invalid / path-traversal IDs
        assert!(
            decode_protocol_request("rapidselect://localhost/immich/strip?id=../secret").is_none()
        );
        assert_eq!(
            decode_protocol_request("rapidselect://localhost/thumb?path=%2Fphotos%2FDSC01.ARW"),
            Some(ProtocolRequest::Local {
                kind: ProtocolKind::Thumb,
                path: PathBuf::from("/photos/DSC01.ARW"),
            })
        );
        assert_eq!(
            decode_protocol_request(
                "http://rapidselect.localhost/preview?path=%2Fphotos%2FDSC01.ARW"
            ),
            Some(ProtocolRequest::Local {
                kind: ProtocolKind::Preview,
                path: PathBuf::from("/photos/DSC01.ARW"),
            })
        );

        // Rejects wrong schemes, wrong hosts, userinfo, unexpected ports, and relative URIs (RS-080)
        assert!(
            decode_protocol_request("https://evil.com/thumb?path=%2Fphotos%2FDSC01.ARW").is_none()
        );
        assert!(
            decode_protocol_request(
                "https://rapidselect.localhost/thumb?path=%2Fphotos%2FDSC01.ARW"
            )
            .is_none()
        );
        assert!(
            decode_protocol_request("rapidselect://evil.com/thumb?path=%2Fphotos%2FDSC01.ARW")
                .is_none()
        );
        assert!(
            decode_protocol_request("http://localhost/thumb?path=%2Fphotos%2FDSC01.ARW").is_none()
        );
        assert!(
            decode_protocol_request(
                "http://rapidselect.localhost.evil.com/thumb?path=%2Fphotos%2FDSC01.ARW"
            )
            .is_none()
        );
        assert!(
            decode_protocol_request(
                "http://rapidselect.localhost:8080/thumb?path=%2Fphotos%2FDSC01.ARW"
            )
            .is_none()
        );
        assert!(
            decode_protocol_request(
                "rapidselect://user@localhost/thumb?path=%2Fphotos%2FDSC01.ARW"
            )
            .is_none()
        );
        assert!(decode_protocol_request("file:///etc/passwd?path=%2Fetc%2Fpasswd").is_none());
        assert!(decode_protocol_request("/thumb?path=%2Fphotos%2FDSC01.ARW").is_none());
        assert!(
            decode_protocol_request(&format!("rapidselect://evil.com/immich/preview?id={id}"))
                .is_none()
        );
        assert!(
            decode_protocol_request("rapidselect://localhost/thumb?path=%2Fphotos%2Fa.jpg#frag")
                .is_none()
        );
        assert!(decode_protocol_request("rapidselect://localhost/thumb?path=").is_none());
    }

    #[test]
    fn put_cached_if_generation_rejects_stale_fill_after_clear() {
        let cache = PreviewCache::new();
        let gen_before = cache.current_generation();
        assert_eq!(gen_before, 1);

        assert!(cache.put_cached_if_generation(
            ProtocolKind::Preview,
            "immich::srv::u1::lg1::v1::id-1".to_string(),
            fake_img(128),
            gen_before,
        ));
        assert!(
            cache
                .try_get_cached(ProtocolKind::Preview, "immich::srv::u1::lg1::v1::id-1")
                .is_some()
        );

        cache.clear();
        let gen_after = cache.current_generation();
        assert!(gen_after > gen_before);
        assert!(
            cache
                .try_get_cached(ProtocolKind::Preview, "immich::srv::u1::lg1::v1::id-1")
                .is_none()
        );

        // Stale in-flight fill using the pre-clear generation must NOT repopulate the cache
        assert!(!cache.put_cached_if_generation(
            ProtocolKind::Preview,
            "immich::srv::u1::lg1::v1::id-1".to_string(),
            fake_img(128),
            gen_before,
        ));
        assert!(
            cache
                .try_get_cached(ProtocolKind::Preview, "immich::srv::u1::lg1::v1::id-1")
                .is_none()
        );

        // Current generation fill succeeds
        assert!(cache.put_cached_if_generation(
            ProtocolKind::Preview,
            "immich::srv::u1::lg2::v2::id-1".to_string(),
            fake_img(128),
            gen_after,
        ));
        assert!(
            cache
                .try_get_cached(ProtocolKind::Preview, "immich::srv::u1::lg2::v2::id-1")
                .is_some()
        );
    }

    #[test]
    fn evict_where_removes_only_matching_keys() {
        let cache = PreviewCache::new();
        let id_a = "11111111-1111-4111-8111-111111111111";
        let id_b = "22222222-2222-4222-8222-222222222222";
        let key_a_strip = format!("immich::https://s::u1::lg1::v1::{id_a}");
        let key_a_preview = format!("immich::https://s::u1::lg2::v2::{id_a}");
        let key_b_strip = format!("immich::https://s::u1::lg1::v1::{id_b}");
        let local_key = "/photos/DSC0001.ARW".to_string();

        cache.put_cached(ProtocolKind::Strip, key_a_strip.clone(), fake_img(64));
        cache.put_cached(ProtocolKind::Preview, key_a_preview.clone(), fake_img(64));
        cache.put_cached(ProtocolKind::Strip, key_b_strip.clone(), fake_img(64));
        cache.put_cached(ProtocolKind::Thumb, local_key.clone(), fake_img(64));

        cache.evict_where(|k| k.starts_with("immich::") && k.rsplit("::").next() == Some(id_a));

        assert!(
            cache
                .try_get_cached(ProtocolKind::Strip, &key_a_strip)
                .is_none()
        );
        assert!(
            cache
                .try_get_cached(ProtocolKind::Preview, &key_a_preview)
                .is_none()
        );
        assert!(
            cache
                .try_get_cached(ProtocolKind::Strip, &key_b_strip)
                .is_some()
        );
        assert!(
            cache
                .try_get_cached(ProtocolKind::Thumb, &local_key)
                .is_some()
        );
    }

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_cache_{tag}_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn encode_rgb_jpeg(img: &image::RgbImage, quality: u8) -> Vec<u8> {
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality)
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
        out
    }

    fn inject_exif_app1(jpeg: &[u8], tiff: &[u8]) -> Vec<u8> {
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let seg_len = (2 + 6 + tiff.len()) as u16;
        let mut out = Vec::with_capacity(jpeg.len() + 4 + 6 + tiff.len());
        out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.extend_from_slice(b"Exif\0\0");
        out.extend_from_slice(tiff);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn png_crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn make_png_header_with_color(width: u32, height: u32, color_type: u8) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&png_crc32(&ihdr).to_be_bytes());
        // Include a minimal IDAT chunk so `png` accepts the header during `into_dimensions()`.
        let idat = b"IDAT\x78\x9c\x03\x00\x00\x00\x00\x01";
        out.extend_from_slice(&((idat.len() - 4) as u32).to_be_bytes());
        out.extend_from_slice(idat);
        out.extend_from_slice(&png_crc32(idat).to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"IEND");
        out.extend_from_slice(&png_crc32(b"IEND").to_be_bytes());
        out
    }

    fn make_png_header(width: u32, height: u32) -> Vec<u8> {
        make_png_header_with_color(width, height, 2)
    }

    #[test]
    fn byte_lru_rejects_single_over_budget_entry() {
        let mut cache = ByteLru::new(16, 1000);
        cache.put("a".to_string(), fake_img(400));
        assert_eq!(cache.total_bytes, 400);

        // Single entry larger than max_bytes must never be cached and must preserve budget.
        cache.put("huge".to_string(), fake_img(1500));
        assert!(!cache.contains("huge"));
        assert!(cache.contains("a"));
        assert!(cache.total_bytes <= 1000);
        assert_eq!(cache.total_bytes, 400);

        // Overwriting an existing key with an over-budget value removes the old entry without caching the huge one.
        cache.put("a".to_string(), fake_img(1500));
        assert!(!cache.contains("a"));
        assert_eq!(cache.total_bytes, 0);

        // Exact-budget entry succeeds and keeps total_bytes <= max_bytes.
        cache.put("exact".to_string(), fake_img(1000));
        assert!(cache.contains("exact"));
        assert_eq!(cache.total_bytes, 1000);

        // Verify CachedImage::into_bytes works for both single-owner and shared Arcs.
        let single = fake_img(32);
        assert_eq!(single.into_bytes().len(), 32);
        let shared = fake_img(48);
        let shared_clone = shared.clone();
        assert_eq!(shared.into_bytes().len(), 48);
        assert_eq!(shared_clone.bytes.len(), 48);
    }

    #[test]
    fn decode_image_bounded_rejects_decompression_bomb_dimensions() {
        // Exceeds MAX_DECODE_DIM (24_000 px)
        let bomb_dim = make_png_header(30_000, 1_000);
        assert!(
            decode_image_bounded(&bomb_dim, None).is_err(),
            "30000x1000 header must be rejected before pixel allocation"
        );

        // Within per-axis limit (20_000 <= 24_000), RGB 1.2 GiB exceeds max_alloc (512 MiB)
        let bomb_alloc = make_png_header(20_000, 20_000);
        assert!(
            decode_image_bounded(&bomb_alloc, None).is_err(),
            "20000x20000 RGB header must be rejected by decode memory limits"
        );

        // Within per-axis limit & max_alloc (16_000x16_000 8-bit grayscale = 256 MiB < 512 MiB),
        // but exceeds MAX_DECODE_PIXELS (256 MP > 250 MP)
        let bomb_pixels = make_png_header_with_color(16_000, 16_000, 0);
        let err = decode_image_bounded(&bomb_pixels, None)
            .expect_err("16000x16000 (256 MP) header must be rejected");
        assert!(
            err.to_string().contains("exceeds safety limit"),
            "unexpected error: {err}"
        );

        // Normal small image decodes cleanly
        let small = image::RgbImage::from_pixel(16, 12, image::Rgb([10, 20, 30]));
        let jpg = encode_rgb_jpeg(&small, 85);
        let decoded = decode_image_bounded(&jpg, Some(image::ImageFormat::Jpeg)).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (16, 12));
    }

    #[test]
    fn build_thumbnail_downscales_high_res_low_byte_jpeg_instead_of_zero_decode() {
        let dir = temp_test_dir("zero_decode_dim");
        let jpg_path = dir.join("solid_high_res.jpg");

        let solid = image::RgbImage::from_pixel(2000, 1500, image::Rgb([40, 120, 200]));
        let bytes = encode_rgb_jpeg(&solid, 75);
        assert!(
            bytes.len() <= ZERO_DECODE_GRID_MAX_BYTES,
            "solid 2000x1500 JPEG should be under 450 KiB (got {} bytes)",
            bytes.len()
        );
        fs::write(&jpg_path, &bytes).unwrap();

        let grid = build_thumbnail(&jpg_path, false).unwrap();
        let grid_img = decode_image_bounded(&grid.bytes, Some(image::ImageFormat::Jpeg)).unwrap();
        assert!(
            grid_img.width().max(grid_img.height()) <= GRID_MAX_DIM,
            "grid thumbnail must be downscaled to <= {} px, got {}x{}",
            GRID_MAX_DIM,
            grid_img.width(),
            grid_img.height()
        );
        assert_eq!((grid_img.width(), grid_img.height()), (360, 270));

        let strip = build_thumbnail(&jpg_path, true).unwrap();
        let strip_img = decode_image_bounded(&strip.bytes, Some(image::ImageFormat::Jpeg)).unwrap();
        assert!(
            strip_img.width().max(strip_img.height()) <= STRIP_MAX_DIM,
            "strip thumbnail must be downscaled to <= {} px, got {}x{}",
            STRIP_MAX_DIM,
            strip_img.width(),
            strip_img.height()
        );
        assert_eq!((strip_img.width(), strip_img.height()), (220, 165));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fast_downscale_area_averages_fine_stripes_without_aliasing() {
        let mut vertical = image::RgbImage::new(400, 400);
        for y in 0..400 {
            for x in 0..400 {
                let v = if x % 2 == 0 { 0u8 } else { 255u8 };
                vertical.put_pixel(x, y, image::Rgb([v, v, v]));
            }
        }
        let out_v = fast_downscale(image::DynamicImage::ImageRgb8(vertical), 100).to_rgb8();
        assert_eq!((out_v.width(), out_v.height()), (100, 100));
        for px in out_v.pixels() {
            for ch in px.0 {
                assert!(
                    (120..=135).contains(&ch),
                    "expected anti-aliased mid-gray (~128) for vertical 1px stripes, got {ch}"
                );
            }
        }

        let mut horizontal = image::RgbImage::new(400, 400);
        for y in 0..400 {
            let v = if y % 2 == 0 { 0u8 } else { 255u8 };
            for x in 0..400 {
                horizontal.put_pixel(x, y, image::Rgb([v, v, v]));
            }
        }
        let out_h = fast_downscale(image::DynamicImage::ImageRgb8(horizontal), 100).to_rgb8();
        assert_eq!((out_h.width(), out_h.height()), (100, 100));
        for px in out_h.pixels() {
            for ch in px.0 {
                assert!(
                    (120..=135).contains(&ch),
                    "expected anti-aliased mid-gray (~128) for horizontal 1px stripes, got {ch}"
                );
            }
        }
    }

    #[test]
    fn raw_conflicting_orientation_produces_identical_upright_output_in_preview_and_thumb() {
        let dir = temp_test_dir("raw_conflict_orient");
        let raw_path = dir.join("DSC0099.ARW");

        // Landscape 400x200 source with red top-left corner and blue bottom-right corner.
        // Rotating 90 deg CW (orientation 6) turns it into 200x400 portrait with red at top-right
        // and blue at bottom-left.
        let mut src = image::RgbImage::from_pixel(400, 200, image::Rgb([20, 20, 20]));
        for y in 0..100 {
            for x in 0..100 {
                src.put_pixel(x, y, image::Rgb([255, 0, 0]));
            }
        }
        for y in 100..200 {
            for x in 300..400 {
                src.put_pixel(x, y, image::Rgb([0, 0, 255]));
            }
        }

        let base_jpg = encode_rgb_jpeg(&src, 90);
        let mut emb_tiff = Vec::new();
        emb_tiff.extend_from_slice(b"II");
        emb_tiff.extend_from_slice(&42u16.to_le_bytes());
        emb_tiff.extend_from_slice(&8u32.to_le_bytes());
        emb_tiff.extend_from_slice(&1u16.to_le_bytes());
        emb_tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        emb_tiff.extend_from_slice(&3u16.to_le_bytes());
        emb_tiff.extend_from_slice(&1u32.to_le_bytes());
        emb_tiff.extend_from_slice(&8u16.to_le_bytes()); // Conflicting embedded orientation = 8
        emb_tiff.extend_from_slice(&0u16.to_le_bytes());
        emb_tiff.extend_from_slice(&0u32.to_le_bytes());

        let embedded_jpg = inject_exif_app1(&base_jpg, &emb_tiff);
        assert!(embedded_jpg.len() > 1024);
        assert_eq!(read_exif_from_bytes(&embedded_jpg).orientation, 8);

        // Primary RAW TIFF container declares IFD0 orientation = 6.
        let mut raw_tiff = Vec::new();
        raw_tiff.extend_from_slice(b"II");
        raw_tiff.extend_from_slice(&42u16.to_le_bytes());
        raw_tiff.extend_from_slice(&8u32.to_le_bytes());
        raw_tiff.extend_from_slice(&3u16.to_le_bytes());
        raw_tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        raw_tiff.extend_from_slice(&3u16.to_le_bytes());
        raw_tiff.extend_from_slice(&1u32.to_le_bytes());
        raw_tiff.extend_from_slice(&6u16.to_le_bytes()); // Primary RAW orientation = 6
        raw_tiff.extend_from_slice(&0u16.to_le_bytes());
        raw_tiff.extend_from_slice(&0x0201u16.to_le_bytes());
        raw_tiff.extend_from_slice(&4u16.to_le_bytes());
        raw_tiff.extend_from_slice(&1u32.to_le_bytes());
        raw_tiff.extend_from_slice(&50u32.to_le_bytes());
        raw_tiff.extend_from_slice(&0x0202u16.to_le_bytes());
        raw_tiff.extend_from_slice(&4u16.to_le_bytes());
        raw_tiff.extend_from_slice(&1u32.to_le_bytes());
        raw_tiff.extend_from_slice(&(embedded_jpg.len() as u32).to_le_bytes());
        raw_tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(raw_tiff.len(), 50);
        raw_tiff.extend_from_slice(&embedded_jpg);
        fs::write(&raw_path, &raw_tiff).unwrap();

        let assert_upright_rotated_6 = |label: &str, cached: &CachedImage| {
            // Re-encoded output must have EXIF orientation 1 so WebView never double-rotates.
            assert_eq!(
                read_exif_from_bytes(&cached.bytes).orientation,
                1,
                "{label} must strip conflicting EXIF orientation"
            );
            let rgb = decode_image_bounded(&cached.bytes, Some(image::ImageFormat::Jpeg))
                .unwrap()
                .to_rgb8();
            let (w, h) = (rgb.width(), rgb.height());
            assert!(
                h > w,
                "{label} must be portrait after orientation 6 rotation, got {w}x{h}"
            );
            let top_right = rgb.get_pixel(w - w / 8, h / 8).0;
            let bottom_left = rgb.get_pixel(w / 8, h - h / 8).0;
            assert!(
                top_right[0] > 180 && top_right[1] < 60 && top_right[2] < 60,
                "{label} top-right should be red after 90 CW rotation, got {top_right:?}"
            );
            assert!(
                bottom_left[2] > 180 && bottom_left[0] < 60 && bottom_left[1] < 60,
                "{label} bottom-left should be blue after 90 CW rotation, got {bottom_left:?}"
            );
        };

        let preview = build_preview(&raw_path).unwrap();
        let grid = build_thumbnail(&raw_path, false).unwrap();
        let strip = build_thumbnail(&raw_path, true).unwrap();

        assert_upright_rotated_6("preview", &preview);
        assert_upright_rotated_6("grid thumb", &grid);
        assert_upright_rotated_6("strip thumb", &strip);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_cache_key_changes_when_file_is_modified_and_evict_clears_versioned_entries() {
        let dir = temp_test_dir("versioned_keys");
        let jpg_path = dir.join("sample.jpg");
        let path_str = jpg_path.to_string_lossy().into_owned();

        let img_v1 = image::RgbImage::from_pixel(64, 64, image::Rgb([220, 40, 40]));
        fs::write(&jpg_path, encode_rgb_jpeg(&img_v1, 85)).unwrap();

        let key1 = local_cache_key(&jpg_path).expect("key for v1");
        assert!(key1.starts_with("local::"));

        let cache = PreviewCache::new();
        let _ = cache.get_preview(&path_str).unwrap();
        let _ = cache.get_thumb(&path_str).unwrap();
        let _ = cache.get_strip(&path_str).unwrap();

        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &jpg_path)
                .is_some()
        );
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Thumb, &jpg_path)
                .is_some()
        );
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Strip, &jpg_path)
                .is_some()
        );

        // Overwrite with a different-sized image so the versioned cache key changes immediately.
        let mut img_v2 = image::RgbImage::new(160, 120);
        for y in 0..120 {
            for x in 0..160 {
                img_v2.put_pixel(
                    x,
                    y,
                    image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]),
                );
            }
        }
        fs::write(&jpg_path, encode_rgb_jpeg(&img_v2, 92)).unwrap();

        let key2 = local_cache_key(&jpg_path).expect("key for v2");
        assert_ne!(key1, key2);
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &jpg_path)
                .is_none(),
            "stale v1 entry must not be returned after file modification"
        );

        // Populate v2 entry as well, then evict by plain path and confirm both versions are removed.
        let _ = cache.get_preview(&path_str).unwrap();
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &jpg_path)
                .is_some()
        );

        cache.evict(&[path_str]);
        assert!(cache.try_get_cached(ProtocolKind::Preview, &key1).is_none());
        assert!(cache.try_get_cached(ProtocolKind::Preview, &key2).is_none());
        assert!(cache.try_get_cached(ProtocolKind::Thumb, &key1).is_none());
        assert!(cache.try_get_cached(ProtocolKind::Strip, &key1).is_none());
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &jpg_path)
                .is_none()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_image_exif_merges_missing_fields_from_embedded_jpeg_without_clobbering_raw_fields() {
        let dir = temp_test_dir("exif_merge");
        let raw_path = dir.join("DSC0200.ARW");

        let mut grad = image::RgbImage::new(160, 120);
        for y in 0..120 {
            for x in 0..160 {
                grad.put_pixel(
                    x,
                    y,
                    image::Rgb([
                        (((x * 37) ^ (y * 17)) & 0xFF) as u8,
                        ((x * 13 + y * 53) & 0xFF) as u8,
                        (((x * 29) ^ (y * 41)) & 0xFF) as u8,
                    ]),
                );
            }
        }
        let base_jpg = encode_rgb_jpeg(&grad, 90);

        // Build embedded JPEG EXIF TIFF containing fallback Make/Model + ExifIFD (FNumber, ISO, LensModel).
        let make_emb = b"FallbackMake\0"; // 13 bytes
        let model_emb = b"FallbackCam\0"; // 12 bytes
        let lens_emb = b"FE 35mm F1.4 GM\0"; // 16 bytes
        let mut emb_tiff = Vec::new();
        emb_tiff.extend_from_slice(b"II");
        emb_tiff.extend_from_slice(&42u16.to_le_bytes());
        emb_tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 @ 8 (3 entries -> ends at 50)
        emb_tiff.extend_from_slice(&3u16.to_le_bytes());
        emb_tiff.extend_from_slice(&0x010Fu16.to_le_bytes());
        emb_tiff.extend_from_slice(&2u16.to_le_bytes());
        emb_tiff.extend_from_slice(&(make_emb.len() as u32).to_le_bytes());
        emb_tiff.extend_from_slice(&50u32.to_le_bytes());
        emb_tiff.extend_from_slice(&0x0110u16.to_le_bytes());
        emb_tiff.extend_from_slice(&2u16.to_le_bytes());
        emb_tiff.extend_from_slice(&(model_emb.len() as u32).to_le_bytes());
        emb_tiff.extend_from_slice(&64u32.to_le_bytes());
        emb_tiff.extend_from_slice(&0x8769u16.to_le_bytes());
        emb_tiff.extend_from_slice(&4u16.to_le_bytes());
        emb_tiff.extend_from_slice(&1u32.to_le_bytes());
        emb_tiff.extend_from_slice(&76u32.to_le_bytes());
        emb_tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(emb_tiff.len(), 50);
        emb_tiff.extend_from_slice(make_emb);
        emb_tiff.push(0); // align to 64
        assert_eq!(emb_tiff.len(), 64);
        emb_tiff.extend_from_slice(model_emb);
        assert_eq!(emb_tiff.len(), 76);
        // ExifIFD @ 76 (3 entries -> ends at 118)
        emb_tiff.extend_from_slice(&3u16.to_le_bytes());
        emb_tiff.extend_from_slice(&0x829Du16.to_le_bytes()); // FNumber
        emb_tiff.extend_from_slice(&5u16.to_le_bytes()); // RATIONAL
        emb_tiff.extend_from_slice(&1u32.to_le_bytes());
        emb_tiff.extend_from_slice(&118u32.to_le_bytes());
        emb_tiff.extend_from_slice(&0x8827u16.to_le_bytes()); // ISO
        emb_tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        emb_tiff.extend_from_slice(&1u32.to_le_bytes());
        emb_tiff.extend_from_slice(&400u16.to_le_bytes());
        emb_tiff.extend_from_slice(&0u16.to_le_bytes());
        emb_tiff.extend_from_slice(&0xA434u16.to_le_bytes()); // LensModel
        emb_tiff.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        emb_tiff.extend_from_slice(&(lens_emb.len() as u32).to_le_bytes());
        emb_tiff.extend_from_slice(&126u32.to_le_bytes());
        emb_tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(emb_tiff.len(), 118);
        emb_tiff.extend_from_slice(&14u32.to_le_bytes());
        emb_tiff.extend_from_slice(&10u32.to_le_bytes());
        assert_eq!(emb_tiff.len(), 126);
        emb_tiff.extend_from_slice(lens_emb);

        let embedded_jpg = inject_exif_app1(&base_jpg, &emb_tiff);
        assert!(embedded_jpg.len() > 1024);

        let parsed_emb = read_exif_from_bytes(&embedded_jpg);
        assert_eq!(
            parsed_emb.camera.as_deref(),
            Some("FallbackMake FallbackCam")
        );
        assert_eq!(parsed_emb.lens.as_deref(), Some("FE 35mm F1.4 GM"));
        assert_eq!(parsed_emb.aperture.as_deref(), Some("f/1.4"));
        assert_eq!(parsed_emb.iso.as_deref(), Some("ISO 400"));

        // Primary RAW TIFF has authoritative camera Make/Model but omits lens, aperture, and ISO.
        let make_raw = b"SONY\0"; // 5 bytes
        let model_raw = b"ILCE-7M4\0"; // 9 bytes
        let mut raw_tiff = Vec::new();
        raw_tiff.extend_from_slice(b"II");
        raw_tiff.extend_from_slice(&42u16.to_le_bytes());
        raw_tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 @ 8 (5 entries -> ends at 74)
        raw_tiff.extend_from_slice(&5u16.to_le_bytes());
        raw_tiff.extend_from_slice(&0x010Fu16.to_le_bytes());
        raw_tiff.extend_from_slice(&2u16.to_le_bytes());
        raw_tiff.extend_from_slice(&(make_raw.len() as u32).to_le_bytes());
        raw_tiff.extend_from_slice(&74u32.to_le_bytes());
        raw_tiff.extend_from_slice(&0x0110u16.to_le_bytes());
        raw_tiff.extend_from_slice(&2u16.to_le_bytes());
        raw_tiff.extend_from_slice(&(model_raw.len() as u32).to_le_bytes());
        raw_tiff.extend_from_slice(&80u32.to_le_bytes());
        raw_tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        raw_tiff.extend_from_slice(&3u16.to_le_bytes());
        raw_tiff.extend_from_slice(&1u32.to_le_bytes());
        raw_tiff.extend_from_slice(&1u16.to_le_bytes());
        raw_tiff.extend_from_slice(&0u16.to_le_bytes());
        raw_tiff.extend_from_slice(&0x0201u16.to_le_bytes());
        raw_tiff.extend_from_slice(&4u16.to_le_bytes());
        raw_tiff.extend_from_slice(&1u32.to_le_bytes());
        raw_tiff.extend_from_slice(&90u32.to_le_bytes());
        raw_tiff.extend_from_slice(&0x0202u16.to_le_bytes());
        raw_tiff.extend_from_slice(&4u16.to_le_bytes());
        raw_tiff.extend_from_slice(&1u32.to_le_bytes());
        raw_tiff.extend_from_slice(&(embedded_jpg.len() as u32).to_le_bytes());
        raw_tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(raw_tiff.len(), 74);
        raw_tiff.extend_from_slice(make_raw);
        raw_tiff.push(0); // align to 80
        assert_eq!(raw_tiff.len(), 80);
        raw_tiff.extend_from_slice(model_raw);
        raw_tiff.push(0); // align to 90
        assert_eq!(raw_tiff.len(), 90);
        raw_tiff.extend_from_slice(&embedded_jpg);
        fs::write(&raw_path, &raw_tiff).unwrap();

        let merged = read_image_exif(&raw_path);
        assert_eq!(
            merged.camera.as_deref(),
            Some("SONY ILCE-7M4"),
            "RAW camera field must not be clobbered by embedded JPEG EXIF"
        );
        assert_eq!(merged.lens.as_deref(), Some("FE 35mm F1.4 GM"));
        assert_eq!(merged.aperture.as_deref(), Some("f/1.4"));
        assert_eq!(merged.iso.as_deref(), Some("ISO 400"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_for_generation_aborts_and_does_not_repopulate_after_clear_or_evict() {
        let dir = temp_test_dir("gen_fence");
        let jpg_path = dir.join("photo.jpg");
        let img = image::RgbImage::from_pixel(64, 48, image::Rgb([80, 120, 160]));
        fs::write(&jpg_path, encode_rgb_jpeg(&img, 85)).unwrap();
        let path_str = jpg_path.to_string_lossy().into_owned();

        let cache = PreviewCache::new();
        let stale_gen = cache.current_generation();
        cache.clear();
        assert_ne!(cache.current_generation(), stale_gen);

        assert!(
            cache
                .get_preview_for_generation(&path_str, stale_gen)
                .is_err(),
            "stale preview decode must abort after clear()"
        );
        assert!(
            cache
                .get_thumb_for_generation(&path_str, stale_gen)
                .is_err(),
            "stale thumb decode must abort after clear()"
        );
        assert!(
            cache
                .get_strip_for_generation(&path_str, stale_gen)
                .is_err(),
            "stale strip decode must abort after clear()"
        );
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &jpg_path)
                .is_none(),
            "aborted decode must never repopulate cache"
        );

        // Also verify `evict()` bumps generation so in-flight decodes cannot repopulate
        // on coarse-mtime filesystems after an external Modify event.
        let gen_before_evict = cache.current_generation();
        cache.evict(std::slice::from_ref(&path_str));
        assert_ne!(cache.current_generation(), gen_before_evict);
        assert!(
            cache
                .get_preview_for_generation(&path_str, gen_before_evict)
                .is_err()
        );
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &jpg_path)
                .is_none()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn queued_prefetch_previews_does_not_repopulate_after_clear() {
        let dir = temp_test_dir("prefetch_gen_fence");
        let jpg_path = dir.join("old_folder.jpg");
        let img = image::RgbImage::from_pixel(64, 48, image::Rgb([30, 140, 200]));
        fs::write(&jpg_path, encode_rgb_jpeg(&img, 85)).unwrap();
        let path_str = jpg_path.to_string_lossy().into_owned();

        let cache = Arc::new(PreviewCache::new());
        // Saturate prefetch_sem so the spawned prefetch task stays queued until after `clear()`.
        let held_permits = cache
            .prefetch_sem
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_PREFETCH as u32)
            .await
            .unwrap();

        let expected_gen = cache.current_generation();
        let cache_clone = Arc::clone(&cache);
        let path_clone = path_str.clone();
        let queued = tokio::spawn(async move {
            let _permit = cache_clone.prefetch_sem.clone().acquire_owned().await.ok();
            if cache_clone.current_generation() == expected_gen {
                let c = Arc::clone(&cache_clone);
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = c.get_preview_for_generation(&path_clone, expected_gen);
                })
                .await;
            }
        });

        // Switch folder / clear cache while task is queued behind prefetch_sem
        cache.clear();
        drop(held_permits);
        queued.await.unwrap();

        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &jpg_path)
                .is_none(),
            "queued old-folder prefetch must not repopulate cleared cache"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
