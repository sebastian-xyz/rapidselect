//! Time-cluster splitting, O(n log n) heap-accelerated temporally-constrained average-linkage
//! clustering with outlier bridging, O(n) cut replay, and exact boundary explanation.

use serde::Serialize;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::Range;

use super::config::SeriesConfig;
use super::distance::{DistCache, SeriesItem, gap_s, hard_settings_veto, settings_term, time_term};

/// Reason why a series ends at its right boundary (used for Filmstrip tooltips).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SeriesBoundary {
    TimeGap { seconds: f32 },
    Distance { height: f32 },
}

/// Phase A: sort items by `(body_hash, t_ms, primary_path)` and split on body change or gap > `max_gap_s`.
pub fn time_clusters(items: &mut [SeriesItem], cfg: &SeriesConfig) -> Vec<Range<usize>> {
    items.sort_by(|a, b| {
        (a.cap.body_hash, a.cap.t_ms, &a.primary_path).cmp(&(
            b.cap.body_hash,
            b.cap.t_ms,
            &b.primary_path,
        ))
    });
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..items.len() {
        let (a, b) = (&items[i - 1].cap, &items[i].cap);
        if a.body_hash != b.body_hash || gap_s(a, b) > cfg.max_gap_s {
            out.push(start..i);
            start = i;
        }
    }
    if !items.is_empty() {
        out.push(start..items.len());
    }
    out
}

/// One recorded merge step in the dendrogram: merges the boundary between `left_last` and
/// `right_first` at distance `height`. Any indices strictly between them become outliers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MergeStep {
    pub left_last: usize,
    pub right_first: usize,
    pub height: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSeries {
    pub members: Vec<usize>,
    pub outliers: Vec<usize>,
}

struct SegNode {
    start: usize,
    end: usize,
    members: Vec<usize>,
    prev: Option<usize>,
    next: Option<usize>,
    alive: bool,
    version: u32,
}

impl SegNode {
    fn span_len(&self) -> usize {
        self.end - self.start
    }
}

#[derive(Clone, Copy)]
struct HeapCand {
    height: f32,
    left: usize,
    right: usize,
    left_ver: u32,
    right_ver: u32,
}

impl PartialEq for HeapCand {
    fn eq(&self, other: &Self) -> bool {
        self.height.to_bits() == other.height.to_bits()
            && self.left == other.left
            && self.right == other.right
    }
}

impl Eq for HeapCand {}

impl PartialOrd for HeapCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapCand {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by height, deterministic tie-breaking by (left, right)
        other
            .height
            .total_cmp(&self.height)
            .then_with(|| other.left.cmp(&self.left))
            .then_with(|| other.right.cmp(&self.right))
    }
}

/// Evenly picks up to `m` member indices, always preserving the boundary element.
fn sample_members(members: &[usize], m: usize, from_end: bool) -> Vec<usize> {
    if m == 0 || members.is_empty() {
        return Vec::new();
    }
    if members.len() <= m {
        let mut v = members.to_vec();
        if from_end {
            v.reverse();
        }
        return v;
    }
    if m == 1 {
        return vec![if from_end {
            *members.last().unwrap()
        } else {
            members[0]
        }];
    }
    let step = (members.len() - 1) as f32 / (m - 1) as f32;
    let mut s: Vec<usize> = (0..m)
        .map(|k| members[((k as f32) * step).round() as usize])
        .collect();
    if from_end {
        s.reverse();
    }
    s
}

