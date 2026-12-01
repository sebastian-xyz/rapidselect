use anyhow::{Context, Result};
use image::ImageEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use lru::LruCache;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Semaphore;

use crate::preview::exif::{apply_orientation, read_exif_from_bytes};
use crate::preview::jpeg_meta::{extract_jpeg_exif_thumb, extract_jpeg_mpf_preview};
use crate::preview::raw_extract::{
    extract_embedded_jpeg, extract_embedded_jpeg_with_orientation,
    extract_raw_thumb_with_orientation,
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
const MAX_STANDARD_IMAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CONCURRENT_PREFETCH: usize = 2;

fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let meta = fs::metadata(path).with_context(|| format!("Failed to stat {}", path.display()))?;
    if meta.len() > max_bytes {
        anyhow::bail!(
            "Image file {} exceeds safety limit ({} MB).",
            path.display(),
            max_bytes / (1024 * 1024)
        );
    }
    fs::read(path).with_context(|| format!("Failed to read {}", path.display()))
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
        if let Some((_, evicted)) = self.map.push(key, value) {
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
        }
        self.total_bytes = self.total_bytes.saturating_add(added);

        while self.total_bytes > self.max_bytes && self.map.len() > 1 {
            if let Some((_, evicted)) = self.map.pop_lru() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
            } else {
                break;
            }
        }
    }

    fn remove(&mut self, key: &str) {
        if let Some(removed) = self.map.pop(key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes.len());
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
    pub strip_sem: Arc<Semaphore>,
    pub thumb_sem: Arc<Semaphore>,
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
        Self {
            strips: Mutex::new(ByteLru::new(STRIP_CACHE_CAPACITY, STRIP_MAX_BYTES)),
            thumbs: Mutex::new(ByteLru::new(GRID_CACHE_CAPACITY, GRID_MAX_BYTES)),
            previews: Mutex::new(ByteLru::new(PREVIEW_CACHE_CAPACITY, PREVIEW_MAX_BYTES)),
            preview_locks: (0..PREVIEW_LOCK_STRIPES).map(|_| Mutex::new(())).collect(),
            in_flight: Mutex::new(HashSet::new()),
            strip_sem: Arc::new(Semaphore::new(workers)),
            thumb_sem: Arc::new(Semaphore::new(workers)),
            prefetch_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_PREFETCH)),
        }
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

    pub fn evict(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        if let Ok(mut g) = self.strips.lock() {
            for p in paths {
                g.remove(p);
            }
        }
        if let Ok(mut g) = self.thumbs.lock() {
            for p in paths {
                g.remove(p);
            }
        }
        if let Ok(mut g) = self.previews.lock() {
            for p in paths {
                g.remove(p);
            }
        }
    }

    pub fn clear(&self) {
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
        if let Ok(mut cache) = self.strips.lock()
            && let Some(hit) = cache.get(path)
        {
            return Ok(hit);
        }

        let built = build_thumbnail(Path::new(path), true)?;
        if let Ok(mut cache) = self.strips.lock() {
            cache.put(path.to_string(), built.clone());
        }
        Ok(built)
    }

    pub fn get_thumb(&self, path: &str) -> Result<CachedImage> {
        if let Ok(mut cache) = self.thumbs.lock()
            && let Some(hit) = cache.get(path)
        {
            return Ok(hit);
        }

        // If full preview is already in RAM (e.g. just viewed in Loupe), reuse its bytes
        // directly instead of reading the file from disk again.
        let cached_preview = self.previews.lock().ok().and_then(|mut p| p.get(path));

        let built = if let Some(prev) = cached_preview {
            build_thumb_from_cached_preview(&prev)
                .or_else(|_| build_thumbnail(Path::new(path), false))?
        } else {
            build_thumbnail(Path::new(path), false)?
        };

        if let Ok(mut cache) = self.thumbs.lock() {
            cache.put(path.to_string(), built.clone());
        }
        Ok(built)
    }

    pub fn get_preview(&self, path: &str) -> Result<CachedImage> {
        if let Ok(mut cache) = self.previews.lock()
            && let Some(hit) = cache.get(path)
        {
            return Ok(hit);
        }

        // Deduplicate concurrent decodes of the same path (e.g. prefetch + immediate navigation)
        let _stripe = self.lock_preview_stripe(path);
        if let Ok(mut cache) = self.previews.lock()
            && let Some(hit) = cache.get(path)
        {
            return Ok(hit);
        }

        let built = build_preview(Path::new(path))?;
        if let Ok(mut cache) = self.previews.lock() {
            cache.put(path.to_string(), built.clone());
        }
        Ok(built)
    }

    pub fn prefetch_previews(self: &Arc<Self>, paths: Vec<String>) {
        for path in paths {
            let already_cached = self
                .previews
                .lock()
                .map(|c| c.contains(&path))
                .unwrap_or(false);
            if already_cached {
                continue;
            }
            {
                let Ok(mut flight) = self.in_flight.lock() else {
                    continue;
                };
                if !flight.insert(path.clone()) {
                    continue;
                }
            }

            let cache = Arc::clone(self);
            let sem = Arc::clone(&self.prefetch_sem);
            tauri::async_runtime::spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                let cache_inner = Arc::clone(&cache);
                let path_inner = path.clone();
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    let _ = cache_inner.get_preview(&path_inner);
                })
                .await;
                if let Ok(mut flight) = cache.in_flight.lock() {
                    flight.remove(&path);
                }
            });
        }
    }

    pub fn prefetch_immich_previews(
        self: &Arc<Self>,
        immich: Arc<crate::integration::immich::ImmichState>,
        asset_ids: Vec<String>,
    ) {
        for asset_id in asset_ids {
            let cache_key = format!("immich::{asset_id}");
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
            let immich_inner = Arc::clone(&immich);
            tauri::async_runtime::spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                let _ = immich_inner
                    .fetch_image_cached(&cache, ProtocolKind::Preview, &asset_id, "preview")
                    .await;
                if let Ok(mut flight) = cache.in_flight.lock() {
                    flight.remove(&cache_key);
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
    })
}

