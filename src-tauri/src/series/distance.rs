//! Pairwise visual (luma + local high-pass structure) + chromaticity distance with
//! bounded top-K 2D-FFT alignment, clipped-pixel-masked log-luminance matching for HDR
//! brackets, plus physical veto gates for orientation/zoom changes and concave time gap.

use std::collections::HashMap;
use std::sync::Arc;

use super::capture::CaptureInfo;
use super::config::{SeriesConfig, ShootingProfile};
use super::features::{FeatureSource, ImageFeatures};
use super::fft64::{C32, THUMB_DIM, THUMB_PIXELS, phase_shift_candidates, windowed_spectrum_64};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceKind {
    Measured,
    NotApplicable,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct PairEvidence {
    pub kind: EvidenceKind,
    pub visual: f32,
    pub color: f32,
    pub ignore_color: bool,
    /// Directed shift `(dx, dy)` in normalized frame units from `from` -> `to`.
    /// `None` when features are missing or overlap/match is unavailable (`Unknown`).
    pub shift: Option<(f32, f32)>,
    pub overlap_ratio: f32,
    pub valid_pixels: usize,
    pub match_quality: f32,
}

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
    pub companion_version: Option<(u64, i64)>,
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

fn to_luma_grid(thumb: &[u8; THUMB_PIXELS], log_space: bool) -> [f32; THUMB_PIXELS] {
    let mut out = [0f32; THUMB_PIXELS];
    if log_space {
        // Log-luminance converts multiplicative exposure scaling (2^ΔEV) into an additive constant,
        // which cancels out identically in zero-mean NCC and local high-pass filtering.
        for (dst, &src) in out.iter_mut().zip(thumb.iter()) {
            *dst = (f32::from(src) + 8.0).ln();
        }
    } else {
        for (dst, &src) in out.iter_mut().zip(thumb.iter()) {
            *dst = f32::from(src);
        }
    }
    out
}

fn to_equalized_grid(thumb: &[u8; THUMB_PIXELS]) -> [f32; THUMB_PIXELS] {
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
    let mut out = [0f32; THUMB_PIXELS];
    for (dst, &src) in out.iter_mut().zip(thumb.iter()) {
        *dst = cdf[usize::from(src)];
    }
    out
}

/// Local high-pass filter `I - box_blur_9x9(I)` (radius 4) computed via separable 1D passes.
///
/// Removes global low-frequency lighting gradients (such as "bright sky on top / dark ground
/// on bottom") so two unrelated outdoor landscapes no longer correlate falsely, while keeping
/// medium-scale object silhouettes (people, buildings, trees) intact across mild shake.
fn high_pass_9x9(src: &[f32; THUMB_PIXELS]) -> [f32; THUMB_PIXELS] {
    const R: isize = 4;
    let dim = THUMB_DIM as isize;

    let mut tmp = [0f32; THUMB_PIXELS];
    for y in 0..THUMB_DIM {
        let row = y * THUMB_DIM;
        for x in 0..THUMB_DIM {
            let x0 = (x as isize - R).max(0) as usize;
            let x1 = (x as isize + R).min(dim - 1) as usize;
            let mut sum = 0.0f32;
            for xx in x0..=x1 {
                sum += src[row + xx];
            }
            tmp[row + x] = sum / ((x1 - x0 + 1) as f32);
        }
    }

    let mut out = [0f32; THUMB_PIXELS];
    for y in 0..THUMB_DIM {
        let y0 = (y as isize - R).max(0) as usize;
        let y1 = (y as isize + R).min(dim - 1) as usize;
        let inv_h = 1.0 / ((y1 - y0 + 1) as f32);
        let row = y * THUMB_DIM;
        for x in 0..THUMB_DIM {
            let mut sum = 0.0f32;
            for yy in y0..=y1 {
                sum += tmp[yy * THUMB_DIM + x];
            }
            out[row + x] = src[row + x] - sum * inv_h;
        }
    }
    out
}

/// Normalized cross-correlation of `a(x - dx, y - dy)` and `b(x, y)` over their overlap region,
/// optionally masking out clipped dark/bright pixels (`<= 3` or `>= 252`) in either raw frame,
/// and optionally emphasizing the center region (useful for `Portrait` / wildlife bursts where
/// the subject stays centered while the background shifts due to parallax).
/// Returns `Some((ncc, valid_pixel_count))`, or `None` if too few valid pixels remain or signal
/// variance is negligible.
fn ncc_shifted_opt(
    a: &[f32; THUMB_PIXELS],
    b: &[f32; THUMB_PIXELS],
    raw_mask: Option<(&[u8; THUMB_PIXELS], &[u8; THUMB_PIXELS])>,
    dx: i32,
    dy: i32,
    min_pixels: usize,
    center_weighted: bool,
) -> Option<(f32, usize)> {
    let dim = THUMB_DIM as i32;
    let (mut sw, mut sa, mut sb, mut saa, mut sbb, mut sab, mut n) =
        (0f64, 0f64, 0f64, 0f64, 0f64, 0f64, 0usize);

    let y_start = dy.max(0);
    let y_end = (dim + dy).min(dim);
    let x_start = dx.max(0);
    let x_end = (dim + dx).min(dim);
    let half = (THUMB_DIM as f64 - 1.0) * 0.5;

    for y in y_start..y_end {
        let row_a = ((y - dy) as usize) * THUMB_DIM;
        let row_b = (y as usize) * THUMB_DIM;
        let ny = if center_weighted {
            (f64::from(y) - half) / half
        } else {
            0.0
        };
        let ny2 = ny * ny;
        for x in x_start..x_end {
            let ia = row_a + (x - dx) as usize;
            let ib = row_b + x as usize;
            if let Some((ra, rb)) = raw_mask {
                let pa = ra[ia];
                let pb = rb[ib];
                if pa <= 3 || pa >= 252 || pb <= 3 || pb >= 252 {
                    continue;
                }
            }
            let w = if center_weighted {
                let nx = (f64::from(x) - half) / half;
                // Smooth radial weight: 1.0 in center, ~0.25 at corners (downweights background parallax)
                (1.0 - 0.55 * (nx * nx + ny2)).clamp(0.20, 1.0)
            } else {
                1.0
            };
            let va = f64::from(a[ia]);
            let vb = f64::from(b[ib]);
            sw += w;
            sa += w * va;
            sb += w * vb;
            saa += w * va * va;
            sbb += w * vb * vb;
            sab += w * va * vb;
            n += 1;
        }
    }

    if n < min_pixels || sw <= 1e-6 {
        return None;
    }
    let mean_a = sa / sw;
    let mean_b = sb / sw;
    let cov = sab / sw - mean_a * mean_b;
    let var_a = (saa / sw - mean_a * mean_a).max(0.0);
    let var_b = (sbb / sw - mean_b * mean_b).max(0.0);
    let denom = (var_a * var_b).sqrt();
    if denom <= 1e-6 || !denom.is_finite() {
        return None;
    }
    Some((((cov / denom) as f32).clamp(-1.0, 1.0), n))
}

#[derive(Debug, Clone, Copy)]
pub struct VisualMatch {
    pub dist: f32,
    pub shift: (f32, f32),
    pub overlap_ratio: f32,
    pub valid_pixels: usize,
    pub match_quality: f32,
    pub measured: bool,
}

/// Evaluates combined luma + local-structure correlation at translation `(dx, dy)`.
/// Returns `Some((dist, valid_pixels))` in `[0, 1]` (lower = more similar), or `None`
/// if overlap is too small or variance is zero/near-zero.
#[allow(clippy::too_many_arguments)]
fn score_shift(
    luma_a: &[f32; THUMB_PIXELS],
    luma_b: &[f32; THUMB_PIXELS],
    hp_a: &[f32; THUMB_PIXELS],
    hp_b: &[f32; THUMB_PIXELS],
    raw_mask: Option<(&[u8; THUMB_PIXELS], &[u8; THUMB_PIXELS])>,
    dx: i32,
    dy: i32,
    center_weighted: bool,
) -> Option<(f32, usize)> {
    let min_px = if raw_mask.is_some() {
        // Extreme +4/-4 EV HDR frames can clip 90%+ of the image; ~3% unclipped overlap (~128 px)
        // is still plenty for accurate log-luminance alignment on the surviving shadow/highlight band.
        THUMB_PIXELS / 32
    } else {
        THUMB_PIXELS / 4
    };
    let (ncc_luma, valid_n) =
        ncc_shifted_opt(luma_a, luma_b, raw_mask, dx, dy, min_px, center_weighted)?;
    let ncc_hp =
        ncc_shifted_opt(hp_a, hp_b, raw_mask, dx, dy, min_px, center_weighted).map(|(v, _)| v);

    let d_luma = (1.0 - ncc_luma).clamp(0.0, 1.0);
    let dist = match ncc_hp {
        // Heavily clipped HDR pair (< 33% unclipped): lean on log-luma which has zero halo bleed
        // from adjacent clipped pixels.
        Some(hp) if raw_mask.is_some() && valid_n < THUMB_PIXELS / 3 => {
            0.80 * d_luma + 0.20 * (1.0 - hp).clamp(0.0, 1.0)
        }
        // Moderate HDR pair: balanced log-luma + structural high-pass.
        Some(hp) if raw_mask.is_some() => 0.50 * d_luma + 0.50 * (1.0 - hp).clamp(0.0, 1.0),
        // Normal pair: weight high-pass structure strongly (0.75) so global sky/ground gradients
        // cannot merge unrelated subjects.
        Some(hp) => 0.25 * d_luma + 0.75 * (1.0 - hp).clamp(0.0, 1.0),
        // Flat/minimalist scenes with near-zero local texture gracefully fall back to luma NCC
        None => d_luma,
    };
    Some((dist.clamp(0.0, 1.0), valid_n))
}

/// Fallback for zero-variance / uniform images where NCC is undefined (RS-060).
/// Returns `Some(VisualMatch)` when both frames are flat (or near-flat) over the `(0, 0)` overlap.
fn flat_overlap_fallback(
    luma_a: &[f32; THUMB_PIXELS],
    luma_b: &[f32; THUMB_PIXELS],
    exposure_shift: bool,
) -> Option<VisualMatch> {
    let luma_scale = if exposure_shift {
        f64::from((255.0f32 + 8.0).ln() - 8.0f32.ln())
    } else {
        255.0
    };
    let n = THUMB_PIXELS as f64;
    let mut sa = 0.0f64;
    let mut sb = 0.0f64;
    let mut saa = 0.0f64;
    let mut sbb = 0.0f64;
    let mut abs_diff_sum = 0.0f64;

    for (&va, &vb) in luma_a.iter().zip(luma_b.iter()) {
        let fa = f64::from(va);
        let fb = f64::from(vb);
        sa += fa;
        sb += fb;
        saa += fa * fa;
        sbb += fb * fb;
        abs_diff_sum += (fa - fb).abs();
    }

    let mean_a = sa / n;
    let mean_b = sb / n;
    let var_a_norm = ((saa / n - mean_a * mean_a).max(0.0)) / (luma_scale * luma_scale);
    let var_b_norm = ((sbb / n - mean_b * mean_b).max(0.0)) / (luma_scale * luma_scale);

    if var_a_norm <= 1e-4 && var_b_norm <= 1e-4 {
        let mae = (abs_diff_sum / (n * luma_scale)) as f32;
        let dist = if mae <= 0.02 {
            (mae * 10.0).clamp(0.0, 0.20)
        } else {
            (mae * 2.0).clamp(0.5, 1.0)
        };
        Some(VisualMatch {
            dist,
            shift: (0.0, 0.0),
            overlap_ratio: 1.0,
            valid_pixels: THUMB_PIXELS,
            match_quality: (1.0 - dist).clamp(0.0, 1.0),
            measured: true,
        })
    } else {
        None
    }
}

pub fn visual_distance(
    a: &[u8; THUMB_PIXELS],
    b: &[u8; THUMB_PIXELS],
    exposure_shift: bool,
    max_shift: f32,
    cached_spec_a: Option<&[C32; THUMB_PIXELS]>,
    cached_spec_b: Option<&[C32; THUMB_PIXELS]>,
) -> VisualMatch {
    visual_distance_weighted(
        a,
        b,
        exposure_shift,
        max_shift,
        cached_spec_a,
        cached_spec_b,
        false,
    )
}

pub fn visual_distance_weighted(
    a: &[u8; THUMB_PIXELS],
    b: &[u8; THUMB_PIXELS],
    exposure_shift: bool,
    max_shift: f32,
    cached_spec_a: Option<&[C32; THUMB_PIXELS]>,
    cached_spec_b: Option<&[C32; THUMB_PIXELS]>,
    center_weighted: bool,
) -> VisualMatch {
    let max_shift_px =
        ((max_shift * (THUMB_DIM as f32)).round() as i32).clamp(0, (THUMB_DIM / 2) as i32);

    let luma_a = to_luma_grid(a, exposure_shift);
    let luma_b = to_luma_grid(b, exposure_shift);
    let hp_a = high_pass_9x9(&luma_a);
    let hp_b = high_pass_9x9(&luma_b);

    let candidates = if !exposure_shift && let (Some(sa), Some(sb)) = (cached_spec_a, cached_spec_b)
    {
        phase_shift_candidates(sa, sb, max_shift_px, 3)
    } else {
        let sa = windowed_spectrum_64(&hp_a);
        let sb = windowed_spectrum_64(&hp_b);
        phase_shift_candidates(&sa, &sb, max_shift_px, 3)
    };

    let raw_mask = exposure_shift.then_some((a, b));

    let mut best_dist = 1.0f32;
    let mut best_shift = (0i32, 0i32);
    let mut best_valid_pixels = 0usize;
    let mut any_valid = false;

    for &(dx, dy) in &candidates {
        if let Some((d, valid_n)) = score_shift(
            &luma_a,
            &luma_b,
            &hp_a,
            &hp_b,
            raw_mask,
            dx,
            dy,
            center_weighted,
        ) {
            any_valid = true;
            if d < best_dist {
                best_dist = d;
                best_shift = (dx, dy);
                best_valid_pixels = valid_n;
            }
        }
    }

    if !any_valid && let Some(flat_match) = flat_overlap_fallback(&luma_a, &luma_b, exposure_shift)
    {
        return flat_match;
    }

    // Extreme exposure gap where clipped mask left < 3% valid pixels: fall back to histogram-equalized NCC
    if exposure_shift && !any_valid {
        let eq_a = to_equalized_grid(a);
        let eq_b = to_equalized_grid(b);
        let eq_hp_a = high_pass_9x9(&eq_a);
        let eq_hp_b = high_pass_9x9(&eq_b);
        let mut any_eq_valid = false;
        for &(dx, dy) in &candidates {
            if let Some((d, valid_n)) =
                score_shift(&eq_a, &eq_b, &eq_hp_a, &eq_hp_b, None, dx, dy, false)
            {
                any_eq_valid = true;
                if d < best_dist {
                    best_dist = d;
                    best_shift = (dx, dy);
                    best_valid_pixels = valid_n;
                }
            }
        }
        let (cx, cy) = best_shift;
        for oy in -2i32..=2 {
            let ny = cy + oy;
            if ny.abs() > max_shift_px {
                continue;
            }
            for ox in -2i32..=2 {
                if ox == 0 && oy == 0 {
                    continue;
                }
                let nx = cx + ox;
                if nx.abs() > max_shift_px {
                    continue;
                }
                if let Some((d, valid_n)) =
                    score_shift(&eq_a, &eq_b, &eq_hp_a, &eq_hp_b, None, nx, ny, false)
                {
                    any_eq_valid = true;
                    if d < best_dist {
                        best_dist = d;
                        best_shift = (nx, ny);
                        best_valid_pixels = valid_n;
                    }
                }
            }
        }
        return VisualMatch {
            dist: best_dist,
            shift: (
                best_shift.0 as f32 / THUMB_DIM as f32,
                best_shift.1 as f32 / THUMB_DIM as f32,
            ),
            overlap_ratio: best_valid_pixels as f32 / THUMB_PIXELS as f32,
            valid_pixels: best_valid_pixels,
            match_quality: if any_eq_valid {
                (1.0 - best_dist).clamp(0.0, 1.0)
            } else {
                0.0
            },
            measured: any_eq_valid,
        };
    }

    // Local refinement around the winning candidate (±2 px for exposure-shifted/HDR frames where
    // heavy clipping can perturb FFT peak location; ±1 px for normal frames).
    let (cx, cy) = best_shift;
    let refine_r = if exposure_shift { 2 } else { 1 };
    for oy in -refine_r..=refine_r {
        let ny = cy + oy;
        if ny.abs() > max_shift_px {
            continue;
        }
        for ox in -refine_r..=refine_r {
            if ox == 0 && oy == 0 {
                continue;
            }
            let nx = cx + ox;
            if nx.abs() > max_shift_px {
                continue;
            }
            if let Some((d, valid_n)) = score_shift(
                &luma_a,
                &luma_b,
                &hp_a,
                &hp_b,
                raw_mask,
                nx,
                ny,
                center_weighted,
            ) {
                any_valid = true;
                if d < best_dist {
                    best_dist = d;
                    best_shift = (nx, ny);
                    best_valid_pixels = valid_n;
                }
            }
        }
    }

    VisualMatch {
        dist: best_dist,
        shift: (
            best_shift.0 as f32 / THUMB_DIM as f32,
            best_shift.1 as f32 / THUMB_DIM as f32,
        ),
        overlap_ratio: best_valid_pixels as f32 / THUMB_PIXELS as f32,
        valid_pixels: best_valid_pixels,
        match_quality: if any_valid {
            (1.0 - best_dist).clamp(0.0, 1.0)
        } else {
            0.0
        },
        measured: any_valid,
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

/// Realistic estimated heap cost of one cached 64×64 complex FFT spectrum (~32.9 KiB).
pub const ESTIMATED_SPECTRUM_BYTES: usize = THUMB_PIXELS * std::mem::size_of::<C32>() + 128;
/// Realistic estimated heap cost of one cached pair entry across `pairs` and `evidences`.
pub const ESTIMATED_PAIR_ENTRY_BYTES: usize =
    std::mem::size_of::<PairContent>() + std::mem::size_of::<PairEvidence>() + 96;

#[derive(Default, Clone)]
pub struct DistCache {
    spectra: HashMap<usize, Box<[C32; THUMB_PIXELS]>>,
    pub pairs: HashMap<(usize, usize), PairContent>,
    evidences: HashMap<(usize, usize), PairEvidence>,
    spectra_bytes: usize,
    pairs_bytes: usize,
}

fn ensure_spectrum_in(
    spectra: &mut HashMap<usize, Box<[C32; THUMB_PIXELS]>>,
    idx: usize,
    thumb: &[u8; THUMB_PIXELS],
) {
    spectra.entry(idx).or_insert_with(|| {
        let luma = to_luma_grid(thumb, false);
        let hp = high_pass_9x9(&luma);
        windowed_spectrum_64(&hp)
    });
}

fn orient_evidence(mut ev: PairEvidence, from: usize, to: usize) -> PairEvidence {
    if from > to {
        ev.shift = ev.shift.map(|(dx, dy)| (-dx, -dy));
    }
    ev
}

/// Shared canonical `(lo <= hi)` computation for both cached (`pair`, `pair_directed`)
/// and uncached (`pair_uncached`) paths so `mixed_sources`, `exposure_shift`,
/// `center_weighted`, and `hist_dist` are identical everywhere.
fn compute_pair_content_and_evidence(
    items: &[SeriesItem],
    lo: usize,
    hi: usize,
    cfg: &SeriesConfig,
    spectra: Option<&mut HashMap<usize, Box<[C32; THUMB_PIXELS]>>>,
) -> (PairContent, PairEvidence) {
    let (a, b) = (&items[lo], &items[hi]);
    let (Some(fa), Some(fb)) = (a.feat.as_deref(), b.feat.as_deref()) else {
        let content = PairContent {
            visual: 1.0,
            color: 1.0,
            ignore_color: false,
            shift: (0.0, 0.0),
        };
        let evidence = PairEvidence {
            kind: EvidenceKind::Unknown,
            visual: 1.0,
            color: 1.0,
            ignore_color: false,
            shift: None,
            overlap_ratio: 0.0,
            valid_pixels: 0,
            match_quality: 0.0,
        };
        return (content, evidence);
    };

    let exposure_shift = a.cap.is_auto_bracket()
        || b.cap.is_auto_bracket()
        || a.cap
            .relative_ev_diff(&b.cap)
            .is_some_and(|d| d.abs() >= 0.3);
    let mixed_sources = fa.source != fb.source
        && (fa.source == FeatureSource::Thumbnail || fb.source == FeatureSource::Thumbnail);
    let use_exposure_mode = exposure_shift || mixed_sources;

    let center_weighted = !use_exposure_mode && cfg.profile == ShootingProfile::Portrait;
    let vis = if use_exposure_mode {
        visual_distance_weighted(&fa.thumb, &fb.thumb, true, cfg.max_shift, None, None, false)
    } else if let Some(spec_map) = spectra {
        ensure_spectrum_in(spec_map, lo, &fa.thumb);
        ensure_spectrum_in(spec_map, hi, &fb.thumb);
        let sa = spec_map.get(&lo).map(|b| &**b);
        let sb = spec_map.get(&hi).map(|b| &**b);
        visual_distance_weighted(
            &fa.thumb,
            &fb.thumb,
            false,
            cfg.max_shift,
            sa,
            sb,
            center_weighted,
        )
    } else {
        visual_distance_weighted(
            &fa.thumb,
            &fb.thumb,
            false,
            cfg.max_shift,
            None,
            None,
            center_weighted,
        )
    };

    let color = hist_dist(&fa.hist, &fb.hist);
    let content = PairContent {
        visual: vis.dist,
        color,
        ignore_color: use_exposure_mode,
        shift: vis.shift,
    };
    let evidence = PairEvidence {
        kind: if vis.measured {
            EvidenceKind::Measured
        } else {
            EvidenceKind::Unknown
        },
        visual: vis.dist,
        color,
        ignore_color: use_exposure_mode,
        shift: vis.measured.then_some(vis.shift),
        overlap_ratio: vis.overlap_ratio,
        valid_pixels: vis.valid_pixels,
        match_quality: vis.match_quality,
    };
    (content, evidence)
}

impl DistCache {
    fn sync_byte_counts(&mut self) {
        self.spectra_bytes = self.spectra.len().saturating_mul(ESTIMATED_SPECTRUM_BYTES);
        self.pairs_bytes = self
            .pairs
            .len()
            .max(self.evidences.len())
            .saturating_mul(ESTIMATED_PAIR_ENTRY_BYTES);
    }

    pub fn estimated_bytes(&self) -> usize {
        self.spectra_bytes.saturating_add(self.pairs_bytes)
    }

    pub fn spectra_len(&self) -> usize {
        self.spectra.len()
    }

    pub fn pairs_len(&self) -> usize {
        self.pairs.len()
    }

    pub fn clear_pairs(&mut self) {
        self.pairs.clear();
        self.evidences.clear();
        self.pairs_bytes = 0;
    }

    /// Deterministically trims cached FFT spectra first, then pair/evidence entries,
    /// until `estimated_bytes() <= max_bytes`.
    pub fn enforce_byte_limit(&mut self, max_bytes: usize) {
        self.sync_byte_counts();
        if self.estimated_bytes() <= max_bytes {
            return;
        }

        if !self.spectra.is_empty() {
            let mut spec_keys: Vec<usize> = self.spectra.keys().copied().collect();
            spec_keys.sort_unstable();
            for k in spec_keys {
                if self.estimated_bytes() <= max_bytes {
                    return;
                }
                if self.spectra.remove(&k).is_some() {
                    self.spectra_bytes =
                        self.spectra_bytes.saturating_sub(ESTIMATED_SPECTRUM_BYTES);
                }
            }
        }

        if self.estimated_bytes() > max_bytes
            && (!self.pairs.is_empty() || !self.evidences.is_empty())
        {
            let mut pair_keys: Vec<(usize, usize)> = self.pairs.keys().copied().collect();
            pair_keys.extend(
                self.evidences
                    .keys()
                    .copied()
                    .filter(|k| !self.pairs.contains_key(k)),
            );
            pair_keys.sort_unstable();
            for k in pair_keys {
                if self.estimated_bytes() <= max_bytes {
                    return;
                }
                self.pairs.remove(&k);
                self.evidences.remove(&k);
                self.sync_byte_counts();
            }
        }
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

        let (content, evidence) =
            compute_pair_content_and_evidence(items, key.0, key.1, cfg, Some(&mut self.spectra));
        self.pairs.insert(key, content);
        self.evidences.insert(key, evidence);
        self.sync_byte_counts();
        content
    }

    /// Returns cached directed `PairEvidence` from `from` -> `to` without mutating the cache.
    pub fn get_pair_directed(&self, from: usize, to: usize) -> Option<PairEvidence> {
        let key = (from.min(to), from.max(to));
        self.evidences
            .get(&key)
            .copied()
            .map(|ev| orient_evidence(ev, from, to))
    }

    /// Computes or retrieves cached directed `PairEvidence` from `from` -> `to`.
    /// Caches canonically at `(from.min(to), from.max(to))` and inverts `shift` once if `from > to`.
    pub fn pair_directed(
        &mut self,
        items: &[SeriesItem],
        from: usize,
        to: usize,
        cfg: &SeriesConfig,
    ) -> PairEvidence {
        let key = (from.min(to), from.max(to));
        if let Some(&cached) = self.evidences.get(&key) {
            return orient_evidence(cached, from, to);
        }

        let (content, evidence) =
            compute_pair_content_and_evidence(items, key.0, key.1, cfg, Some(&mut self.spectra));
        self.pairs.insert(key, content);
        self.evidences.insert(key, evidence);
        self.sync_byte_counts();
        orient_evidence(evidence, from, to)
    }

    /// Uncached directed `PairEvidence` from `from` -> `to`, guaranteed identical to `pair_directed`.
    pub fn pair_uncached(
        items: &[SeriesItem],
        from: usize,
        to: usize,
        cfg: &SeriesConfig,
    ) -> PairEvidence {
        let key = (from.min(to), from.max(to));
        let (_, evidence) = compute_pair_content_and_evidence(items, key.0, key.1, cfg, None);
        orient_evidence(evidence, from, to)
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

/// Gently concave time penalty in `[0, 1]` so moderate pauses (e.g. 5-10s re-composing)
/// don't artificially split visually identical shots while still preferring rapid bursts.
pub fn time_term(a: &CaptureInfo, b: &CaptureInfo, cfg: &SeriesConfig) -> f32 {
    let norm = (gap_s(a, b).max(0.0) / cfg.max_gap_s.max(0.1)).clamp(0.0, 1.0);
    norm.powf(0.75)
}

/// Returns `true` if two items cannot physically belong to the same continuous series
/// (orientation flip between landscape & portrait, or a large >25% zoom jump).
pub fn hard_settings_veto(a: &SeriesItem, b: &SeriesItem) -> bool {
    if let (Some(fa), Some(fb)) = (a.feat.as_deref(), b.feat.as_deref())
        && fa.portrait != fb.portrait
    {
        return true;
    }
    if let (Some(x), Some(y)) = (a.cap.focal_mm, b.cap.focal_mm)
        && x > 0.0
        && y > 0.0
        && ((x - y).abs() / x.max(y)) > 0.25
    {
        return true;
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;

    fn make_cap(t_ms: i64) -> CaptureInfo {
        CaptureInfo {
            t_ms,
            body_hash: 1,
            exposure_s: Some(0.01),
            f_number: Some(4.0),
            iso: Some(100.0),
            focal_mm: Some(50.0),
            exposure_mode: None,
            exposure_bias_ev: None,
        }
    }

    fn make_textured_thumb(shift_x: i32, shift_y: i32) -> Box<[u8; THUMB_PIXELS]> {
        let mut out = Box::new([0u8; THUMB_PIXELS]);
        for y in 0..THUMB_DIM {
            for x in 0..THUMB_DIM {
                let sx = (x as i32 - shift_x).clamp(0, THUMB_DIM as i32 - 1) as f32;
                let sy = (y as i32 - shift_y).clamp(0, THUMB_DIM as i32 - 1) as f32;
                let dx = sx - 32.0;
                let dy = sy - 32.0;
                let blob = (-(dx * dx + dy * dy) / 70.0).exp() * 200.0;
                let edge = if sx > 24.0 && sx < 40.0 && sy > 20.0 && sy < 44.0 {
                    40.0
                } else {
                    0.0
                };
                out[y * THUMB_DIM + x] = (blob + edge + 10.0).clamp(0.0, 255.0) as u8;
            }
        }
        out
    }

    fn make_item(name: &str, feat: Option<ImageFeatures>) -> SeriesItem {
        SeriesItem {
            shot_id: name.to_string(),
            primary_path: format!("/tmp/{name}.jpg"),
            preview_path: format!("/tmp/{name}.jpg"),
            stem: name.to_string(),
            cap: make_cap(1000),
            feat: feat.map(Arc::new),
            size_bytes: 1000,
            modified_ms: 1000,
            companion_version: None,
            confirmed_tags: Vec::new(),
        }
    }

    #[test]
    fn rs060_identical_solid_frames_match_and_different_solid_frames_separate() {
        let gray_a = [128u8; THUMB_PIXELS];
        let gray_b = [128u8; THUMB_PIXELS];
        let same = visual_distance(&gray_a, &gray_b, false, 0.25, None, None);
        assert!(
            same.dist < 0.05,
            "identical solid frames should match closely, got dist={}",
            same.dist
        );
        assert!(same.measured);
        assert_eq!(same.shift, (0.0, 0.0));

        let black = [0u8; THUMB_PIXELS];
        let white = [255u8; THUMB_PIXELS];
        let diff = visual_distance(&black, &white, false, 0.25, None, None);
        assert!(
            diff.dist >= 0.8,
            "black vs white solid frames should separate, got dist={}",
            diff.dist
        );
        assert!(diff.measured);
    }

    #[test]
    fn rs087_pair_directed_and_uncached_match_and_invert_shift_once() {
        let mut hist = [0.0f32; 64];
        hist[0] = 1.0;

        let feat_a = ImageFeatures {
            source: FeatureSource::Preview,
            thumb: make_textured_thumb(0, 0),
            portrait: false,
            hist,
            mean_luma: 100.0,
            sharp: None,
        };
        let feat_b = ImageFeatures {
            source: FeatureSource::Thumbnail, // also exercises mixed_sources consistency
            thumb: make_textured_thumb(5, -3),
            portrait: false,
            hist,
            mean_luma: 100.0,
            sharp: None,
        };

        let items = vec![
            make_item("a", Some(feat_a)),
            make_item("b", Some(feat_b)),
            make_item("missing", None),
        ];
        let cfg = SeriesConfig::default();
        let mut cache = DistCache::default();

        let dir_ab = cache.pair_directed(&items, 0, 1, &cfg);
        let unc_ab = DistCache::pair_uncached(&items, 0, 1, &cfg);
        assert_eq!(dir_ab.kind, EvidenceKind::Measured);
        assert_eq!(dir_ab.shift, unc_ab.shift);
        assert!((dir_ab.visual - unc_ab.visual).abs() < 1e-6);
        assert!((dir_ab.color - unc_ab.color).abs() < 1e-6);
        assert_eq!(dir_ab.ignore_color, unc_ab.ignore_color);

        let (dx, dy) = dir_ab.shift.expect("measured shift");
        assert!(dx.abs() > 0.01 || dy.abs() > 0.01);

        let dir_ba = cache.pair_directed(&items, 1, 0, &cfg);
        let unc_ba = DistCache::pair_uncached(&items, 1, 0, &cfg);
        assert_eq!(dir_ba.shift, Some((-dx, -dy)));
        assert_eq!(unc_ba.shift, Some((-dx, -dy)));
        assert!((dir_ba.visual - unc_ba.visual).abs() < 1e-6);
        assert!((dir_ba.color - unc_ba.color).abs() < 1e-6);
        assert_eq!(dir_ba.ignore_color, unc_ba.ignore_color);

        // Missing features must yield Unknown and shift == None, never (0.0, 0.0)
        let missing_dir = cache.pair_directed(&items, 0, 2, &cfg);
        let missing_unc = DistCache::pair_uncached(&items, 2, 0, &cfg);
        assert_eq!(missing_dir.kind, EvidenceKind::Unknown);
        assert_eq!(missing_dir.shift, None);
        assert_eq!(missing_unc.kind, EvidenceKind::Unknown);
        assert_eq!(missing_unc.shift, None);
    }

    #[test]
    fn rs092_dist_cache_enforce_byte_limit_trims_deterministically() {
        let mut hist = [0.0f32; 64];
        hist[0] = 1.0;
        let items: Vec<SeriesItem> = (0..6)
            .map(|k| {
                make_item(
                    &format!("f{k}"),
                    Some(ImageFeatures {
                        source: FeatureSource::Preview,
                        thumb: make_textured_thumb(k, 0),
                        portrait: false,
                        hist,
                        mean_luma: 100.0,
                        sharp: None,
                    }),
                )
            })
            .collect();
        let cfg = SeriesConfig::default();
        let mut cache_a = DistCache::default();
        let mut cache_b = DistCache::default();
        for i in 0..5 {
            cache_a.pair_directed(&items, i, i + 1, &cfg);
            cache_b.pair_directed(&items, i, i + 1, &cfg);
        }
        assert!(cache_a.estimated_bytes() > 6 * ESTIMATED_SPECTRUM_BYTES / 2);

        let limit = 2 * ESTIMATED_SPECTRUM_BYTES;
        cache_a.enforce_byte_limit(limit);
        cache_b.enforce_byte_limit(limit);
        assert!(cache_a.estimated_bytes() <= limit);
        assert_eq!(cache_a.spectra_len(), cache_b.spectra_len());
        assert_eq!(cache_a.pairs_len(), cache_b.pairs_len());
        let mut keys_a: Vec<_> = cache_a.spectra.keys().copied().collect();
        let mut keys_b: Vec<_> = cache_b.spectra.keys().copied().collect();
        keys_a.sort_unstable();
        keys_b.sort_unstable();
        assert_eq!(keys_a, keys_b);

        cache_a.clear_pairs();
        assert_eq!(cache_a.pairs_len(), 0);
        assert_eq!(cache_a.pairs_bytes, 0);
        cache_a.enforce_byte_limit(0);
        assert_eq!(cache_a.estimated_bytes(), 0);
    }
}
