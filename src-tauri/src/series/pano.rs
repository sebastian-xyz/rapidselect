//! Pure-Rust panorama candidate graph builder using wraparound-free coarse-to-fine
//! overlap NCC with Peak-to-Sidelobe Ratio (PSR) validation, seeded by FFT phase correlation
//! for medium shifts. Runs before hierarchical cut so wide panorama sweeps (up to 65% shift
//! per step, zero end-to-end overlap) are never dropped by clustering `max_shift`.

use std::collections::HashMap;
use std::ops::Range;

use super::config::SeriesConfig;
use super::distance::{SeriesItem, gap_s};
use super::fft64::{
    C32, THUMB_DIM, THUMB_PIXELS, phase_shift_candidates_with_psr, windowed_spectrum_64,
};

pub const PANO_MAX_SHIFT: f32 = 0.65;
pub const PANO_MIN_OVERLAP_RATIO: f32 = 0.25;
pub const PANO_MIN_NCC: f32 = 0.45;
pub const PANO_MIN_PSR: f32 = 3.0;

const MIN_STEP_SHIFT: f32 = 0.045;
const MIN_TOTAL_SHIFT: f32 = 0.16;
const MAX_REVERSAL_SHIFT: f32 = 0.04;
const MAX_CROSS_WOBBLE_RATIO: f32 = 0.45;
const MAX_EV_SPREAD: f32 = 1.5;
const COARSE_STRIDE: i32 = 2;
const REFINE_RADIUS: i32 = 2;
const SIDELOBE_EXCLUSION_RADIUS: i32 = 3;
const MIN_SIDELOBE_SAMPLES: usize = 16;
const MIN_SECOND_PEAK_MARGIN: f32 = 0.12;
const MAX_SECOND_PEAK_RATIO: f32 = 0.85;

#[derive(Debug, Clone, PartialEq)]
pub struct PanoEdge {
    pub from: usize,
    pub to: usize,
    /// Normalized shift `(dx, dy)` such that `to(x, y) ≈ from(x - dx, y - dy)`.
    pub shift: (f32, f32),
    pub overlap_ratio: f32,
    pub ncc: f32,
    pub psr: f32,
    pub confidence: f32,
    pub valid: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PanoGroup {
    /// Sorted item indices into `items`.
    pub members: Vec<usize>,
    pub edges: Vec<PanoEdge>,
    pub confidence: f32,
    /// Uncapped cumulative normalized shifts relative to `members[0]`.
    pub cumulative_shifts: HashMap<usize, (f32, f32)>,
}

/// Computes a log-luminance high-pass 64×64 grid (`ln(v + 8) - box_blur_9x9(ln(v + 8))`)
/// so mild auto-exposure drift cancels out while keeping texture and edges sharp.
fn high_pass_luma_64(thumb: &[u8; THUMB_PIXELS]) -> Box<[f32; THUMB_PIXELS]> {
    const R: isize = 4;
    let dim = THUMB_DIM as isize;

    let mut log_luma = [0f32; THUMB_PIXELS];
    for (dst, &src) in log_luma.iter_mut().zip(thumb.iter()) {
        *dst = (f32::from(src) + 8.0).ln();
    }

    let mut tmp = [0f32; THUMB_PIXELS];
    for y in 0..THUMB_DIM {
        let row = y * THUMB_DIM;
        for x in 0..THUMB_DIM {
            let x0 = (x as isize - R).max(0) as usize;
            let x1 = (x as isize + R).min(dim - 1) as usize;
            let mut sum = 0.0f32;
            for &v in &log_luma[row + x0..=row + x1] {
                sum += v;
            }
            tmp[row + x] = sum / ((x1 - x0 + 1) as f32);
        }
    }

    let mut out = Box::new([0f32; THUMB_PIXELS]);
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
            out[row + x] = log_luma[row + x] - sum * inv_h;
        }
    }
    out
}

#[inline]
fn overlap_ratio_for_shift(dx: i32, dy: i32) -> f32 {
    let dim = THUMB_DIM as i32;
    let w = (dim - dx.abs()).max(0);
    let h = (dim - dy.abs()).max(0);
    (w * h) as f32 / (THUMB_PIXELS as f32)
}