/// Ultra-fast 4-tap area downscaler for large scale-down ratios (> 2x, e.g. 6000x4000 -> 360x240).
/// Touches only 4 source pixels per destination pixel instead of all 24M+ pixels (~50x faster than
/// `FilterType::Triangle` on high-MP camera files while staying sharp and anti-aliased).
pub(crate) fn fast_downscale(img: image::DynamicImage, max_dim: u32) -> image::DynamicImage {
    let sw = img.width();
    let sh = img.height();
    let longest = sw.max(sh);
    if longest <= max_dim {
        return img;
    }
    if longest <= max_dim * 2 {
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

    let step_x = sw_u / dw_u;
    let step_y = sh_u / dh_u;
    let dx_tap = (step_x / 2).max(1);
    let dy_tap = (step_y / 2).max(1);

    for y in 0..dh_u {
        let sy0 = (y * sh_u) / dh_u;
        let sy1 = (sy0 + dy_tap).min(sh_u - 1);
        let row0 = sy0 * sw_u;
        let row1 = sy1 * sw_u;
        let dst_row = y * dw_u * 3;

        for x in 0..dw_u {
            let sx0 = (x * sw_u) / dw_u;
            let sx1 = (sx0 + dx_tap).min(sw_u - 1);

            let i00 = (row0 + sx0) * 3;
            let i01 = (row0 + sx1) * 3;
            let i10 = (row1 + sx0) * 3;
            let i11 = (row1 + sx1) * 3;

            let o = dst_row + x * 3;
            dst[o] = ((src[i00] as u16 + src[i01] as u16 + src[i10] as u16 + src[i11] as u16 + 2)
                >> 2) as u8;
            dst[o + 1] = ((src[i00 + 1] as u16
                + src[i01 + 1] as u16
                + src[i10 + 1] as u16
                + src[i11 + 1] as u16
                + 2)
                >> 2) as u8;
            dst[o + 2] = ((src[i00 + 2] as u16
                + src[i01 + 2] as u16
                + src[i10 + 2] as u16
                + src[i11 + 2] as u16
                + 2)
                >> 2) as u8;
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
    let orientation = read_exif_from_bytes(&prev.bytes).orientation;
    if prev.mime == "image/jpeg"
        && prev.bytes.len() <= ZERO_DECODE_GRID_MAX_BYTES
        && orientation == 1
    {
        return Ok(prev.clone());
    }
    let decoded = image::load_from_memory(&prev.bytes)?;
    let resized = fast_downscale(decoded, GRID_MAX_DIM);
    let oriented = apply_orientation(resized, orientation);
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
                })
            }
            "png" => {
                let bytes = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
                Ok(CachedImage {
                    bytes: Arc::new(bytes),
                    mime: "image/png",
                })
            }
            "webp" => {
                let bytes = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
                Ok(CachedImage {
                    bytes: Arc::new(bytes),
                    mime: "image/webp",
                })
            }
            _ => {
                let raw = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
                let orientation = read_exif_from_bytes(&raw).orientation;
                let img = image::load_from_memory(&raw)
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

            let embedded_orientation =
                crate::preview::exif::read_exif_from_bytes(&embedded).orientation;
            if raw_orientation != 1 && embedded_orientation == 1 {
                let decoded =
                    image::load_from_memory_with_format(&embedded, image::ImageFormat::Jpeg)
                        .with_context(|| {
                            format!("Failed to decode embedded JPEG from {}", path.display())
                        })?;
                let rotated = apply_orientation(decoded, raw_orientation);
                encode_cached_jpeg(&rotated, PREVIEW_JPEG_QUALITY)
            } else {
                Ok(CachedImage {
                    bytes: Arc::new(embedded),
                    mime: "image/jpeg",
                })
            }
        }
        None => anyhow::bail!("Unsupported file format: {}", path.display()),
    }
}

