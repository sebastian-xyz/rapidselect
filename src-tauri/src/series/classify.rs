//! Classification of detected series into `similar`, `hdr`, `focusStack`, or `panorama`,
//! plus relative EV offset computation for HDR UI display.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use super::capture::CaptureInfo;
use super::cluster::RawSeries;
use super::config::SeriesConfig;
use super::distance::{DistCache, SeriesItem, gap_s, visual_distance};
use super::features::ImageFeatures;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SeriesKind {
    Similar,
    Hdr,
    FocusStack,
    Panorama,
}

impl SeriesKind {
    pub fn tag_segment(self) -> Option<&'static str> {
        match self {
            SeriesKind::Similar => None,
            SeriesKind::Hdr => Some("hdr"),
            SeriesKind::FocusStack => Some("stack"),
            SeriesKind::Panorama => Some("pano"),
        }
    }

    pub fn from_tag_segment(seg: &str) -> Option<Self> {
        match seg {
            "hdr" => Some(SeriesKind::Hdr),
            "stack" => Some(SeriesKind::FocusStack),
            "pano" => Some(SeriesKind::Panorama),
            _ => None,
        }
    }
}

pub fn classify_series(
    items: &[SeriesItem],
    series: &RawSeries,
    cfg: &SeriesConfig,
    dist_cache: Option<&DistCache>,
) -> (SeriesKind, f32) {
    if series.members.len() < 2 {
        return (SeriesKind::Similar, 1.0);
    }

    let caps: Vec<CaptureInfo> = series.members.iter().map(|&i| items[i].cap).collect();
    let feats: Vec<Option<&ImageFeatures>> = series
        .members
        .iter()
        .map(|&i| items[i].feat.as_deref())
        .collect();
    let shifts = adjacent_shifts(items, &series.members, cfg, dist_cache);
    let max_shift = shifts
        .iter()
        .map(|&(dx, dy)| dx.abs().max(dy.abs()))
        .fold(0.0f32, f32::max);

    if cfg.detect_hdr
        && let Some(conf) = hdr_score(&caps, &feats, max_shift, cfg)
    {
        return (SeriesKind::Hdr, conf);
    }

    if cfg.detect_focus_stack
        && let Some(conf) = focus_stack_score(&caps, &feats, max_shift, cfg)
    {
        return (SeriesKind::FocusStack, conf);
    }

    if cfg.detect_panorama
        && let Some(conf) = panorama_score(&caps, &shifts)
    {
        return (SeriesKind::Panorama, conf);
    }

    (SeriesKind::Similar, 1.0)
}

/// Computes normalized translation shifts `(dx, dy)` between consecutive members `(a -> b)`.
/// Reuses cached pairwise distances when available (zero extra FFT cost).
fn adjacent_shifts(
    items: &[SeriesItem],
    members: &[usize],
    cfg: &SeriesConfig,
    dist_cache: Option<&DistCache>,
) -> Vec<(f32, f32)> {
    let mut shifts = Vec::with_capacity(members.len().saturating_sub(1));
    for w in members.windows(2) {
        let (a, b) = (w[0], w[1]);
        let key = (a.min(b), a.max(b));
        let mut shift = if let Some(cached) = dist_cache.and_then(|dc| dc.pairs.get(&key)) {
            cached.shift
        } else if let (Some(fa), Some(fb)) = (items[a].feat.as_deref(), items[b].feat.as_deref()) {
            let exp_shift = items[a].cap.is_auto_bracket()
                || items[b].cap.is_auto_bracket()
                || items[a]
                    .cap
                    .relative_ev_diff(&items[b].cap)
                    .is_some_and(|d| d.abs() >= 0.3);
            visual_distance(&fa.thumb, &fb.thumb, exp_shift, cfg.max_shift, None, None).shift
        } else {
            (0.0, 0.0)
        };
        if a > b {
            shift = (-shift.0, -shift.1);
        }
        shifts.push(shift);
    }
    shifts
}