/// Zero-mean normalized cross-correlation comparing `a(x - dx, y - dy)` with `b(x, y)`
/// over their overlap region. Returns `None` if overlap is below `PANO_MIN_OVERLAP_RATIO`
/// or either overlap window has near-zero variance.
fn ncc_shifted_hp(
    a: &[f32; THUMB_PIXELS],
    b: &[f32; THUMB_PIXELS],
    dx: i32,
    dy: i32,
) -> Option<f32> {
    let dim = THUMB_DIM as i32;
    let y_start = dy.max(0);
    let y_end = (dim + dy).min(dim);
    let x_start = dx.max(0);
    let x_end = (dim + dx).min(dim);
    if y_start >= y_end || x_start >= x_end {
        return None;
    }

    let n = ((y_end - y_start) * (x_end - x_start)) as usize;
    let min_pixels = ((THUMB_PIXELS as f32) * PANO_MIN_OVERLAP_RATIO).ceil() as usize;
    if n < min_pixels {
        return None;
    }

    let mut sa = 0.0f64;
    let mut sb = 0.0f64;
    let mut saa = 0.0f64;
    let mut sbb = 0.0f64;
    let mut sab = 0.0f64;

    let x_len = (x_end - x_start) as usize;
    let ax_start = (x_start - dx) as usize;
    let bx_start = x_start as usize;

    for y in y_start..y_end {
        let row_a_off = ((y - dy) as usize) * THUMB_DIM + ax_start;
        let row_b_off = (y as usize) * THUMB_DIM + bx_start;
        let row_a = &a[row_a_off..row_a_off + x_len];
        let row_b = &b[row_b_off..row_b_off + x_len];
        for i in 0..x_len {
            let va = f64::from(row_a[i]);
            let vb = f64::from(row_b[i]);
            sa += va;
            sb += vb;
            saa += va * va;
            sbb += vb * vb;
            sab += va * vb;
        }
    }

    let inv_n = 1.0 / (n as f64);
    let mean_a = sa * inv_n;
    let mean_b = sb * inv_n;
    let var_a = (saa * inv_n - mean_a * mean_a).max(0.0);
    let var_b = (sbb * inv_n - mean_b * mean_b).max(0.0);
    let denom = (var_a * var_b).sqrt();
    if !denom.is_finite() || denom <= 1e-6 {
        return None;
    }
    let cov = sab * inv_n - mean_a * mean_b;
    Some(((cov / denom) as f32).clamp(-1.0, 1.0))
}

#[derive(Debug, Clone, Copy)]
struct ShiftMatch {
    dx: i32,
    dy: i32,
    overlap_ratio: f32,
    ncc: f32,
    psr: f32,
}

fn edge_confidence(ncc: f32, psr: f32, overlap_ratio: f32) -> f32 {
    let ncc_q = ((ncc - PANO_MIN_NCC) / (1.0 - PANO_MIN_NCC)).clamp(0.0, 1.0);
    let psr_q = ((psr - PANO_MIN_PSR) / 9.0).clamp(0.0, 1.0);
    let ov_q = ((overlap_ratio - PANO_MIN_OVERLAP_RATIO) / (0.65 - PANO_MIN_OVERLAP_RATIO))
        .clamp(0.0, 1.0);
    (0.45 + 0.54 * (0.45 * ncc_q + 0.35 * psr_q + 0.20 * ov_q)).clamp(0.0, 0.99)
}