/// Fast thumbnail builder:
/// - `fast_strip = true` (Filmstrip): prioritizes sub-millisecond embedded EXIF/IFD thumbnails
///   (zero full-res decode!).
/// - `fast_strip = false` (Grid): uses embedded MPF/RAW previews (zero-decode fast path when compact)
///   and ultra-fast 4-tap area downscaling with single-read I/O.
fn build_thumbnail(path: &Path, fast_strip: bool) -> Result<CachedImage> {
    let max_dim = if fast_strip {
        STRIP_MAX_DIM
    } else {
        GRID_MAX_DIM
    };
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
                if exif_thumb.orientation == 1 {
                    return Ok(CachedImage {
                        bytes: Arc::new(exif_thumb.bytes),
                        mime: "image/jpeg",
                    });
                }
                if let Ok(decoded) =
                    image::load_from_memory_with_format(&exif_thumb.bytes, image::ImageFormat::Jpeg)
                {
                    let rotated = apply_orientation(decoded, exif_thumb.orientation);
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
                let eff_orient = if mpf.orientation != 1 {
                    mpf.orientation
                } else {
                    emb_orient
                };
                if mpf.bytes.len() <= ZERO_DECODE_GRID_MAX_BYTES
                    && (eff_orient == 1 || emb_orient == eff_orient)
                {
                    return Ok(CachedImage {
                        bytes: Arc::new(mpf.bytes),
                        mime: "image/jpeg",
                    });
                }
                if let Ok(decoded) =
                    image::load_from_memory_with_format(&mpf.bytes, image::ImageFormat::Jpeg)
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
                let orientation = read_exif_from_bytes(&raw).orientation;
                if !fast_strip && raw.len() <= ZERO_DECODE_GRID_MAX_BYTES && orientation == 1 {
                    return Ok(CachedImage {
                        bytes: Arc::new(raw),
                        mime: "image/jpeg",
                    });
                }
                let decoded = image::load_from_memory_with_format(&raw, image::ImageFormat::Jpeg)
                    .with_context(|| format!("Failed to decode {}", path.display()))?;
                let resized = fast_downscale(decoded, max_dim);
                let oriented = apply_orientation(resized, orientation);
                return encode_cached_jpeg(&oriented, THUMB_JPEG_QUALITY);
            }

            // Non-JPEG standard images (PNG, WebP, TIFF)
            let raw = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES)?;
            let orientation = read_exif_from_bytes(&raw).orientation;
            let decoded = image::load_from_memory(&raw)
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
            let eff_orient = if raw_orient != 1 {
                raw_orient
            } else {
                emb_orient
            };

            // Zero-decode fast path: serve compact embedded RAW previews directly to WebKit's SIMD decoder
            let zero_decode_limit = if fast_strip {
                180 * 1024
            } else {
                ZERO_DECODE_GRID_MAX_BYTES
            };
            if embedded.len() <= zero_decode_limit && (eff_orient == 1 || emb_orient == eff_orient)
            {
                return Ok(CachedImage {
                    bytes: Arc::new(embedded),
                    mime: "image/jpeg",
                });
            }

            let decoded = image::load_from_memory_with_format(&embedded, image::ImageFormat::Jpeg)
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
    if info.camera.is_none()
        && info.aperture.is_none()
        && matches!(file_kind(path), Some(MediaKind::Raw))
        && let Some(embedded) = extract_embedded_jpeg(path)
    {
        let emb_info = crate::preview::exif::read_exif_from_bytes(&embedded);
        if emb_info.camera.is_some() || emb_info.aperture.is_some() {
            info = emb_info;
        }
    }
    info
}

pub fn decode_protocol_request(uri: &str) -> Option<ProtocolRequest> {
    let (_, rest) = uri.split_once("://")?;
    let (_, path_and_query) = rest.split_once('/')?;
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
            return Some(ProtocolRequest::Local {
                kind,
                path: PathBuf::from(decoded.into_owned()),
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
    }
}