/// Average linkage across evenly sampled pairs plus boundary terms (time & camera settings),
/// guarded by physical veto gates (orientation flip, >25% zoom jump, AutoBracket mode transition,
/// and visual mismatch ceiling) plus boundary-aware linkage for wide-EV HDR brackets.
fn linkage(
    items: &[SeriesItem],
    left_members: &[usize],
    right_members: &[usize],
    cfg: &SeriesConfig,
    cache: &mut DistCache,
) -> Option<f32> {
    if left_members.is_empty() || right_members.is_empty() {
        return None;
    }
    let last = *left_members.last()?;
    let first = right_members[0];
    if items[last].feat.is_none() || items[first].feat.is_none() {
        return None;
    }

    // Physical veto: never merge orientation flips or large zoom jumps into the same series
    if hard_settings_veto(&items[last], &items[first]) {
        return None;
    }

    // Separate explicit camera AutoBracket bursts from immediately adjacent non-bracketed shots
    let left_mode = items[last].cap.exposure_mode;
    let right_mode = items[first].cap.exposure_mode;
    if let (Some(lm), Some(rm)) = (left_mode, right_mode)
        && (items[last].cap.is_auto_bracket() != items[first].cap.is_auto_bracket())
        && lm != rm
    {
        return None;
    }

    let boundary = cache.pair(items, last, first, cfg);
    let boundary_shift = boundary.shift.0.abs().max(boundary.shift.1.abs());
    let both_aeb = items[last].cap.is_auto_bracket() && items[first].cap.is_auto_bracket();
    let is_hdr_link = items[last].cap.same_lens_settings(&items[first].cap)
        && boundary_shift <= 0.10
        && (both_aeb
            || items[last]
                .cap
                .relative_ev_diff(&items[first].cap)
                .is_some_and(|d| d.abs() >= 0.6));

    // Visual veto: prevent time=0 + settings=0 from subsidizing genuinely unrelated objects
    let visual_veto = if is_hdr_link { 0.68 } else { 0.48 };
    if boundary.visual > visual_veto {
        return None;
    }

    let sa = sample_members(left_members, cfg.linkage_sample.max(1), true);
    let sb = sample_members(right_members, cfg.linkage_sample.max(1), false);
    let mut sum_content = 0.0f32;
    let mut sum_visual = 0.0f32;
    let mut min_content = f32::INFINITY;
    let mut pairs = 0u32;
    for &i in &sa {
        if items[i].feat.is_none() {
            continue;
        }
        for &j in &sb {
            if items[j].feat.is_none() {
                continue;
            }
            let p = cache.pair(items, i, j, cfg);
            let c = cache.content(items, i, j, cfg);
            sum_content += c;
            sum_visual += p.visual;
            if c < min_content {
                min_content = c;
            }
            pairs += 1;
        }
    }
    if pairs == 0 {
        return None;
    }

    let avg_visual = sum_visual / (pairs as f32);
    if !is_hdr_link && avg_visual > 0.52 {
        return None;
    }

    // For HDR exposure brackets (e.g. 5-shot -4..+4 EV), extreme end pairs can have minimal
    // overlapping dynamic range; lean on the adjacent boundary pair so valid brackets stay whole.
    let content = if is_hdr_link {
        let boundary_content = cache.content(items, last, first, cfg);
        0.70 * boundary_content + 0.30 * min_content.min(boundary_content)
    } else {
        sum_content / (pairs as f32)
    };

    let w = &cfg.weights;
    let h = (w.visual + w.color) * content
        + w.time * time_term(&items[last].cap, &items[first].cap, cfg)
        + w.settings * settings_term(&items[last], &items[first]);
    h.is_finite().then_some(h)
}

/// Counts total spanned frames strictly between `left` and `right` in the active doubly-linked chain.
/// Returns `None` if `right` is not reachable to the right of `left`.
fn skipped_between(
    nodes: &[SegNode],
    left: usize,
    right: usize,
    max_skip: usize,
) -> Option<(usize, bool)> {
    let mut cur = nodes[left].next;
    let mut skipped = 0usize;
    let mut bridge = false;
    while let Some(id) = cur {
        if id == right {
            return Some((skipped, bridge));
        }
        skipped += nodes[id].span_len();
        if skipped > max_skip {
            return None;
        }
        bridge = true;
        cur = nodes[id].next;
    }
    None
}

fn push_pairs_from_left(
    nodes: &[SegNode],
    left: usize,
    max_skip: usize,
    items: &[SeriesItem],
    cfg: &SeriesConfig,
    cache: &mut DistCache,
    heap: &mut BinaryHeap<HeapCand>,
) {
    let mut cur = nodes[left].next;
    let mut skipped = 0usize;
    let mut bridge = false;
    while let Some(right) = cur {
        if let Some(base_h) = linkage(
            items,
            &nodes[left].members,
            &nodes[right].members,
            cfg,
            cache,
        ) {
            let h = base_h + if bridge { cfg.bridge_penalty } else { 0.0 };
            if h <= 1.0 {
                heap.push(HeapCand {
                    height: h,
                    left,
                    right,
                    left_ver: nodes[left].version,
                    right_ver: nodes[right].version,
                });
            }
        }
        skipped += nodes[right].span_len();
        if skipped > max_skip {
            break;
        }
        bridge = true;
        cur = nodes[right].next;
    }
}

