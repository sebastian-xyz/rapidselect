//! Classification of detected series into `similar`, `hdr`, `focusStack`, or `panorama`,
//! plus relative EV offset computation for HDR UI display.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use super::capture::CaptureInfo;
use super::cluster::RawSeries;
use super::config::SeriesConfig;
use super::distance::{DistCache, SeriesItem, gap_s};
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesScores {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hdr: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_stack: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panorama: Option<f32>,
}

/// Evaluates HDR, FocusStack, and Panorama scores independently without early returns.
pub fn evaluate_series_scores(
    items: &[SeriesItem],
    series: &RawSeries,
    cfg: &SeriesConfig,
    dist_cache: Option<&DistCache>,
) -> SeriesScores {
    if series.members.len() < 2 {
        return SeriesScores::default();
    }

    let caps: Vec<CaptureInfo> = series.members.iter().map(|&i| items[i].cap).collect();
    let feats: Vec<Option<&ImageFeatures>> = series
        .members
        .iter()
        .map(|&i| items[i].feat.as_deref())
        .collect();
    let shifts = adjacent_shifts(items, &series.members, cfg, dist_cache);
    let has_unknown_shift = shifts.iter().any(|s| s.is_none());
    let max_shift = shifts
        .iter()
        .flatten()
        .map(|&(dx, dy)| dx.abs().max(dy.abs()))
        .fold(0.0f32, f32::max);

    let hdr = if cfg.detect_hdr {
        hdr_score(&caps, &feats, max_shift, has_unknown_shift, cfg)
    } else {
        None
    };

    let focus_stack = if cfg.detect_focus_stack {
        focus_stack_score(&caps, &feats, max_shift, has_unknown_shift, cfg)
    } else {
        None
    };

    let panorama = if cfg.detect_panorama {
        panorama_score(&caps, &shifts)
    } else {
        None
    };

    SeriesScores {
        hdr,
        focus_stack,
        panorama,
    }
}

/// Returns all scored labels in order `[Hdr, FocusStack, Panorama]`, or `vec![primary]` if none scored.
pub fn independent_labels(scores: SeriesScores, primary: SeriesKind) -> Vec<SeriesKind> {
    let mut labels = Vec::with_capacity(3);
    if scores.hdr.is_some() {
        labels.push(SeriesKind::Hdr);
    }
    if scores.focus_stack.is_some() {
        labels.push(SeriesKind::FocusStack);
    }
    if scores.panorama.is_some() {
        labels.push(SeriesKind::Panorama);
    }
    if labels.is_empty() {
        labels.push(primary);
    }
    labels
}

pub fn classify_series(
    items: &[SeriesItem],
    series: &RawSeries,
    cfg: &SeriesConfig,
    dist_cache: Option<&DistCache>,
) -> (SeriesKind, f32) {
    let scores = evaluate_series_scores(items, series, cfg, dist_cache);
    if let Some(conf) = scores.hdr {
        (SeriesKind::Hdr, conf)
    } else if let Some(conf) = scores.focus_stack {
        (SeriesKind::FocusStack, conf)
    } else if let Some(conf) = scores.panorama {
        (SeriesKind::Panorama, conf)
    } else {
        (SeriesKind::Similar, 1.0)
    }
}

/// Computes normalized translation shifts `(dx, dy)` between consecutive members `(a -> b)`.
/// Reuses cached pairwise evidence when available (zero extra FFT cost), returning `None`
/// when visual alignment is `Unknown` (e.g. missing features).
fn adjacent_shifts(
    items: &[SeriesItem],
    members: &[usize],
    cfg: &SeriesConfig,
    dist_cache: Option<&DistCache>,
) -> Vec<Option<(f32, f32)>> {
    let mut shifts = Vec::with_capacity(members.len().saturating_sub(1));
    for w in members.windows(2) {
        let (a, b) = (w[0], w[1]);
        let evidence = dist_cache
            .and_then(|dc| dc.get_pair_directed(a, b))
            .unwrap_or_else(|| DistCache::pair_uncached(items, a, b, cfg));
        shifts.push(evidence.shift);
    }
    shifts
}