/// Finds the best wraparound-free shift `(dx, dy)` inside `[-max_shift_px..=max_shift_px]`
/// combining a coarse-to-fine overlap NCC search with FFT phase-correlation seed candidates
/// for `|shift| <= 32 px`. Computes PSR against coarse sidelobes outside a Chebyshev radius of 3.
fn find_best_shift(
    hp_a: &[f32; THUMB_PIXELS],
    hp_b: &[f32; THUMB_PIXELS],
    spec_a: &[C32; THUMB_PIXELS],
    spec_b: &[C32; THUMB_PIXELS],
    max_shift_px: i32,
) -> Option<ShiftMatch> {
    let mut coarse_scores: Vec<(f32, i32, i32)> = Vec::new();
    let start = -(max_shift_px / COARSE_STRIDE) * COARSE_STRIDE;

    let mut dy = start;
    while dy <= max_shift_px {
        let mut dx = start;
        while dx <= max_shift_px {
            if overlap_ratio_for_shift(dx, dy) >= PANO_MIN_OVERLAP_RATIO
                && let Some(ncc) = ncc_shifted_hp(hp_a, hp_b, dx, dy)
            {
                coarse_scores.push((ncc, dx, dy));
            }
            dx += COARSE_STRIDE;
        }
        dy += COARSE_STRIDE;
    }

    if coarse_scores.is_empty() {
        return None;
    }

    coarse_scores.sort_by(|a, b| b.0.total_cmp(&a.0));

    // Keep top well-separated coarse peaks as refinement seeds
    let mut seeds: Vec<(i32, i32)> = Vec::with_capacity(8);
    for &(_ncc, dx, dy) in &coarse_scores {
        if seeds.len() >= 5 {
            break;
        }
        let too_close = seeds
            .iter()
            .any(|&(sx, sy)| (sx - dx).abs().max((sy - dy).abs()) <= 3);
        if !too_close {
            seeds.push((dx, dy));
        }
    }

    // Add FFT phase-correlation peaks (|shift| <= 32 px) as extra seeds so narrow sharp
    // shifts that fall between stride-2 coarse samples are also localized accurately.
    let fft_limit = max_shift_px.min((THUMB_DIM / 2) as i32);
    for peak in phase_shift_candidates_with_psr(spec_a, spec_b, fft_limit, 3) {
        if overlap_ratio_for_shift(peak.dx, peak.dy) >= PANO_MIN_OVERLAP_RATIO {
            let duplicate = seeds
                .iter()
                .any(|&(sx, sy)| (sx - peak.dx).abs().max((sy - peak.dy).abs()) == 0);
            if !duplicate {
                seeds.push((peak.dx, peak.dy));
            }
        }
    }

    let mut best: Option<(f32, i32, i32)> = None;
    for &(sx, sy) in &seeds {
        let x0 = (sx - REFINE_RADIUS).max(-max_shift_px);
        let x1 = (sx + REFINE_RADIUS).min(max_shift_px);
        let y0 = (sy - REFINE_RADIUS).max(-max_shift_px);
        let y1 = (sy + REFINE_RADIUS).min(max_shift_px);
        for ry in y0..=y1 {
            for rx in x0..=x1 {
                if overlap_ratio_for_shift(rx, ry) < PANO_MIN_OVERLAP_RATIO {
                    continue;
                }
                if let Some(ncc) = ncc_shifted_hp(hp_a, hp_b, rx, ry)
                    && best.is_none_or(|(bn, _, _)| ncc > bn)
                {
                    best = Some((ncc, rx, ry));
                }
            }
        }
    }

    let (best_ncc, bx, by) = best?;
    let overlap_ratio = overlap_ratio_for_shift(bx, by);

    let mut sum = 0.0f64;
    let mut sum2 = 0.0f64;
    let mut count = 0usize;
    let mut second_peak = f32::NEG_INFINITY;
    for &(ncc, cx, cy) in &coarse_scores {
        if (cx - bx).abs().max((cy - by).abs()) <= SIDELOBE_EXCLUSION_RADIUS {
            continue;
        }
        if ncc > second_peak {
            second_peak = ncc;
        }
        let v = f64::from(ncc);
        sum += v;
        sum2 += v * v;
        count += 1;
    }

    // Reject ambiguous/periodic textures where a competing distant peak rivals the best shift.
    if second_peak.is_finite()
        && (best_ncc - second_peak < MIN_SECOND_PEAK_MARGIN
            || second_peak > best_ncc * MAX_SECOND_PEAK_RATIO)
    {
        return None;
    }

    let psr = if count < MIN_SIDELOBE_SAMPLES {
        0.0
    } else {
        let inv_n = 1.0 / (count as f64);
        let mean = sum * inv_n;
        let var = (sum2 * inv_n - mean * mean).max(0.0);
        let std = var.sqrt();
        if !std.is_finite() || std <= 1e-6 {
            0.0
        } else {
            ((f64::from(best_ncc) - mean) / std).max(0.0) as f32
        }
    };

    Some(ShiftMatch {
        dx: bx,
        dy: by,
        overlap_ratio,
        ncc: best_ncc,
        psr,
    })
}