fn hdr_score(
    caps: &[CaptureInfo],
    feats: &[Option<&ImageFeatures>],
    max_shift: f32,
    cfg: &SeriesConfig,
) -> Option<f32> {
    if caps.len() < 2 {
        return None;
    }

    // Aperture & focal length must remain constant (with APEX rounding & slight zoom-creep tolerance)
    if !caps.windows(2).all(|w| w[0].same_lens_settings(&w[1])) {
        return None;
    }

    let aeb_count = caps.iter().filter(|c| c.is_auto_bracket()).count();
    let is_aeb = aeb_count * 2 >= caps.len();

    // Real HDR merge sets require tight framing alignment (rejects panned shots with AE drift)
    let max_shift_allowed = if is_aeb { 0.10 } else { 0.07 };
    if max_shift > max_shift_allowed {
        return None;
    }

    // Non-AEB manual brackets should be captured closely together (<= 15s between frames)
    if !is_aeb && caps.windows(2).any(|w| gap_s(&w[0], &w[1]) > 15.0) {
        return None;
    }

    // Compute relative EV compared to first frame (works even for manual lenses without f_number)
    let mut rel_evs = Vec::with_capacity(caps.len());
    rel_evs.push(0.0f32);
    for c in caps.iter().skip(1) {
        let diff = c.relative_ev_diff(&caps[0])?;
        rel_evs.push(diff);
    }

    let min_ev = rel_evs.iter().copied().fold(f32::INFINITY, f32::min);
    let max_ev = rel_evs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let spread = max_ev - min_ev;
    if !spread.is_finite() || spread < cfg.hdr_min_ev {
        return None;
    }

    // Verify true bracketing distribution rather than casual single-frame AE drift
    let mut sorted_evs = rel_evs.clone();
    sorted_evs.sort_by(f32::total_cmp);
    let median_ev = sorted_evs[sorted_evs.len() / 2];

    let distinct_levels: HashSet<i32> = rel_evs.iter().map(|v| (v * 4.0).round() as i32).collect();
    if distinct_levels.len() < 2 {
        return None;
    }

    if !is_aeb {
        if caps.len() == 2 {
            // 2-shot non-AEB brackets are rare: require tripod-tight alignment & clear >= 1.4 EV spread
            if max_shift > 0.035 || spread < 1.4 {
                return None;
            }
        } else {
            // For 3+ frames without EXIF AutoBracket, require at least 2 frames differing meaningfully
            // from the median EV (filters out normal bursts where only 1 frame drifted in Auto-Exposure).
            let deviating = rel_evs
                .iter()
                .filter(|&&ev| (ev - median_ev).abs() >= 0.35)
                .count();
            if deviating < 2 {
                return None;
            }
        }
    }

    // Luminance plausibility gate: lower EV100 (more light reaching sensor) => brighter preview
    let mut all_have_luma = true;
    let mut consistent = true;
    for a in 0..caps.len() {
        let Some(fa) = feats[a] else {
            all_have_luma = false;
            continue;
        };
        for b in 0..caps.len() {
            let Some(fb) = feats[b] else {
                all_have_luma = false;
                continue;
            };
            // If `a` is significantly brighter exposure than `b` (rel_evs[a] < rel_evs[b] - 0.5),
            // we expect `fa.mean_luma >= fb.mean_luma - 3.0`.
            if rel_evs[a] < rel_evs[b] - 0.5 && fa.mean_luma + 3.0 < fb.mean_luma {
                consistent = false;
            }
        }
    }

    if !consistent && !is_aeb {
        return None;
    }

    Some(if is_aeb && consistent {
        0.95
    } else if all_have_luma && consistent {
        0.90
    } else {
        0.75
    })
}

