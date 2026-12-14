//! Compact visual feature extraction (64×64 grayscale thumbnail, RGB 4×4×4 histogram,
//! mean luminance, and 8×6 Laplacian sharpness grid) with byte-bounded RAM LRU caching.

use image::{DynamicImage, GrayImage, RgbImage};
use lru::LruCache;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use crate::preview::cache::{
    MAX_STANDARD_IMAGE_BYTES, decode_image_bounded, fast_downscale, read_bounded_file,
};
use crate::preview::exif::{
    apply_orientation, read_exif_from_bytes, resolve_effective_orientation,
};
use crate::preview::raw_extract::extract_embedded_jpeg_with_orientation;
use crate::preview::{PreviewCache, ProtocolKind};
use crate::scanner::{MediaKind, classify_extension};

use super::fft64::{THUMB_DIM, THUMB_PIXELS};

const ANALYSIS_MAX_DIM: u32 = 720;
const MIN_SHARP_SOURCE_DIM: u32 = 480;
const FEATURE_CACHE_MAX_ITEMS: usize = 12_000;
const FEATURE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
pub const SERIES_CACHE_MAX_BYTES: usize = 96 * 1024 * 1024;
pub const ESTIMATED_FEATURE_BASE_BYTES: usize = 5_600; // ImageFeatures + 64x64 thumb + hist + sharp + Arc/LRU overhead

#[derive(Debug, Clone)]
pub struct SeriesCacheBudget {
    used: Arc<std::sync::atomic::AtomicUsize>,
    limit: usize,
}

impl Default for SeriesCacheBudget {
    fn default() -> Self {
        Self::new(SERIES_CACHE_MAX_BYTES)
    }
}