fn invalid_edge(from: usize, to: usize) -> PanoEdge {
    PanoEdge {
        from,
        to,
        shift: (0.0, 0.0),
        overlap_ratio: 0.0,
        ncc: 0.0,
        psr: 0.0,
        confidence: 0.0,
        valid: false,
    }
}

fn split_and_validate_chain(items: &[SeriesItem], edges: &[PanoEdge], out: &mut Vec<PanoGroup>) {
    if edges.len() < 2 {
        return;
    }

    let sum_dx: f32 = edges.iter().map(|e| e.shift.0).sum();
    let sum_dy: f32 = edges.iter().map(|e| e.shift.1).sum();
    let horizontal = sum_dx.abs() >= sum_dy.abs();
    let total_main = if horizontal {
        sum_dx.abs()
    } else {
        sum_dy.abs()
    };
    let dir = if horizontal {
        sum_dx.signum()
    } else {
        sum_dy.signum()
    };

    // Split around any reversing step so valid monotonic sub-chains of >= 3 frames survive.
    if total_main > 1e-4 {
        for (idx, e) in edges.iter().enumerate() {
            let main = if horizontal { e.shift.0 } else { e.shift.1 };
            if main * dir < -MAX_REVERSAL_SHIFT {
                split_and_validate_chain(items, &edges[..idx], out);
                split_and_validate_chain(items, &edges[idx + 1..], out);
                return;
            }
        }
    }

    if total_main < MIN_TOTAL_SHIFT {
        return;
    }

    let mut members = Vec::with_capacity(edges.len() + 1);
    members.push(edges[0].from);
    for e in edges {
        members.push(e.to);
    }

    // Overall EV spread across the chain must stay within 1.5 stops when computable.
    let mut min_ev = 0.0f32;
    let mut max_ev = 0.0f32;
    let first_cap = &items[members[0]].cap;
    for &idx in members.iter().skip(1) {
        if let Some(d) = items[idx].cap.relative_ev_diff(first_cap) {
            min_ev = min_ev.min(d);
            max_ev = max_ev.max(d);
        }
    }
    if max_ev - min_ev > MAX_EV_SPREAD {
        return;
    }

    let mut aligned_steps = 0usize;
    let mut sum_abs_main = 0.0f32;
    let mut sum_abs_cross = 0.0f32;
    for e in edges {
        let (main, cross) = if horizontal {
            (e.shift.0, e.shift.1)
        } else {
            (e.shift.1, e.shift.0)
        };
        if main * dir >= MIN_STEP_SHIFT {
            aligned_steps += 1;
        }
        sum_abs_main += main.abs();
        sum_abs_cross += cross.abs();
    }

    let n_steps = edges.len();
    let required_steps = if n_steps <= 3 {
        n_steps
    } else {
        (n_steps * 4).div_ceil(5)
    };
    if aligned_steps < required_steps {
        return;
    }
    if sum_abs_main <= 1e-4 || sum_abs_cross > MAX_CROSS_WOBBLE_RATIO * sum_abs_main {
        return;
    }

    // Uncapped cumulative normalized shifts relative to members[0].
    let mut cumulative_shifts = HashMap::with_capacity(members.len());
    let mut acc_x = 0.0f32;
    let mut acc_y = 0.0f32;
    cumulative_shifts.insert(members[0], (0.0, 0.0));
    for e in edges {
        acc_x += e.shift.0;
        acc_y += e.shift.1;
        cumulative_shifts.insert(e.to, (acc_x, acc_y));
    }

    let inv_edges = 1.0 / (n_steps as f32);
    let mean_ncc = edges.iter().map(|e| e.ncc).sum::<f32>() * inv_edges;
    let mean_psr = edges.iter().map(|e| e.psr).sum::<f32>() * inv_edges;
    let mean_overlap = edges.iter().map(|e| e.overlap_ratio).sum::<f32>() * inv_edges;

    let ncc_q = ((mean_ncc - PANO_MIN_NCC) / (1.0 - PANO_MIN_NCC)).clamp(0.0, 1.0);
    let psr_q = ((mean_psr - PANO_MIN_PSR) / 9.0).clamp(0.0, 1.0);
    let ov_q =
        ((mean_overlap - PANO_MIN_OVERLAP_RATIO) / (0.65 - PANO_MIN_OVERLAP_RATIO)).clamp(0.0, 1.0);
    let consistency = (1.0 - sum_abs_cross / (sum_abs_main + 1e-4)).clamp(0.0, 1.0);
    let raw = 0.35 * ncc_q + 0.25 * psr_q + 0.15 * ov_q + 0.25 * consistency;
    let confidence = (0.50 + 0.49 * raw).clamp(0.0, 0.99);

    out.push(PanoGroup {
        members,
        edges: edges.to_vec(),
        confidence,
        cumulative_shifts,
    });
}

