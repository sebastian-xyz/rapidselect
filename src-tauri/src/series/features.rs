//! Compact visual feature extraction (64×64 grayscale thumbnail, RGB 4×4×4 histogram,
//! mean luminance, and 8×6 Laplacian sharpness grid) with byte-bounded RAM LRU caching.

use image::imageops::FilterType;
use image::{DynamicImage, GrayImage, RgbImage};
use lru::LruCache;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use crate::preview::cache::fast_downscale;
use crate::preview::exif::{apply_orientation, read_exif_from_bytes};
use crate::preview::jpeg_meta::extract_jpeg_mpf_preview;
use crate::preview::raw_extract::extract_embedded_jpeg_with_orientation;
use crate::preview::{PreviewCache, ProtocolKind};
use crate::scanner::{MediaKind, classify_extension};

use super::fft64::{THUMB_DIM, THUMB_PIXELS};

const ANALYSIS_MAX_DIM: u32 = 720;
const MIN_SHARP_SOURCE_DIM: u32 = 480;
const FEATURE_CACHE_MAX_ITEMS: usize = 12_000;
const FEATURE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const ESTIMATED_FEATURE_BYTES: usize = 4_800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureSource {
    /// Preview ≥ 480 px (supports full sharpness map for Focus-Stack detection).
    Preview,
    /// Smaller thumbnail (< 480 px) — sufficient for similarity/HDR, `sharp = None`.
    Thumbnail,
}

#[derive(Debug, Clone)]
pub struct ImageFeatures {
    pub source: FeatureSource,
    pub thumb: Box<[u8; THUMB_PIXELS]>,
    pub portrait: bool,
    pub hist: [f32; 64],
    pub mean_luma: f32,
    pub sharp: Option<[f32; 48]>,
}

/// Computes all compact series features from an already-oriented `DynamicImage`.
pub fn extract_features_from_image(img: DynamicImage) -> ImageFeatures {
    let orig_longest = img.width().max(img.height());
    let source = if orig_longest >= MIN_SHARP_SOURCE_DIM {
        FeatureSource::Preview
    } else {
        FeatureSource::Thumbnail
    };

    // Scale down to ~720 px max so Laplacian sharpness is scale-consistent across cameras.
    // Uses 4-tap area downscaling on high-MP originals (~50x faster than full Triangle filter).
    let working = if orig_longest > ANALYSIS_MAX_DIM {
        fast_downscale(img, ANALYSIS_MAX_DIM)
    } else {
        img
    };

    let portrait = working.height() > working.width();
    let rgb = working.to_rgb8();
    let hist = rgb_histogram(&rgb);
    let gray = working.to_luma8();

    let mean_luma = if gray.is_empty() {
        0.0
    } else {
        let sum: u64 = gray.as_raw().iter().map(|&v| u64::from(v)).sum();
        (sum as f64 / gray.len() as f64) as f32
    };

    let sharp = if source == FeatureSource::Preview && gray.width() >= 16 && gray.height() >= 16 {
        Some(sharpness_grid(&gray))
    } else {
        None
    };

    let small = image::imageops::resize(
        &gray,
        THUMB_DIM as u32,
        THUMB_DIM as u32,
        FilterType::Triangle,
    );
    let raw = small.into_raw();
    let mut thumb = Box::new([0u8; THUMB_PIXELS]);
    let copy_len = raw.len().min(THUMB_PIXELS);
    thumb[..copy_len].copy_from_slice(&raw[..copy_len]);

    ImageFeatures {
        source,
        thumb,
        portrait,
        hist,
        mean_luma,
        sharp,
    }
}

fn rgb_histogram(rgb: &RgbImage) -> [f32; 64] {
    let mut hist = [0f32; 64];
    let raw = rgb.as_raw();
    let pixels = raw.len() / 3;
    if pixels == 0 {
        return hist;
    }
    for px in raw.as_chunks::<3>().0 {
        let idx =
            ((px[0] >> 6) as usize) * 16 + ((px[1] >> 6) as usize) * 4 + ((px[2] >> 6) as usize);
        hist[idx] += 1.0;
    }
    let inv = 1.0 / (pixels as f32);
    for v in &mut hist {
        *v *= inv;
    }
    hist
}

