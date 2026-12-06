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
    let max_shift = max_adjacent_shift(items, &series.members, cfg, dist_cache);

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

    (SeriesKind::Similar, 1.0)
}

/// Computes the largest normalized translation shift (`max(|dx|, |dy|)`) across consecutive members.
/// Uses cached pairwise distances when available (zero extra FFT cost).
fn max_adjacent_shift(
    items: &[SeriesItem],
    members: &[usize],
    cfg: &SeriesConfig,
    dist_cache: Option<&DistCache>,
) -> f32 {
    let mut worst = 0.0f32;
    for w in members.windows(2) {
        let (a, b) = (w[0], w[1]);
        let key = (a.min(b), a.max(b));
        let shift = if let Some(cached) = dist_cache.and_then(|dc| dc.pairs.get(&key)) {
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
        worst = worst.max(shift.0.abs().max(shift.1.abs()));
    }
    worst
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