/// Computes the complete merge log for one time cluster using a versioned min-heap over
/// adjacent (and patience-bridged) segments.
pub fn cluster_log(
    items: &[SeriesItem],
    range: Range<usize>,
    cfg: &SeriesConfig,
    cache: &mut DistCache,
) -> Vec<MergeStep> {
    let n = range.len();
    if n < 2 {
        return Vec::new();
    }

    let max_skip = cfg.patience.saturating_sub(1);
    let mut nodes: Vec<SegNode> = range
        .enumerate()
        .map(|(local_idx, item_idx)| SegNode {
            start: item_idx,
            end: item_idx + 1,
            members: vec![item_idx],
            prev: local_idx.checked_sub(1),
            next: if local_idx + 1 < n {
                Some(local_idx + 1)
            } else {
                None
            },
            alive: true,
            version: 0,
        })
        .collect();

    let mut heap = BinaryHeap::with_capacity(n * (max_skip + 1));
    for left in 0..n {
        push_pairs_from_left(&nodes, left, max_skip, items, cfg, cache, &mut heap);
    }

    let mut log = Vec::with_capacity(n.saturating_sub(1));

    while let Some(cand) = heap.pop() {
        if cand.height > 1.0 {
            break;
        }
        if !nodes[cand.left].alive
            || !nodes[cand.right].alive
            || nodes[cand.left].version != cand.left_ver
            || nodes[cand.right].version != cand.right_ver
        {
            continue;
        }
        // Re-verify reachability & patience budget after intermediate merges
        let Some((_skipped, _bridge)) = skipped_between(&nodes, cand.left, cand.right, max_skip)
        else {
            continue;
        };

        let left_last = *nodes[cand.left].members.last().unwrap();
        let right_first = nodes[cand.right].members[0];
        log.push(MergeStep {
            left_last,
            right_first,
            height: cand.height,
        });

        // Mark intermediate bridged segments & right segment as absorbed into `cand.left`
        let mut mid = nodes[cand.left].next;
        while let Some(id) = mid {
            let next_id = nodes[id].next;
            nodes[id].alive = false;
            if id == cand.right {
                break;
            }
            mid = next_id;
        }

        let right_end = nodes[cand.right].end;
        let right_next = nodes[cand.right].next;
        let right_members = std::mem::take(&mut nodes[cand.right].members);

        nodes[cand.left].end = right_end;
        nodes[cand.left].members.extend(right_members);
        nodes[cand.left].next = right_next;
        nodes[cand.left].version = nodes[cand.left].version.wrapping_add(1);

        if let Some(rn) = right_next {
            nodes[rn].prev = Some(cand.left);
        }

        // Re-evaluate pairs starting at `cand.left` going right
        push_pairs_from_left(&nodes, cand.left, max_skip, items, cfg, cache, &mut heap);

        // Re-evaluate pairs from segments to the left of `cand.left` that can reach `cand.left` or bridge over it
        let mut left_walk = nodes[cand.left].prev;
        let mut acc_skip = 0usize;
        while let Some(pred) = left_walk {
            push_pairs_from_left(&nodes, pred, max_skip, items, cfg, cache, &mut heap);
            acc_skip += nodes[pred].span_len();
            if acc_skip > max_skip {
                break;
            }
            left_walk = nodes[pred].prev;
        }
    }

    log
}

/// Replays a merge log up to the first step with `height > cut_threshold` in O(n) time.
pub fn cut(range: Range<usize>, log: &[MergeStep], cut_threshold: f32) -> Vec<RawSeries> {
    let (base, n) = (range.start, range.len());
    if n == 0 {
        return Vec::new();
    }
    let mut open = vec![false; n.saturating_sub(1)];
    let mut outlier = vec![false; n];

    for m in log {
        if m.height > cut_threshold {
            break;
        }
        let l = m.left_last.saturating_sub(base);
        let r = m.right_first.saturating_sub(base);
        if l < r && r < n {
            for slot in &mut open[l..r] {
                *slot = true;
            }
            for slot in &mut outlier[l + 1..r] {
                *slot = true;
            }
        }
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    for k in 0..n {
        if k == n - 1 || !open.get(k).copied().unwrap_or(false) {
            let mut members = Vec::new();
            let mut outliers = Vec::new();
            for (i, &is_out) in outlier.iter().enumerate().take(k + 1).skip(start) {
                if is_out {
                    outliers.push(i + base);
                } else {
                    members.push(i + base);
                }
            }
            out.push(RawSeries { members, outliers });
            start = k + 1;
        }
    }
    out
}

/// Explains why `series_list[idx]` stopped before the following series or next time cluster.
pub fn next_boundary_for(
    items: &[SeriesItem],
    log: &[MergeStep],
    series_list: &[RawSeries],
    idx: usize,
    next_cluster_first_item: Option<usize>,
) -> Option<SeriesBoundary> {
    let cur = series_list.get(idx)?;
    let cur_last = *cur.members.last()?;

    if let Some(next_s) = series_list.get(idx + 1) {
        let next_first = *next_s.members.first()?;
        // Find the first merge step bridging across this exact boundary
        if let Some(step) = log
            .iter()
            .find(|m| m.left_last <= cur_last && m.right_first >= next_first)
        {
            return Some(SeriesBoundary::Distance {
                height: step.height,
            });
        }
        return Some(SeriesBoundary::Distance { height: 1.0 });
    }

    if let Some(next_item_idx) = next_cluster_first_item {
        let a = &items[cur_last].cap;
        let b = &items[next_item_idx].cap;
        if a.body_hash == b.body_hash {
            return Some(SeriesBoundary::TimeGap {
                seconds: gap_s(a, b).max(0.0),
            });
        }
    }

    None
}
