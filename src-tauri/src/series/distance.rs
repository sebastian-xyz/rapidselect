//! Pairwise visual + color distance (with cached 2D-FFT spectra and histogram equalization
//! for exposure brackets) plus boundary terms for time gap and camera settings.

use std::collections::HashMap;
use std::sync::Arc;

use super::capture::CaptureInfo;
use super::config::SeriesConfig;
use super::features::{FeatureSource, ImageFeatures};
use super::fft64::{C32, THUMB_DIM, THUMB_PIXELS, phase_shift_from_spectra, windowed_spectrum_64};

/// Minimal view of a series item needed by distance & clustering routines.
#[derive(Debug, Clone)]
pub struct SeriesItem {
    pub shot_id: String,
    pub primary_path: String,
    pub preview_path: String,
    pub stem: String,
    pub cap: CaptureInfo,
    pub feat: Option<Arc<ImageFeatures>>,
    pub size_bytes: u64,
    pub modified_ms: i64,
    pub confirmed_tags: Vec<String>,
}

/// Hellinger distance in `[0, 1]` between two normalized 64-bin histograms.
pub fn hist_dist(a: &[f32; 64], b: &[f32; 64]) -> f32 {
    let bc: f32 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| (x.max(0.0) * y.max(0.0)).sqrt())
        .sum();
    (1.0 - bc).clamp(0.0, 1.0).sqrt()
}

fn to_f32_grid(thumb: &[u8; THUMB_PIXELS], equalize: bool) -> [f32; THUMB_PIXELS] {
    let mut out = [0f32; THUMB_PIXELS];
    if !equalize {
        for (dst, &src) in out.iter_mut().zip(thumb.iter()) {
            *dst = f32::from(src);
        }
        return out;
    }
    let mut hist = [0u32; 256];
    for &v in thumb.iter() {
        hist[usize::from(v)] += 1;
    }
    let mut cdf = [0f32; 256];
    let mut acc = 0u32;
    let inv = 255.0 / (THUMB_PIXELS as f32);
    for (i, &c) in hist.iter().enumerate() {
        acc += c;
        cdf[i] = (acc as f32) * inv;
    }
    for (dst, &src) in out.iter_mut().zip(thumb.iter()) {
        *dst = cdf[usize::from(src)];
    }
    out
}