impl SeriesCacheBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            used: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            limit,
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.used.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn limit_bytes(&self) -> usize {
        self.limit
    }

    pub fn add(&self, bytes: usize) {
        self.used
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn sub(&self, bytes: usize) {
        let mut cur = self.used.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            let next = cur.saturating_sub(bytes);
            match self.used.compare_exchange_weak(
                cur,
                next,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn is_over_budget(&self) -> bool {
        self.used_bytes() > self.limit
    }
}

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
    // Uses exact box/area downscaling on high-MP originals to avoid aliasing artifacts.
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

    let thumb = area_downscale_gray_64(&gray);

    ImageFeatures {
        source,
        thumb,
        portrait,
        hist,
        mean_luma,
        sharp,
    }
}

/// Exact box/area downscaling from `gray` into a 64×64 grid, avoiding the aliasing artifacts
/// of direct multi-factor Triangle resampling on high-frequency textures (foliage, grass, brick).
fn area_downscale_gray_64(gray: &GrayImage) -> Box<[u8; THUMB_PIXELS]> {
    let w = gray.width() as usize;
    let h = gray.height() as usize;
    let raw = gray.as_raw();
    let mut out = Box::new([0u8; THUMB_PIXELS]);
    if w == 0 || h == 0 {
        return out;
    }

    for oy in 0..THUMB_DIM {
        let y0 = (oy * h) / THUMB_DIM;
        let y1 = (((oy + 1) * h) / THUMB_DIM).max(y0 + 1).min(h);
        for ox in 0..THUMB_DIM {
            let x0 = (ox * w) / THUMB_DIM;
            let x1 = (((ox + 1) * w) / THUMB_DIM).max(x0 + 1).min(w);
            let mut sum = 0u64;
            let mut cnt = 0u64;
            for y in y0..y1 {
                let row = y * w;
                for &v in &raw[row + x0..row + x1] {
                    sum += u64::from(v);
                    cnt += 1;
                }
            }
            out[oy * THUMB_DIM + ox] = (sum + cnt / 2).checked_div(cnt).unwrap_or(0).min(255) as u8;
        }
    }
    out
}

/// Brightness-robust 64-bin color descriptor:
/// - Bins `0..48` (weight 0.75): normalized opponent-color chromaticity `(R-G)/(R+G+B)` × `(2B-R-G)/(2(R+G+B))`
///   in an 8×6 grid — stable under small cloud/AE exposure changes.
/// - Bins `48..64` (weight 0.25): 16-bin soft-interpolated luminance histogram.
fn rgb_histogram(rgb: &RgbImage) -> [f32; 64] {
    let mut hist = [0f32; 64];
    let raw = rgb.as_raw();
    let pixels = raw.len() / 3;
    if pixels == 0 {
        return hist;
    }

    let mut chroma = [0f32; 48];
    let mut luma = [0f32; 16];
    let mut chroma_sum = 0.0f32;

    for px in raw.as_chunks::<3>().0 {
        let r = f32::from(px[0]);
        let g = f32::from(px[1]);
        let b = f32::from(px[2]);
        let s = r + g + b;

        // Soft-binned luminance into 16 bins (prevents hard quantization cliffs)
        let y = (0.299 * r + 0.587 * g + 0.114 * b) * (15.0 / 255.0);
        let y_lo = (y.floor() as usize).min(15);
        let y_hi = (y_lo + 1).min(15);
        let frac = y - (y_lo as f32);
        luma[y_lo] += 1.0 - frac;
        luma[y_hi] += frac;

        // Chromaticity is unreliable in near-black pixels (noise dominated)
        let denom = s.max(24.0);
        let o1 = ((r - g) / denom + 1.0) * 0.5; // [0, 1]
        let o2 = ((2.0 * b - r - g) / (2.0 * denom) + 1.0) * 0.5; // [0, 1]
        let b1 = ((o1 * 7.999).clamp(0.0, 7.0)) as usize;
        let b2 = ((o2 * 5.999).clamp(0.0, 5.0)) as usize;
        let w = (s / 48.0).clamp(0.15, 1.0);
        chroma[b2 * 8 + b1] += w;
        chroma_sum += w;
    }

    if chroma_sum > 0.0 {
        let inv_c = 0.75 / chroma_sum;
        for i in 0..48 {
            hist[i] = chroma[i] * inv_c;
        }
    }
    let inv_l = 0.25 / (pixels as f32);
    for i in 0..16 {
        hist[48 + i] = luma[i] * inv_l;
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
    let orientation = resolve_effective_orientation(override_orientation.unwrap_or(1), emb_orient);
    let decoded = decode_image_bounded(bytes, None).ok()?;
    let oriented = apply_orientation(decoded, orientation);
    Some(extract_features_from_image(oriented))
}

/// Computes `ImageFeatures` for a local file without polluting the full-res Loupe preview cache.
/// Reuses already-cached preview bytes in RAM whenever available while guaranteeing identical
/// source selection and orientation priority regardless of cache warmth (RS-055, RS-056).
pub fn compute_local_features(
    preview_cache: &PreviewCache,
    path_str: &str,
) -> Option<ImageFeatures> {
    let path = Path::new(path_str);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    match classify_extension(&ext)? {
        MediaKind::Raw => {
            // Reuse already-cached full preview in RAM ONLY when it stores unmodified original
            // embedded bytes (`is_original_bytes == true`), preventing lossy Q=88 re-encode drift
            // on rotated RAWs where `build_preview` had to bake orientation (RS-055, RS-056).
            if let Some(cached) = preview_cache.try_get_cached_local(ProtocolKind::Preview, path)
                && cached.is_original_bytes
                && let Some(feat) = features_from_encoded_bytes(&cached.bytes, None)
            {
                return Some(feat);
            }
            if let Some(extracted) = extract_embedded_jpeg_with_orientation(path) {
                return features_from_encoded_bytes(&extracted.bytes, Some(extracted.orientation));
            }
            // Fallback to cached thumb/strip if available
            if let Some(cached) = preview_cache
                .try_get_cached_local(ProtocolKind::Thumb, path)
                .or_else(|| preview_cache.try_get_cached_local(ProtocolKind::Strip, path))
            {
                return features_from_encoded_bytes(&cached.bytes, None);
            }
            None
        }
        MediaKind::Standard => {
            // Reuse already-cached full preview in RAM only when it stores unmodified original
            // file bytes (`is_original_bytes == true`), matching cold disk reads bit-for-bit.
            if let Some(cached) = preview_cache.try_get_cached_local(ProtocolKind::Preview, path)
                && cached.is_original_bytes
                && let Some(feat) = features_from_encoded_bytes(&cached.bytes, None)
            {
                return Some(feat);
            }
            let bytes = read_bounded_file(path, MAX_STANDARD_IMAGE_BYTES).ok()?;
            features_from_encoded_bytes(&bytes, None)
        }
    }
}

/// Cache key `(preview_path, size_bytes, modified_ms, companion_version)` where `companion_version`
/// records the paired RAW/JPG partner's `(size_bytes, modified_ms)` when present (RS-061).
pub type FeatureKey = (String, u64, i64, Option<(u64, i64)>);

pub fn estimated_feature_entry_bytes(key: &FeatureKey) -> usize {
    ESTIMATED_FEATURE_BASE_BYTES + key.0.len() + 64
}

pub struct FeatureCache {
    map: LruCache<FeatureKey, (Arc<ImageFeatures>, usize)>,
    max_items: usize,
    max_bytes: usize,
    current_bytes: usize,
    budget: SeriesCacheBudget,
}

impl Default for FeatureCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FeatureCache {
    fn drop(&mut self) {
        self.budget.sub(self.current_bytes);
        self.current_bytes = 0;
    }
}

impl FeatureCache {
    pub fn new() -> Self {
        Self::with_budget(SeriesCacheBudget::default())
    }

    pub fn with_budget(budget: SeriesCacheBudget) -> Self {
        let max_bytes = budget.limit_bytes().min(FEATURE_CACHE_MAX_BYTES);
        let cap = (max_bytes / ESTIMATED_FEATURE_BASE_BYTES).clamp(1, FEATURE_CACHE_MAX_ITEMS);
        Self {
            map: LruCache::new(NonZeroUsize::new(cap).unwrap()),
            max_items: cap,
            max_bytes,
            current_bytes: 0,
            budget,
        }
    }

    pub fn bytes_used(&self) -> usize {
        self.current_bytes
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn get(&mut self, key: &FeatureKey) -> Option<Arc<ImageFeatures>> {
        self.map.get(key).map(|(feat, _)| Arc::clone(feat))
    }

    fn evict_one_lru(&mut self) -> bool {
        if let Some((_, (_, evicted_bytes))) = self.map.pop_lru() {
            self.current_bytes = self.current_bytes.saturating_sub(evicted_bytes);
            self.budget.sub(evicted_bytes);
            true
        } else {
            false
        }
    }

    pub fn put(&mut self, key: FeatureKey, feat: Arc<ImageFeatures>) {
        let entry_bytes = estimated_feature_entry_bytes(&key);
        if let Some((_, old_bytes)) = self.map.pop(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(old_bytes);
            self.budget.sub(old_bytes);
        }
        while self.map.len() >= self.max_items
            || (self.current_bytes.saturating_add(entry_bytes) > self.max_bytes
                && !self.map.is_empty())
        {
            if !self.evict_one_lru() {
                break;
            }
        }
        if let Some((_, replaced_bytes)) = self.map.put(key, (feat, entry_bytes)) {
            self.current_bytes = self.current_bytes.saturating_sub(replaced_bytes);
            self.budget.sub(replaced_bytes);
        }
        self.current_bytes = self.current_bytes.saturating_add(entry_bytes);
        self.budget.add(entry_bytes);

        while (self.current_bytes > self.max_bytes || self.budget.is_over_budget())
            && !self.map.is_empty()
        {
            if !self.evict_one_lru() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::{ImageEncoder, Rgb};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn encode_rgb_jpeg(img: &RgbImage, quality: u8) -> Vec<u8> {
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

    fn insert_jpeg_comment(jpeg: &[u8], comment_len: usize) -> Vec<u8> {
        assert!(jpeg.len() > 2 && jpeg[0] == 0xFF && jpeg[1] == 0xD8);
        let seg_len = (2 + comment_len) as u16;
        let mut out = Vec::with_capacity(jpeg.len() + 2 + seg_len as usize);
        out.extend_from_slice(&jpeg[0..2]);
        out.extend_from_slice(&[0xFF, 0xFE]);
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.extend(std::iter::repeat_n(0u8, comment_len));
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn inject_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        assert!(jpeg.len() > 2 && jpeg[0] == 0xFF && jpeg[1] == 0xD8);
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let seg_len = (2 + 6 + tiff.len()) as u16;
        let mut out = Vec::with_capacity(jpeg.len() + 2 + seg_len as usize);
        out.extend_from_slice(&jpeg[0..2]);
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.extend_from_slice(b"Exif\0\0");
        out.extend_from_slice(&tiff);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn compute_local_features_is_identical_for_cold_and_warm_preview_cache() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_features_mpf_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let jpg_path = dir.join("DSC0002.JPG");

        // Primary image (640x480): bright checkerboard + gradient (triggers FeatureSource::Preview & sharpness)
        let primary_img = RgbImage::from_fn(640, 480, |x, y| {
            let v = if ((x / 16) + (y / 16)) % 2 == 0 {
                230
            } else {
                170
            };
            Rgb([v, v.saturating_sub(10), 150])
        });
        let primary_jpeg = encode_rgb_jpeg(&primary_img, 90);

        // Distinct dark secondary MPF image padded > 20 KB so `extract_jpeg_mpf_preview` selects it
        let secondary_img = RgbImage::from_pixel(320, 240, Rgb([10, 15, 30]));
        let secondary_jpeg = insert_jpeg_comment(&encode_rgb_jpeg(&secondary_img, 85), 22_000);

        // Assemble JPEG with APP2 `MPF\0` pointing to the secondary image after primary EOI
        let mpf_tiff_len = 70usize;
        let app2_seg_len = (2 + 4 + mpf_tiff_len) as u16;
        let tiff_base = 10usize;
        let primary_body = &primary_jpeg[2..];
        let secondary_abs_off = tiff_base + mpf_tiff_len + primary_body.len();
        let secondary_rel_off = (secondary_abs_off - tiff_base) as u32;

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&0xB001u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&2u32.to_le_bytes());
        tiff.extend_from_slice(&0xB002u16.to_le_bytes());
        tiff.extend_from_slice(&7u16.to_le_bytes());
        tiff.extend_from_slice(&32u32.to_le_bytes());
        tiff.extend_from_slice(&38u32.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&[0u8; 16]);
        tiff.extend_from_slice(&0x0001_0002u32.to_le_bytes());
        tiff.extend_from_slice(&(secondary_jpeg.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&secondary_rel_off.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), mpf_tiff_len);

        let mut mpf_jpg = vec![0xFF, 0xD8, 0xFF, 0xE2];
        mpf_jpg.extend_from_slice(&app2_seg_len.to_be_bytes());
        mpf_jpg.extend_from_slice(b"MPF\0");
        mpf_jpg.extend_from_slice(&tiff);
        mpf_jpg.extend_from_slice(primary_body);
        assert_eq!(mpf_jpg.len(), secondary_abs_off);
        mpf_jpg.extend_from_slice(&secondary_jpeg);
        fs::write(&jpg_path, &mpf_jpg).unwrap();

        assert!(
            crate::preview::jpeg_meta::extract_jpeg_mpf_preview(&jpg_path).is_some(),
            "test fixture must contain a valid extractable MPF secondary image"
        );

        let path_str = jpg_path.to_string_lossy().into_owned();
        let cache = PreviewCache::new();

        let cold = compute_local_features(&cache, &path_str).expect("cold features");
        assert_eq!(cold.source, FeatureSource::Preview);
        assert!(cold.sharp.is_some());
        assert!(
            cold.mean_luma > 140.0,
            "cold features must decode primary bright image, not dark MPF secondary (got {})",
            cold.mean_luma
        );

        let _ = cache.get_preview(&path_str).expect("warm preview");
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &jpg_path)
                .is_some()
        );

        let warm = compute_local_features(&cache, &path_str).expect("warm features");
        assert_eq!(cold.source, warm.source);
        assert_eq!(cold.portrait, warm.portrait);
        assert_eq!(cold.thumb, warm.thumb);
        assert_eq!(cold.hist, warm.hist);
        assert_eq!(cold.mean_luma, warm.mean_luma);
        assert_eq!(cold.sharp, warm.sharp);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_local_features_matches_raw_orientation_priority_between_cold_and_warm_cache() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_features_raw_orient_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let raw_path = dir.join("DSC0001.ARW");

        // 520x480 (>= 480 px so `sharp: Some(...)` is computed!) textured color landscape image
        // with a bright high-contrast top-left quadrant so both rotation direction AND lossy
        // re-encoding drift are rigorously tested (RS-055, RS-056).
        let img = RgbImage::from_fn(520, 480, |x, y| {
            if x < 160 && y < 140 {
                Rgb([
                    235,
                    (200 + ((x * 7 + y * 5) % 55)) as u8,
                    (180 + ((x ^ y) % 60)) as u8,
                ])
            } else {
                Rgb([
                    ((x * 13 + y * 3) % 70) as u8,
                    ((x * 5 + y * 11) % 60) as u8,
                    (((x * 9) ^ (y * 7)) % 80) as u8,
                ])
            }
        });
        // Pad comment > 2 KB so TIFF extractor accepts it, and tag embedded EXIF orientation = 8.
        let embedded =
            inject_exif_orientation(&insert_jpeg_comment(&encode_rgb_jpeg(&img, 95), 4096), 8);
        assert_eq!(read_exif_from_bytes(&embedded).orientation, 8);

        // Wrap embedded JPEG in a synthetic TIFF RAW with primary IFD0 orientation = 6.
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());

        let jpeg_off = 50u32;
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0x0201u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&jpeg_off.to_le_bytes());
        tiff.extend_from_slice(&0x0202u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&(embedded.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&embedded);
        fs::write(&raw_path, &tiff).unwrap();

        let extracted =
            extract_embedded_jpeg_with_orientation(&raw_path).expect("TIFF RAW preview extracted");
        assert_eq!(extracted.orientation, 6);

        let path_str = raw_path.to_string_lossy().into_owned();
        let cache = PreviewCache::new();

        let cold = compute_local_features(&cache, &path_str).expect("cold raw features");
        let cached_preview = cache.get_preview(&path_str).expect("warm raw preview");
        assert!(
            !cached_preview.is_original_bytes,
            "rotated RAW preview must be marked re-encoded so features avoid lossy drift"
        );
        assert!(
            cache
                .try_get_cached_local(ProtocolKind::Preview, &raw_path)
                .is_some()
        );
        let warm = compute_local_features(&cache, &path_str).expect("warm raw features");

        assert!(cold.portrait, "orientation 6 rotates 520x480 into portrait");
        assert!(
            cold.sharp.is_some(),
            "520x480 preview must compute sharpness"
        );
        assert_eq!(cold.source, warm.source);
        assert_eq!(cold.portrait, warm.portrait);
        assert_eq!(cold.thumb, warm.thumb);
        assert_eq!(cold.hist, warm.hist);
        assert_eq!(cold.mean_luma, warm.mean_luma);
        assert_eq!(cold.sharp, warm.sharp);
        // Orientation 6 (90 deg CW) places original top-left bright block in top-right (ox=56, oy=8),
        // whereas orientation 8 (270 deg CW) would place it in bottom-left (ox=8, oy=56).
        assert!(cold.thumb[8 * THUMB_DIM + 56] > 180);
        assert!(cold.thumb[56 * THUMB_DIM + 8] < 80);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn feature_cache_evicts_lru_under_shared_byte_budget() {
        let budget = SeriesCacheBudget::new(20_000);
        let dummy = Arc::new(ImageFeatures {
            source: FeatureSource::Thumbnail,
            thumb: Box::new([0u8; THUMB_PIXELS]),
            portrait: false,
            hist: [0.0; 64],
            mean_luma: 0.0,
            sharp: None,
        });

        {
            let mut cache = FeatureCache::with_budget(budget.clone());
            for i in 0..10usize {
                let key = (format!("/shoot/img_{i:02}.JPG"), 1000, i as i64, None);
                cache.put(key, Arc::clone(&dummy));
                assert!(
                    cache.bytes_used() <= budget.limit_bytes(),
                    "cache bytes {} exceeded budget {}",
                    cache.bytes_used(),
                    budget.limit_bytes()
                );
                assert_eq!(cache.bytes_used(), budget.used_bytes());
            }

            assert!(cache.len() < 10 && !cache.is_empty());
            let oldest = ("/shoot/img_00.JPG".to_string(), 1000, 0, None);
            let newest = ("/shoot/img_09.JPG".to_string(), 1000, 9, None);
            assert!(cache.get(&oldest).is_none(), "oldest LRU must be evicted");
            assert!(
                cache.get(&newest).is_some(),
                "newest entry must be retained"
            );
        }

        assert_eq!(
            budget.used_bytes(),
            0,
            "dropping FeatureCache must release tracked bytes"
        );
    }
}