fn hdr_score(
    caps: &[CaptureInfo],
    feats: &[Option<&ImageFeatures>],
    max_shift: f32,
    has_unknown_shift: bool,
    cfg: &SeriesConfig,
) -> Option<f32> {
    if caps.len() < 2 || has_unknown_shift {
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

    // Luminance plausibility gate: lower EV100 (more light reaching sensor) => brighter preview.
    // Sort by rel_ev ascending in O(k log k) and scan with a two-pointer prefix minimum so
    // any pair with rel_ev[a] < rel_ev[b] - 0.5 and mean_luma[a] + 3.0 < mean_luma[b] is caught
    // identically to the O(k^2) check (RS-089).
    let mut luma_entries: Vec<(f32, f32)> = Vec::with_capacity(caps.len());
    let mut all_have_luma = true;
    for (i, feat) in feats.iter().enumerate() {
        if let Some(f) = feat {
            luma_entries.push((rel_evs[i], f.mean_luma));
        } else {
            all_have_luma = false;
        }
    }
    luma_entries.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut consistent = true;
    let mut left = 0usize;
    let mut min_bright_luma = f32::INFINITY;
    for &(ev_b, luma_b) in &luma_entries {
        while left < luma_entries.len() && luma_entries[left].0 < ev_b - 0.5 {
            min_bright_luma = min_bright_luma.min(luma_entries[left].1);
            left += 1;
        }
        if min_bright_luma + 3.0 < luma_b {
            consistent = false;
            break;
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
    has_unknown_shift: bool,
    cfg: &SeriesConfig,
) -> Option<f32> {
    if caps.len() < 3 || has_unknown_shift {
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
fn panorama_score(caps: &[CaptureInfo], shifts: &[Option<(f32, f32)>]) -> Option<f32> {
    if caps.len() < 3 || shifts.len() != caps.len() - 1 || shifts.iter().any(|s| s.is_none()) {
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

    let sum_dx: f32 = shifts.iter().flatten().map(|s| s.0).sum();
    let sum_dy: f32 = shifts.iter().flatten().map(|s| s.1).sum();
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

    for &(dx, dy) in shifts.iter().flatten() {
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
/// for auto-aligned zoomed comparison in the UI. Returns an empty map if any adjacent shift
/// is `Unknown` (`None`).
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
    if adj.iter().any(|s| s.is_none()) {
        return HashMap::new();
    }
    let mut map = HashMap::with_capacity(member_indices.len());
    let mut acc_x = 0.0f32;
    let mut acc_y = 0.0f32;
    map.insert(items[member_indices[0]].primary_path.clone(), (0.0, 0.0));
    for (&idx, shift) in member_indices.iter().skip(1).zip(adj.iter()) {
        let Some((dx, dy)) = *shift else {
            return HashMap::new();
        };
        acc_x += dx;
        acc_y += dy;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::series::distance::SeriesItem;
    use crate::series::features::FeatureSource;
    use crate::series::fft64::{THUMB_DIM, THUMB_PIXELS};
    use std::sync::Arc;

    fn make_cap(t_ms: i64, exposure_s: f32, exposure_mode: Option<u16>) -> CaptureInfo {
        CaptureInfo {
            t_ms,
            body_hash: 1,
            exposure_s: Some(exposure_s),
            f_number: Some(4.0),
            iso: Some(100.0),
            focal_mm: Some(50.0),
            exposure_mode,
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
                let blob = (-(dx * dx + dy * dy) / 60.0).exp() * 190.0;
                let ridge = if ((sx as i32 + sy as i32) / 6) % 2 == 0 {
                    30.0
                } else {
                    0.0
                };
                out[y * THUMB_DIM + x] = (blob + ridge + 10.0).clamp(0.0, 255.0) as u8;
            }
        }
        out
    }

    fn make_feat(thumb: Box<[u8; THUMB_PIXELS]>, mean_luma: f32) -> ImageFeatures {
        let mut hist = [0.0f32; 64];
        hist[0] = 1.0;
        ImageFeatures {
            source: FeatureSource::Preview,
            thumb,
            portrait: false,
            hist,
            mean_luma,
            sharp: None,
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

    #[test]
    fn rs087_missing_features_suspend_visual_classification_and_shifts() {
        let items = vec![
            make_item(
                "m0",
                make_cap(1000, 0.01, Some(2)),
                Some(make_feat(make_textured_thumb(0, 0), 120.0)),
            ),
            make_item("m1", make_cap(1500, 0.04, Some(2)), None),
            make_item(
                "m2",
                make_cap(2000, 0.0025, Some(2)),
                Some(make_feat(make_textured_thumb(0, 0), 60.0)),
            ),
        ];
        let raw = RawSeries {
            members: vec![0, 1, 2],
            outliers: Vec::new(),
        };
        let cfg = SeriesConfig::default();

        let (kind, _) = classify_series(&items, &raw, &cfg, None);
        assert_eq!(
            kind,
            SeriesKind::Similar,
            "missing features must suspend HDR/FocusStack/Panorama classification"
        );
        let shifts = compute_member_shifts(&items, &raw.members, &cfg, None);
        assert!(
            shifts.is_empty(),
            "missing features must not fabricate (0.0, 0.0) member shifts"
        );
    }

    #[test]
    fn rs087_compute_member_shifts_does_not_clamp_long_panorama() {
        let cfg = SeriesConfig {
            max_shift: 0.25,
            ..Default::default()
        };
        let items: Vec<SeriesItem> = (0..5)
            .map(|i| {
                make_item(
                    &format!("p{i}"),
                    make_cap(1000 + i * 1000, 0.01, None),
                    Some(make_feat(make_textured_thumb((i as i32) * 8, 0), 120.0)),
                )
            })
            .collect();
        let members = vec![0, 1, 2, 3, 4];
        let shifts = compute_member_shifts(&items, &members, &cfg, None);
        let last_shift = shifts
            .get("/tmp/p4.jpg")
            .copied()
            .expect("last panorama member shift");
        assert!(
            last_shift.0.abs() > 0.35,
            "long panorama cumulative shift should not be clamped at 0.35, got {:?}",
            last_shift
        );
    }

    #[test]
    fn rs089_hdr_luminance_plausibility_accepts_consistent_and_rejects_inconsistent() {
        let cfg = SeriesConfig::default();

        // Consistent: longer exposure (more light, lower EV100) has higher mean_luma
        let consistent_items = vec![
            make_item(
                "dark",
                make_cap(1000, 0.0025, None), // +2 EV darker
                Some(make_feat(make_textured_thumb(0, 0), 50.0)),
            ),
            make_item(
                "mid",
                make_cap(1500, 0.01, None), // 0 EV
                Some(make_feat(make_textured_thumb(0, 0), 110.0)),
            ),
            make_item(
                "bright",
                make_cap(2000, 0.04, None), // -2 EV brighter
                Some(make_feat(make_textured_thumb(0, 0), 180.0)),
            ),
        ];
        let raw = RawSeries {
            members: vec![0, 1, 2],
            outliers: Vec::new(),
        };
        let (kind_ok, _) = classify_series(&consistent_items, &raw, &cfg, None);
        assert_eq!(kind_ok, SeriesKind::Hdr);

        // Inconsistent (non-AEB): brighter exposure has much lower mean_luma than darker exposure
        let inconsistent_items = vec![
            make_item(
                "dark",
                make_cap(1000, 0.0025, None),
                Some(make_feat(make_textured_thumb(0, 0), 180.0)),
            ),
            make_item(
                "mid",
                make_cap(1500, 0.01, None),
                Some(make_feat(make_textured_thumb(0, 0), 110.0)),
            ),
            make_item(
                "bright",
                make_cap(2000, 0.04, None),
                Some(make_feat(make_textured_thumb(0, 0), 50.0)),
            ),
        ];
        let (kind_bad, _) = classify_series(&inconsistent_items, &raw, &cfg, None);
        assert_eq!(kind_bad, SeriesKind::Similar);
    }

    #[test]
    fn evaluate_series_scores_reports_multiple_independent_scores() {
        // Use AEB flag with small adjacent EV deltas (< 0.12 for FocusStack's
        // same_exposure_settings check) spanning 0.20 EV overall with hdr_min_ev = 0.15,
        // and distinct sharp focus-slice owners for each frame.
        let cfg = SeriesConfig {
            hdr_min_ev: 0.15,
            stack_min_owners: 3,
            ..SeriesConfig::default()
        };

        let make_sharp_feat = |owner_tile: usize, mean_luma: f32| -> ImageFeatures {
            let mut sharp = [1.0f32; 48];
            sharp[owner_tile] = 100.0;
            let mut hist = [0.0f32; 64];
            hist[0] = 1.0;
            ImageFeatures {
                source: FeatureSource::Preview,
                thumb: make_textured_thumb(0, 0),
                portrait: false,
                hist,
                mean_luma,
                sharp: Some(sharp),
            }
        };

        let items = vec![
            make_item(
                "s0",
                make_cap(1000, 0.0100, Some(2)),
                Some(make_sharp_feat(5, 100.0)),
            ),
            make_item(
                "s1",
                make_cap(1500, 0.0107, Some(2)), // ~ -0.10 EV relative to s0
                Some(make_sharp_feat(20, 105.0)),
            ),
            make_item(
                "s2",
                make_cap(2000, 0.0115, Some(2)), // ~ -0.20 EV relative to s0, -0.10 EV relative to s1
                Some(make_sharp_feat(35, 110.0)),
            ),
        ];
        let raw = RawSeries {
            members: vec![0, 1, 2],
            outliers: Vec::new(),
        };

        let scores = evaluate_series_scores(&items, &raw, &cfg, None);
        assert!(
            scores.hdr.is_some(),
            "expected HDR score to be evaluated independently: {scores:?}"
        );
        assert!(
            scores.focus_stack.is_some(),
            "expected FocusStack score to be evaluated independently: {scores:?}"
        );
        assert!(scores.panorama.is_none());

        let (primary, _) = classify_series(&items, &raw, &cfg, None);
        assert_eq!(primary, SeriesKind::Hdr);

        let labels = independent_labels(scores, primary);
        assert_eq!(labels, vec![SeriesKind::Hdr, SeriesKind::FocusStack]);

        // Fallback when no specialized score triggers
        assert_eq!(
            independent_labels(SeriesScores::default(), SeriesKind::Similar),
            vec![SeriesKind::Similar]
        );
    }
}