/// Builds panorama candidate groups inside a time cluster (`items[range.clone()]`) prior to
/// hierarchical cut. Returns empty when disabled by `detect_panorama` or `pano_graph_enabled`.
pub fn build_pano_candidates(
    items: &[SeriesItem],
    range: Range<usize>,
    cfg: &SeriesConfig,
) -> Vec<PanoGroup> {
    if !cfg.detect_panorama || !cfg.pano_graph_enabled || range.len() < 3 {
        return Vec::new();
    }
    let start = range.start;
    let end = range.end.min(items.len());
    if end.saturating_sub(start) < 3 {
        return Vec::new();
    }

    let count = end - start;
    let max_shift_px = (PANO_MAX_SHIFT * THUMB_DIM as f32).round() as i32;
    let inv_dim = 1.0 / (THUMB_DIM as f32);

    // Precompute high-pass grids and FFT spectra once per frame.
    let mut hp_grids: Vec<Option<Box<[f32; THUMB_PIXELS]>>> = Vec::with_capacity(count);
    let mut spectra: Vec<Option<Box<[C32; THUMB_PIXELS]>>> = Vec::with_capacity(count);
    for item in &items[start..end] {
        if let Some(feat) = item.feat.as_deref() {
            let hp = high_pass_luma_64(&feat.thumb);
            let spec = windowed_spectrum_64(&hp);
            hp_grids.push(Some(hp));
            spectra.push(Some(spec));
        } else {
            hp_grids.push(None);
            spectra.push(None);
        }
    }

    let mut edges: Vec<PanoEdge> = Vec::with_capacity(count - 1);
    let max_gap_s = cfg.max_gap_s.clamp(1.0, 60.0);
    for local_i in 0..count - 1 {
        let from = start + local_i;
        let to = from + 1;
        let (Some(feat_a), Some(feat_b), Some(hp_a), Some(hp_b), Some(spec_a), Some(spec_b)) = (
            items[from].feat.as_deref(),
            items[to].feat.as_deref(),
            hp_grids[local_i].as_deref(),
            hp_grids[local_i + 1].as_deref(),
            spectra[local_i].as_deref(),
            spectra[local_i + 1].as_deref(),
        ) else {
            edges.push(invalid_edge(from, to));
            continue;
        };

        let cap_a = &items[from].cap;
        let cap_b = &items[to].cap;
        if feat_a.portrait != feat_b.portrait
            || !cap_a.same_lens_settings(cap_b)
            || gap_s(cap_a, cap_b) > max_gap_s
            || cap_b
                .relative_ev_diff(cap_a)
                .is_some_and(|d| d.abs() > MAX_EV_SPREAD)
        {
            edges.push(invalid_edge(from, to));
            continue;
        }

        let Some(m) = find_best_shift(hp_a, hp_b, spec_a, spec_b, max_shift_px) else {
            edges.push(invalid_edge(from, to));
            continue;
        };

        let shift = (m.dx as f32 * inv_dim, m.dy as f32 * inv_dim);
        let shift_mag = shift.0.abs().max(shift.1.abs());
        let valid = shift_mag >= MIN_STEP_SHIFT
            && m.overlap_ratio >= PANO_MIN_OVERLAP_RATIO
            && m.ncc >= PANO_MIN_NCC
            && m.psr >= PANO_MIN_PSR;
        let confidence = if valid {
            edge_confidence(m.ncc, m.psr, m.overlap_ratio)
        } else {
            0.0
        };

        edges.push(PanoEdge {
            from,
            to,
            shift,
            overlap_ratio: m.overlap_ratio,
            ncc: m.ncc,
            psr: m.psr,
            confidence,
            valid,
        });
    }

    // Group maximal contiguous chains of valid edges and validate monotonicity & consistency.
    let mut groups = Vec::new();
    let mut chain_start = 0usize;
    while chain_start < edges.len() {
        while chain_start < edges.len() && !edges[chain_start].valid {
            chain_start += 1;
        }
        let mut chain_end = chain_start;
        while chain_end < edges.len() && edges[chain_end].valid {
            chain_end += 1;
        }
        if chain_end - chain_start >= 2 {
            split_and_validate_chain(items, &edges[chain_start..chain_end], &mut groups);
        }
        chain_start = chain_end;
    }

    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::series::capture::CaptureInfo;
    use crate::series::cluster::time_clusters;
    use crate::series::features::{FeatureSource, ImageFeatures};
    use std::sync::Arc;

    fn make_cap(t_ms: i64, exposure_s: f32) -> CaptureInfo {
        CaptureInfo {
            t_ms,
            body_hash: 1,
            exposure_s: Some(exposure_s),
            f_number: Some(8.0),
            iso: Some(100.0),
            focal_mm: Some(24.0),
            exposure_mode: None,
            exposure_bias_ev: None,
        }
    }

    fn make_item(name: &str, cap: CaptureInfo, feat: Option<ImageFeatures>) -> SeriesItem {
        SeriesItem {
            shot_id: name.to_string(),
            primary_path: format!("/tmp/{name}.jpg"),
            preview_path: format!("/tmp/{name}.jpg"),
            stem: name.to_string(),
            cap,
            feat: feat.map(Arc::new),
            size_bytes: 1000,
            modified_ms: 1000,
            companion_version: None,
            confirmed_tags: Vec::new(),
        }
    }

    fn make_feat(thumb: Box<[u8; THUMB_PIXELS]>) -> ImageFeatures {
        let mut hist = [0.0f32; 64];
        hist[0] = 1.0;
        let mean_luma = thumb.iter().map(|&v| f32::from(v)).sum::<f32>() / (THUMB_PIXELS as f32);
        ImageFeatures {
            source: FeatureSource::Preview,
            thumb,
            portrait: false,
            hist,
            mean_luma,
            sharp: None,
        }
    }

    /// Deterministic non-repeating pseudo-random multi-scale landscape texture over an arbitrary
    /// world coordinate `(wx, wy)` so any cropped window has unique features and sharp overlap NCC.
    fn world_pixel(wx: i32, wy: i32) -> u8 {
        let hash = |x: i32, y: i32| -> u32 {
            let mut h = (x.wrapping_mul(374_761_393) ^ y.wrapping_mul(668_265_263)) as u32;
            h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
            h ^ (h >> 16)
        };
        let coarse = (hash(wx.div_euclid(4), wy.div_euclid(4)) & 0xff) as f32;
        let med = (hash(wx.div_euclid(2), wy.div_euclid(2)) & 0xff) as f32;
        let fine = (hash(wx, wy) & 0xff) as f32;
        let v = 0.45 * coarse + 0.35 * med + 0.20 * fine;
        v.clamp(12.0, 245.0) as u8
    }

    fn crop_world(offset_x: i32, offset_y: i32) -> Box<[u8; THUMB_PIXELS]> {
        let mut out = Box::new([0u8; THUMB_PIXELS]);
        for y in 0..THUMB_DIM {
            for x in 0..THUMB_DIM {
                out[y * THUMB_DIM + x] = world_pixel(offset_x + x as i32, offset_y + y as i32);
            }
        }
        out
    }

    fn make_periodic_thumb(offset_x: i32, period: i32) -> Box<[u8; THUMB_PIXELS]> {
        let mut out = Box::new([0u8; THUMB_PIXELS]);
        for y in 0..THUMB_DIM {
            for x in 0..THUMB_DIM {
                let bx = (x as i32 + offset_x).div_euclid(period);
                let by = (y as i32).div_euclid(period);
                out[y * THUMB_DIM + x] = if (bx + by) % 2 == 0 { 220 } else { 35 };
            }
        }
        out
    }

    #[test]
    fn horizontal_4_frame_wide_shift_panorama_detected_via_time_clusters() {
        // 56% shift (~36 px) per step, well outside clustering's max_shift = 0.25.
        let cfg = SeriesConfig {
            max_shift: 0.25,
            ..SeriesConfig::default()
        };
        let step = 36i32;
        let mut items: Vec<SeriesItem> = (0..4)
            .map(|i| {
                make_item(
                    &format!("h{i}"),
                    make_cap(1000 + i * 1500, 0.005),
                    Some(make_feat(crop_world((i as i32) * step, 0))),
                )
            })
            .collect();

        let clusters = time_clusters(&mut items, &cfg);
        assert_eq!(clusters.len(), 1);
        let groups = build_pano_candidates(&items, clusters[0].clone(), &cfg);
        assert_eq!(groups.len(), 1, "expected 1 horizontal panorama group");
        let g = &groups[0];
        assert_eq!(g.members, vec![0, 1, 2, 3]);
        assert_eq!(g.edges.len(), 3);
        assert!(g.confidence >= 0.50 && g.confidence <= 0.99);
        for e in &g.edges {
            assert!(e.valid);
            let expected_dx = -(step as f32) / (THUMB_DIM as f32);
            assert!(
                (e.shift.0 - expected_dx).abs() < 0.03,
                "expected dx≈{expected_dx}, got {}",
                e.shift.0
            );
            assert!(e.shift.1.abs() < 0.03);
            assert!(e.ncc >= PANO_MIN_NCC);
            assert!(e.psr >= PANO_MIN_PSR);
        }
    }

    #[test]
    fn vertical_3_frame_panorama_detected() {
        let cfg = SeriesConfig::default();
        let step = 29i32; // ~45% shift
        let items: Vec<SeriesItem> = (0..3)
            .map(|i| {
                make_item(
                    &format!("v{i}"),
                    make_cap(1000 + i * 1000, 0.005),
                    Some(make_feat(crop_world(0, (i as i32) * step))),
                )
            })
            .collect();

        let groups = build_pano_candidates(&items, 0..items.len(), &cfg);
        assert_eq!(groups.len(), 1, "expected 1 vertical panorama group");
        let g = &groups[0];
        assert_eq!(g.members, vec![0, 1, 2]);
        let expected_dy = -(step as f32) / (THUMB_DIM as f32);
        for e in &g.edges {
            assert!((e.shift.1 - expected_dy).abs() < 0.03);
            assert!(e.shift.0.abs() < 0.03);
        }
    }

    #[test]
    fn five_frame_long_sweep_tracks_uncapped_cumulative_shifts() {
        // 32 px (50%) shift per step => frame 0 and frame 4 are 128 px apart (0% direct overlap,
        // cumulative shift = -2.0).
        let cfg = SeriesConfig::default();
        let step = 32i32;
        let items: Vec<SeriesItem> = (0..5)
            .map(|i| {
                make_item(
                    &format!("s{i}"),
                    make_cap(1000 + i * 1200, 0.005),
                    Some(make_feat(crop_world((i as i32) * step, 0))),
                )
            })
            .collect();

        let groups = build_pano_candidates(&items, 0..items.len(), &cfg);
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert_eq!(g.members, vec![0, 1, 2, 3, 4]);
        assert_eq!(g.cumulative_shifts.get(&0), Some(&(0.0, 0.0)));
        for i in 1usize..5 {
            let expected = -((i as i32 * step) as f32) / (THUMB_DIM as f32);
            let actual = g
                .cumulative_shifts
                .get(&i)
                .copied()
                .expect("cumulative shift");
            assert!(
                (actual.0 - expected).abs() < 0.05,
                "frame {i}: expected cumulative dx≈{expected}, got {}",
                actual.0
            );
            assert!(actual.1.abs() < 0.05);
        }
        assert!(g.cumulative_shifts[&4].0.abs() > 1.8);
    }

    #[test]
    fn rejects_normal_burst_tiny_shift() {
        let cfg = SeriesConfig::default();
        let items: Vec<SeriesItem> = (0..4)
            .map(|i| {
                make_item(
                    &format!("b{i}"),
                    make_cap(1000 + i * 200, 0.005),
                    Some(make_feat(crop_world(i as i32, 0))), // 1 px = 0.0156 shift
                )
            })
            .collect();
        assert!(build_pano_candidates(&items, 0..items.len(), &cfg).is_empty());
    }

    #[test]
    fn rejects_hdr_bracket_tight_framing_and_ev_spread() {
        let cfg = SeriesConfig::default();
        let exposures = [0.0025f32, 0.01, 0.04]; // 4 EV spread
        let items: Vec<SeriesItem> = exposures
            .iter()
            .enumerate()
            .map(|(i, &exp)| {
                make_item(
                    &format!("hdr{i}"),
                    make_cap(1000 + i as i64 * 400, exp),
                    Some(make_feat(crop_world(0, 0))),
                )
            })
            .collect();
        assert!(build_pano_candidates(&items, 0..items.len(), &cfg).is_empty());

        // Even with shifted frames, large EV spread rejects panorama.
        let shifted_hdr: Vec<SeriesItem> = exposures
            .iter()
            .enumerate()
            .map(|(i, &exp)| {
                make_item(
                    &format!("shdr{i}"),
                    make_cap(1000 + i as i64 * 400, exp),
                    Some(make_feat(crop_world(i as i32 * 24, 0))),
                )
            })
            .collect();
        assert!(build_pano_candidates(&shifted_hdr, 0..shifted_hdr.len(), &cfg).is_empty());
    }

    #[test]
    fn rejects_back_and_forth_jitter() {
        let cfg = SeriesConfig::default();
        let offsets = [0i32, 20, 0, 20]; // +0.31, -0.31, +0.31
        let items: Vec<SeriesItem> = offsets
            .iter()
            .enumerate()
            .map(|(i, &ox)| {
                make_item(
                    &format!("j{i}"),
                    make_cap(1000 + i as i64 * 500, 0.005),
                    Some(make_feat(crop_world(ox, 0))),
                )
            })
            .collect();
        assert!(build_pano_candidates(&items, 0..items.len(), &cfg).is_empty());
    }

    #[test]
    fn rejects_repetitive_periodic_texture_low_psr() {
        let cfg = SeriesConfig::default();
        let items: Vec<SeriesItem> = (0..4)
            .map(|i| {
                make_item(
                    &format!("p{i}"),
                    make_cap(1000 + i * 800, 0.005),
                    Some(make_feat(make_periodic_thumb((i as i32) * 20, 8))),
                )
            })
            .collect();
        assert!(build_pano_candidates(&items, 0..items.len(), &cfg).is_empty());
    }

    #[test]
    fn rejects_flat_and_missing_feature_frames() {
        let cfg = SeriesConfig::default();
        let flat_items: Vec<SeriesItem> = (0..3)
            .map(|i| {
                make_item(
                    &format!("f{i}"),
                    make_cap(1000 + i * 800, 0.005),
                    Some(make_feat(Box::new([128u8; THUMB_PIXELS]))),
                )
            })
            .collect();
        assert!(build_pano_candidates(&flat_items, 0..flat_items.len(), &cfg).is_empty());

        let missing_items = vec![
            make_item(
                "m0",
                make_cap(1000, 0.005),
                Some(make_feat(crop_world(0, 0))),
            ),
            make_item("m1", make_cap(2000, 0.005), None),
            make_item(
                "m2",
                make_cap(3000, 0.005),
                Some(make_feat(crop_world(56, 0))),
            ),
        ];
        assert!(build_pano_candidates(&missing_items, 0..missing_items.len(), &cfg).is_empty());
    }

    #[test]
    fn rejects_when_feature_flag_disabled() {
        let cfg = SeriesConfig {
            pano_graph_enabled: false,
            ..SeriesConfig::default()
        };
        let items: Vec<SeriesItem> = (0..4)
            .map(|i| {
                make_item(
                    &format!("d{i}"),
                    make_cap(1000 + i * 800, 0.005),
                    Some(make_feat(crop_world((i as i32) * 32, 0))),
                )
            })
            .collect();
        assert!(build_pano_candidates(&items, 0..items.len(), &cfg).is_empty());
    }

    #[test]
    fn rejects_low_overlap_85_percent_shift() {
        let cfg = SeriesConfig::default();
        let step = 54i32; // ~85% shift => ~15% overlap
        let items: Vec<SeriesItem> = (0..4)
            .map(|i| {
                make_item(
                    &format!("o{i}"),
                    make_cap(1000 + i * 1000, 0.005),
                    Some(make_feat(crop_world((i as i32) * step, 0))),
                )
            })
            .collect();
        assert!(build_pano_candidates(&items, 0..items.len(), &cfg).is_empty());
    }
}