fn focus_stack_score(
    caps: &[CaptureInfo],
    feats: &[Option<&ImageFeatures>],
    max_shift: f32,
    cfg: &SeriesConfig,
) -> Option<f32> {
    if caps.len() < 3 {
        return None;
    }
    if max_shift > 0.08 {
        return None;
    }
    if !caps.windows(2).all(|w| w[0].same_exposure_settings(&w[1])) {
        return None;
    }

    let sharp_maps: Vec<&[f32; 48]> = feats
        .iter()
        .filter_map(|f| f.and_then(|feat| feat.sharp.as_ref()))
        .collect();
    if sharp_maps.len() != caps.len() {
        return None;
    }

    let mut owners = HashSet::new();
    let mut tile_vals = Vec::with_capacity(sharp_maps.len());

    for tile in 0..48 {
        tile_vals.clear();
        let mut best_idx = 0usize;
        let mut best_val = f32::NEG_INFINITY;
        for (idx, map) in sharp_maps.iter().enumerate() {
            let v = map[tile];
            tile_vals.push(v);
            if v > best_val {
                best_val = v;
                best_idx = idx;
            }
        }
        tile_vals.sort_by(f32::total_cmp);
        let median = tile_vals[tile_vals.len() / 2];
        // Only count meaningful tiles above noise floor where one frame stands out sharply
        if best_val >= 1.5 * median.max(1.0) {
            owners.insert(best_idx);
        }
    }

    (owners.len() >= cfg.stack_min_owners)
        .then(|| (owners.len() as f32 / caps.len() as f32).min(1.0))
}

/// Detects deliberate horizontal or vertical panorama sweeps (3+ frames with consistent lens
/// settings, monotonic shift along one dominant axis, and low cross-axis wobble).
fn panorama_score(caps: &[CaptureInfo], shifts: &[(f32, f32)]) -> Option<f32> {
    if caps.len() < 3 || shifts.len() != caps.len() - 1 {
        return None;
    }

    // Panoramas keep focal length and aperture constant across the sweep
    if !caps.windows(2).all(|w| w[0].same_lens_settings(&w[1])) {
        return None;
    }

    // Reject long pauses between frames (not a continuous pan sweep)
    if caps.windows(2).any(|w| gap_s(&w[0], &w[1]) > 20.0) {
        return None;
    }

    // Reject wide exposure swings (auto-exposure drift up to 1.5 EV across sky/shadow is OK)
    let mut min_ev = 0.0f32;
    let mut max_ev = 0.0f32;
    for c in caps.iter().skip(1) {
        if let Some(d) = c.relative_ev_diff(&caps[0]) {
            min_ev = min_ev.min(d);
            max_ev = max_ev.max(d);
        }
    }
    if max_ev - min_ev > 1.5 {
        return None;
    }

    let sum_dx: f32 = shifts.iter().map(|s| s.0).sum();
    let sum_dy: f32 = shifts.iter().map(|s| s.1).sum();
    let horizontal = sum_dx.abs() >= sum_dy.abs();
    let total_main = if horizontal {
        sum_dx.abs()
    } else {
        sum_dy.abs()
    };
    if total_main < 0.16 {
        return None;
    }

    let dir = if horizontal {
        sum_dx.signum()
    } else {
        sum_dy.signum()
    };
    let mut aligned_steps = 0usize;
    let mut sum_abs_main = 0.0f32;
    let mut sum_abs_cross = 0.0f32;

    for &(dx, dy) in shifts {
        let (main, cross) = if horizontal { (dx, dy) } else { (dy, dx) };
        let directed = main * dir;
        // Reject reversing sweeps (back-and-forth jitter is not a panorama)
        if directed < -0.04 {
            return None;
        }
        if directed >= 0.045 {
            aligned_steps += 1;
        }
        sum_abs_main += main.abs();
        sum_abs_cross += cross.abs();
    }

    let n_steps = shifts.len();
    let required_steps = if n_steps <= 3 {
        n_steps
    } else {
        (n_steps * 4).div_ceil(5) // >= 80% monotonic steps on longer panoramas
    };
    if aligned_steps < required_steps {
        return None;
    }
    if sum_abs_main <= 1e-4 || sum_abs_cross > 0.45 * sum_abs_main {
        return None;
    }

    Some((0.65 + (total_main.min(0.80) / 0.80) * 0.30).min(0.95))
}