/// Normalized cross-correlation of `a(x - dx, y - dy)` and `b(x, y)` over their overlap region.
fn ncc_shifted(a: &[f32; THUMB_PIXELS], b: &[f32; THUMB_PIXELS], dx: i32, dy: i32) -> f32 {
    let dim = THUMB_DIM as i32;
    let (mut sa, mut sb, mut saa, mut sbb, mut sab, mut n) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);

    let y_start = dy.max(0);
    let y_end = (dim + dy).min(dim);
    let x_start = dx.max(0);
    let x_end = (dim + dx).min(dim);

    for y in y_start..y_end {
        let row_a = ((y - dy) as usize) * THUMB_DIM;
        let row_b = (y as usize) * THUMB_DIM;
        for x in x_start..x_end {
            let va = f64::from(a[row_a + (x - dx) as usize]);
            let vb = f64::from(b[row_b + x as usize]);
            sa += va;
            sb += vb;
            saa += va * va;
            sbb += vb * vb;
            sab += va * vb;
            n += 1.0;
        }
    }

    if n < (THUMB_PIXELS / 4) as f64 {
        return 0.0;
    }
    let mean_a = sa / n;
    let mean_b = sb / n;
    let cov = sab / n - mean_a * mean_b;
    let var_a = (saa / n - mean_a * mean_a).max(0.0);
    let var_b = (sbb / n - mean_b * mean_b).max(0.0);
    let denom = (var_a * var_b).sqrt();
    if denom <= 1e-9 || !denom.is_finite() {
        0.0
    } else {
        ((cov / denom) as f32).clamp(-1.0, 1.0)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VisualMatch {
    pub dist: f32,
    pub shift: (f32, f32),
}

pub fn visual_distance(
    a: &[u8; THUMB_PIXELS],
    b: &[u8; THUMB_PIXELS],
    equalize: bool,
    max_shift: f32,
    cached_spec_a: Option<&[C32; THUMB_PIXELS]>,
    cached_spec_b: Option<&[C32; THUMB_PIXELS]>,
) -> VisualMatch {
    let fa_grid = to_f32_grid(a, equalize);
    let fb_grid = to_f32_grid(b, equalize);

    let (dx, dy) = if !equalize && let (Some(sa), Some(sb)) = (cached_spec_a, cached_spec_b) {
        phase_shift_from_spectra(sa, sb)
    } else {
        let sa = windowed_spectrum_64(&fa_grid);
        let sb = windowed_spectrum_64(&fb_grid);
        phase_shift_from_spectra(&sa, &sb)
    };

    let shift = (dx as f32 / THUMB_DIM as f32, dy as f32 / THUMB_DIM as f32);
    if shift.0.abs().max(shift.1.abs()) > max_shift {
        return VisualMatch { dist: 1.0, shift };
    }
    let ncc = ncc_shifted(&fa_grid, &fb_grid, dx, dy);
    VisualMatch {
        dist: (1.0 - ncc).clamp(0.0, 1.0),
        shift,
    }
}

/// Weight-independent pairwise similarity components (reused when weights or `patience` change).
#[derive(Debug, Clone, Copy)]
pub struct PairContent {
    pub visual: f32,
    pub color: f32,
    pub ignore_color: bool,
    pub shift: (f32, f32),
}

#[derive(Default)]
pub struct DistCache {
    spectra: HashMap<usize, Box<[C32; THUMB_PIXELS]>>,
    pub pairs: HashMap<(usize, usize), PairContent>,
}

impl DistCache {
    pub fn clear_pairs(&mut self) {
        self.pairs.clear();
    }

    fn ensure_spectrum(&mut self, idx: usize, thumb: &[u8; THUMB_PIXELS]) {
        self.spectra.entry(idx).or_insert_with(|| {
            let grid = to_f32_grid(thumb, false);
            windowed_spectrum_64(&grid)
        });
    }

    pub fn pair(
        &mut self,
        items: &[SeriesItem],
        i: usize,
        j: usize,
        cfg: &SeriesConfig,
    ) -> PairContent {
        let key = (i.min(j), i.max(j));
        if let Some(&cached) = self.pairs.get(&key) {
            return cached;
        }

        let (a, b) = (&items[key.0], &items[key.1]);
        let (Some(fa), Some(fb)) = (a.feat.as_deref(), b.feat.as_deref()) else {
            let fallback = PairContent {
                visual: 1.0,
                color: 1.0,
                ignore_color: false,
                shift: (0.0, 0.0),
            };
            self.pairs.insert(key, fallback);
            return fallback;
        };

        let exposure_shift = a
            .cap
            .relative_ev_diff(&b.cap)
            .is_some_and(|d| d.abs() >= 0.3);
        let mixed_sources = fa.source != fb.source
            && (fa.source == FeatureSource::Thumbnail || fb.source == FeatureSource::Thumbnail);
        let equalize = exposure_shift || mixed_sources;

        let vis = if equalize {
            visual_distance(&fa.thumb, &fb.thumb, true, cfg.max_shift, None, None)
        } else {
            self.ensure_spectrum(key.0, &fa.thumb);
            self.ensure_spectrum(key.1, &fb.thumb);
            let sa = self.spectra.get(&key.0).map(|b| &**b);
            let sb = self.spectra.get(&key.1).map(|b| &**b);
            visual_distance(&fa.thumb, &fb.thumb, false, cfg.max_shift, sa, sb)
        };

        let p = PairContent {
            visual: vis.dist,
            color: hist_dist(&fa.hist, &fb.hist),
            ignore_color: equalize,
            shift: vis.shift,
        };
        self.pairs.insert(key, p);
        p
    }

    /// Combined content distance in `[0, 1]`. Ignores color when exposure differs (HDR)
    /// or when comparing mixed preview sources.
    pub fn content(&mut self, items: &[SeriesItem], i: usize, j: usize, cfg: &SeriesConfig) -> f32 {
        let p = self.pair(items, i, j, cfg);
        let w = &cfg.weights;
        if p.ignore_color {
            return p.visual;
        }
        let denom = w.visual + w.color;
        if denom <= f32::EPSILON {
            p.visual
        } else {
            ((w.visual * p.visual + w.color * p.color) / denom).clamp(0.0, 1.0)
        }
    }
}

/// Gap in seconds from end of `a`'s exposure to start of `b`.
pub fn gap_s(a: &CaptureInfo, b: &CaptureInfo) -> f32 {
    let dt = (b.t_ms - a.t_ms) as f32 / 1000.0;
    dt - a.exposure_s.unwrap_or(0.0)
}

pub fn time_term(a: &CaptureInfo, b: &CaptureInfo, cfg: &SeriesConfig) -> f32 {
    (gap_s(a, b).max(0.0) / cfg.max_gap_s.max(0.1)).clamp(0.0, 1.0)
}

pub fn settings_term(a: &SeriesItem, b: &SeriesItem) -> f32 {
    if let (Some(fa), Some(fb)) = (a.feat.as_deref(), b.feat.as_deref())
        && fa.portrait != fb.portrait
    {
        return 1.0;
    }
    match (a.cap.focal_mm, b.cap.focal_mm) {
        (Some(x), Some(y)) if x > 0.0 && y > 0.0 => {
            ((x - y).abs() / x.max(y) * 5.0).clamp(0.0, 1.0)
        }
        _ => 0.0,
    }
}
