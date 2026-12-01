//! Classification of detected series into `similar`, `hdr`, `focusStack`, or `panorama`,
//! plus relative EV offset computation for HDR UI display.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use super::capture::CaptureInfo;
use super::cluster::RawSeries;
use super::config::SeriesConfig;
use super::distance::SeriesItem;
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

    if cfg.detect_hdr
        && let Some(conf) = hdr_score(&caps, &feats, cfg)
    {
        return (SeriesKind::Hdr, conf);
    }

    if cfg.detect_focus_stack
        && let Some(conf) = focus_stack_score(&caps, &feats, cfg)
    {
        return (SeriesKind::FocusStack, conf);
    }

    (SeriesKind::Similar, 1.0)
}

fn hdr_score(
    caps: &[CaptureInfo],
    feats: &[Option<&ImageFeatures>],
    cfg: &SeriesConfig,
) -> Option<f32> {
    if caps.len() < 2 {
        return None;
    }

    // Aperture & focal length must remain constant (when reported by lens)
    let fixed = caps.windows(2).all(|w| {
        let f_ok = match (w[0].f_number, w[1].f_number) {
            (Some(a), Some(b)) => (a - b).abs() < 0.05,
            (None, None) => true,
            _ => false,
        };
        let focal_ok = match (w[0].focal_mm, w[1].focal_mm) {
            (Some(a), Some(b)) => (a - b).abs() < 0.5,
            (None, None) => true,
            _ => false,
        };
        f_ok && focal_ok
    });
    if !fixed {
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

    // Luminance plausibility: lower EV100 (more light reaching sensor) => brighter preview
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
            // If `a` is significantly brighter exposure than `b` (rel_evs[a] < rel_evs[b] - 0.3),
            // we expect `fa.mean_luma >= fb.mean_luma - 2.0`.
            if rel_evs[a] < rel_evs[b] - 0.3 && fa.mean_luma + 2.0 < fb.mean_luma {
                consistent = false;
            }
        }
    }

    Some(if all_have_luma && consistent {
        0.9
    } else {
        0.6
    })
}

fn focus_stack_score(
    caps: &[CaptureInfo],
    feats: &[Option<&ImageFeatures>],
    cfg: &SeriesConfig,
) -> Option<f32> {
    if caps.len() < 3 {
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