/// Computes normalized relative sharpness scores in `[0, 1]` (sharpest = 1.0) and identifies the
/// sharpest member when it stands out meaningfully (`>= 4%` above median) in a non-focus-stack series.
///
/// Uses the top-quartile (12 sharpest of 48) Laplacian tiles per frame so shallow depth-of-field
/// bokeh backgrounds do not dilute the in-focus subject's sharpness.
pub fn compute_sharpness_metrics(
    items: &[SeriesItem],
    member_indices: &[usize],
    kind: SeriesKind,
) -> (Option<String>, HashMap<String, f32>) {
    if member_indices.len() < 2 {
        return (None, HashMap::new());
    }

    let mut raw_scores: Vec<(usize, f32)> = Vec::with_capacity(member_indices.len());
    for &idx in member_indices {
        let Some(sharp) = items[idx].feat.as_deref().and_then(|f| f.sharp.as_ref()) else {
            continue;
        };
        let mut sorted = *sharp;
        sorted.sort_by(|a, b| b.total_cmp(a));
        let top_k = 12usize.min(sorted.len());
        let mean_top = sorted[..top_k].iter().sum::<f32>() / (top_k as f32);
        if mean_top.is_finite() {
            raw_scores.push((idx, mean_top));
        }
    }

    if raw_scores.len() < 2 {
        return (None, HashMap::new());
    }

    let (best_idx, max_score) = raw_scores
        .iter()
        .copied()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    if max_score <= 1.0 {
        return (None, HashMap::new());
    }

    let mut vals: Vec<f32> = raw_scores.iter().map(|&(_, v)| v).collect();
    vals.sort_by(f32::total_cmp);
    let median = vals[vals.len() / 2];

    let mut scores = HashMap::with_capacity(raw_scores.len());
    for (idx, v) in raw_scores {
        let rel = ((v / max_score).clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
        scores.insert(items[idx].primary_path.clone(), rel);
    }

    let sharpest = if kind != SeriesKind::FocusStack && max_score >= median * 1.04 {
        Some(items[best_idx].primary_path.clone())
    } else {
        None
    };

    (sharpest, scores)
}

/// Computes cumulative normalized `(dx, dy)` translation shifts relative to `member_indices[0]`
/// for auto-aligned zoomed comparison in the UI.
pub fn compute_member_shifts(
    items: &[SeriesItem],
    member_indices: &[usize],
    cfg: &SeriesConfig,
    dist_cache: Option<&DistCache>,
) -> HashMap<String, (f32, f32)> {
    if member_indices.len() < 2 {
        return HashMap::new();
    }

    let adj = adjacent_shifts(items, member_indices, cfg, dist_cache);
    let mut map = HashMap::with_capacity(member_indices.len());
    let mut acc_x = 0.0f32;
    let mut acc_y = 0.0f32;
    map.insert(items[member_indices[0]].primary_path.clone(), (0.0, 0.0));
    for (&idx, &(dx, dy)) in member_indices.iter().skip(1).zip(adj.iter()) {
        acc_x = (acc_x + dx).clamp(-0.35, 0.35);
        acc_y = (acc_y + dy).clamp(-0.35, 0.35);
        let clean_x = (acc_x * 1000.0).round() / 1000.0;
        let clean_y = (acc_y * 1000.0).round() / 1000.0;
        map.insert(items[idx].primary_path.clone(), (clean_x, clean_y));
    }
    map
}

/// Computes per-member EV offsets relative to the median exposure in the series (e.g. `-2.0`, `0.0`, `+2.0`).
/// Note: positive offset means *brighter* exposure (e.g. `+2.0 EV`), matching standard camera bracketing UX.
pub fn compute_ev_offsets(items: &[SeriesItem], member_indices: &[usize]) -> HashMap<String, f32> {
    if member_indices.len() < 2 {
        return HashMap::new();
    }
    let first = &items[member_indices[0]].cap;
    let mut raw_diffs = Vec::with_capacity(member_indices.len());
    raw_diffs.push(0.0f32);
    for &idx in member_indices.iter().skip(1) {
        let Some(diff) = items[idx].cap.relative_ev_diff(first) else {
            return HashMap::new();
        };
        // Negate EV100 delta so brighter exposure is positive (+EV) as photographers expect
        raw_diffs.push(-diff);
    }

    let mut sorted = raw_diffs.clone();
    sorted.sort_by(f32::total_cmp);
    let median = sorted[sorted.len() / 2];

    let mut map = HashMap::with_capacity(member_indices.len());
    for (&idx, &val) in member_indices.iter().zip(raw_diffs.iter()) {
        let rel = ((val - median) * 10.0).round() / 10.0;
        let clean = if rel.abs() < 0.05 { 0.0 } else { rel };
        map.insert(items[idx].primary_path.clone(), clean);
    }
    map
}