fn sharpness_grid(gray: &GrayImage) -> [f32; 48] {
    const GX: usize = 8;
    const GY: usize = 6;
    let w = gray.width() as usize;
    let h = gray.height() as usize;
    let raw = gray.as_raw();

    let mut sum = [0f64; 48];
    let mut sum2 = [0f64; 48];
    let mut count = [0u32; 48];

    for y in 1..h - 1 {
        let ty = (y * GY) / h;
        let row = y * w;
        let row_up = (y - 1) * w;
        let row_dn = (y + 1) * w;
        for x in 1..w - 1 {
            let center = f64::from(raw[row + x]);
            let lap = f64::from(raw[row + x - 1])
                + f64::from(raw[row + x + 1])
                + f64::from(raw[row_up + x])
                + f64::from(raw[row_dn + x])
                - 4.0 * center;
            let idx = ty * GX + ((x * GX) / w);
            sum[idx] += lap;
            sum2[idx] += lap * lap;
            count[idx] += 1;
        }
    }

    let mut out = [0f32; 48];
    for i in 0..48 {
        if count[i] > 0 {
            let n = f64::from(count[i]);
            let mean = sum[i] / n;
            let var = (sum2[i] / n - mean * mean).max(0.0);
            out[i] = var as f32;
        }
    }
    out
}

/// Decodes image bytes with EXIF orientation applied and extracts `ImageFeatures`.
pub fn features_from_encoded_bytes(
    bytes: &[u8],
    override_orientation: Option<u16>,
) -> Option<ImageFeatures> {
    let emb_orient = read_exif_from_bytes(bytes).orientation;
    let orientation = match override_orientation {
        Some(o) if o != 1 => o,
        _ => emb_orient,
    };
    let decoded = image::load_from_memory(bytes).ok()?;
    let oriented = apply_orientation(decoded, orientation);
    Some(extract_features_from_image(oriented))
}

/// Computes `ImageFeatures` for a local file without polluting the full-res Loupe preview cache.
/// Reuses already-cached preview/thumb bytes in RAM whenever available.
pub fn compute_local_features(
    preview_cache: &PreviewCache,
    path_str: &str,
) -> Option<ImageFeatures> {
    // 1. Reuse already-cached full preview in RAM (zero disk I/O!)
    if let Some(cached) = preview_cache.try_get_cached(ProtocolKind::Preview, path_str)
        && let Some(feat) = features_from_encoded_bytes(&cached.bytes, None)
    {
        return Some(feat);
    }

    let path = Path::new(path_str);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    match classify_extension(&ext)? {
        MediaKind::Raw => {
            if let Some(extracted) = extract_embedded_jpeg_with_orientation(path) {
                return features_from_encoded_bytes(&extracted.bytes, Some(extracted.orientation));
            }
            // Fallback to cached strip/thumb if available
            if let Some(cached) = preview_cache
                .try_get_cached(ProtocolKind::Thumb, path_str)
                .or_else(|| preview_cache.try_get_cached(ProtocolKind::Strip, path_str))
            {
                return features_from_encoded_bytes(&cached.bytes, None);
            }
            None
        }
        MediaKind::Standard => {
            // Fast path for camera JPEGs: MPF embedded preview (~100-400 KB, ~1080p) avoids 40 MP decode!
            if matches!(ext.as_str(), "jpg" | "jpeg")
                && let Some(mpf) = extract_jpeg_mpf_preview(path)
                && let Some(feat) = features_from_encoded_bytes(&mpf.bytes, Some(mpf.orientation))
            {
                return Some(feat);
            }
            let bytes = std::fs::read(path).ok()?;
            features_from_encoded_bytes(&bytes, None)
        }
    }
}

pub type FeatureKey = (String, u64, i64);

pub struct FeatureCache {
    map: LruCache<FeatureKey, Arc<ImageFeatures>>,
    max_items: usize,
}

impl Default for FeatureCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FeatureCache {
    pub fn new() -> Self {
        let cap = (FEATURE_CACHE_MAX_BYTES / ESTIMATED_FEATURE_BYTES).min(FEATURE_CACHE_MAX_ITEMS);
        Self {
            map: LruCache::new(NonZeroUsize::new(cap.max(64)).unwrap()),
            max_items: cap.max(64),
        }
    }

    pub fn get(&mut self, key: &FeatureKey) -> Option<Arc<ImageFeatures>> {
        self.map.get(key).cloned()
    }

    pub fn put(&mut self, key: FeatureKey, feat: Arc<ImageFeatures>) {
        if self.map.len() >= self.max_items {
            let _ = self.map.pop_lru();
        }
        self.map.put(key, feat);
    }
}
