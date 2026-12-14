//! Optional local corpus evaluator for series grouping quality (`RS-092` / `SA-6`).
//!
//! No photos are committed to the repository. Users can point the ignored test at a local
//! JSON manifest via `RAPIDSELECT_SERIES_CORPUS_MANIFEST=/path/to/manifest.json`.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusManifest {
    pub version: u32,
    pub description: String,
    pub groups: Vec<CorpusGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusGroup {
    pub id: String,
    pub kind: String,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalMetrics {
    pub predicted_groups: usize,
    pub ground_truth_groups: usize,
    pub true_positive_pairs: usize,
    pub false_positive_pairs: usize,
    pub false_negative_pairs: usize,
    pub pair_precision: f32,
    pub pair_recall: f32,
    pub false_merges: usize,
    pub false_splits: usize,
}

fn collect_unordered_pairs(groups: &[Vec<String>]) -> HashSet<(String, String)> {
    let mut pairs = HashSet::new();
    for members in groups {
        let mut unique: Vec<&str> = members.iter().map(String::as_str).collect();
        unique.sort_unstable();
        unique.dedup();
        for i in 0..unique.len() {
            for j in (i + 1)..unique.len() {
                pairs.insert((unique[i].to_string(), unique[j].to_string()));
            }
        }
    }
    pairs
}

/// Evaluates pairwise precision/recall, false merges, and false splits between ground-truth
/// groups and predicted member partitions.
pub fn evaluate_partitions(truth: &[CorpusGroup], predicted: &[Vec<String>]) -> EvalMetrics {
    let truth_vecs: Vec<Vec<String>> = truth.iter().map(|g| g.members.clone()).collect();
    let truth_pairs = collect_unordered_pairs(&truth_vecs);
    let pred_pairs = collect_unordered_pairs(predicted);

    let true_positive_pairs = truth_pairs.intersection(&pred_pairs).count();
    let false_positive_pairs = pred_pairs.difference(&truth_pairs).count();
    let false_negative_pairs = truth_pairs.difference(&pred_pairs).count();

    let pair_precision = if true_positive_pairs + false_positive_pairs == 0 {
        1.0
    } else {
        true_positive_pairs as f32 / (true_positive_pairs + false_positive_pairs) as f32
    };
    let pair_recall = if true_positive_pairs + false_negative_pairs == 0 {
        1.0
    } else {
        true_positive_pairs as f32 / (true_positive_pairs + false_negative_pairs) as f32
    };

    let mut path_to_truth: HashMap<&str, HashSet<usize>> = HashMap::new();
    for (gi, g) in truth.iter().enumerate() {
        for m in &g.members {
            path_to_truth.entry(m.as_str()).or_default().insert(gi);
        }
    }

    let mut path_to_pred: HashMap<&str, HashSet<usize>> = HashMap::new();
    for (pi, members) in predicted.iter().enumerate() {
        for m in members {
            path_to_pred.entry(m.as_str()).or_default().insert(pi);
        }
    }

    // False merge: a predicted group combines members belonging to >= 2 distinct ground-truth groups.
    let mut false_merges = 0usize;
    for members in predicted {
        let mut hit_truth = HashSet::new();
        for m in members {
            if let Some(gis) = path_to_truth.get(m.as_str()) {
                hit_truth.extend(gis.iter().copied());
            }
        }
        if hit_truth.len() >= 2 {
            false_merges += 1;
        }
    }

    // False split: a ground-truth group's members are spread across >= 2 distinct predicted groups.
    let mut false_splits = 0usize;
    for g in truth {
        let mut hit_pred = HashSet::new();
        for m in &g.members {
            if let Some(pis) = path_to_pred.get(m.as_str()) {
                hit_pred.extend(pis.iter().copied());
            }
        }
        if hit_pred.len() >= 2 {
            false_splits += 1;
        }
    }

    EvalMetrics {
        predicted_groups: predicted.len(),
        ground_truth_groups: truth.len(),
        true_positive_pairs,
        false_positive_pairs,
        false_negative_pairs,
        pair_precision,
        pair_recall,
        false_merges,
        false_splits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_partitions_computes_exact_metrics() {
        let truth = vec![
            CorpusGroup {
                id: "g1".to_string(),
                kind: "hdr".to_string(),
                members: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            },
            CorpusGroup {
                id: "g2".to_string(),
                kind: "similar".to_string(),
                members: vec!["d".to_string(), "e".to_string()],
            },
        ];
        let predicted = vec![
            vec!["a".to_string(), "b".to_string()],
            vec!["c".to_string(), "d".to_string(), "e".to_string()],
        ];

        let metrics = evaluate_partitions(&truth, &predicted);
        assert_eq!(metrics.predicted_groups, 2);
        assert_eq!(metrics.ground_truth_groups, 2);
        assert_eq!(metrics.true_positive_pairs, 2);
        assert_eq!(metrics.false_positive_pairs, 2);
        assert_eq!(metrics.false_negative_pairs, 2);
        assert!((metrics.pair_precision - 0.5).abs() < 1e-6);
        assert!((metrics.pair_recall - 0.5).abs() < 1e-6);
        assert_eq!(metrics.false_merges, 1);
        assert_eq!(metrics.false_splits, 1);
    }

    #[test]
    #[ignore = "Requires RAPIDSELECT_SERIES_CORPUS_MANIFEST pointing to local corpus JSON"]
    fn evaluate_external_corpus_manifest() {
        use std::fs;
        use std::path::Path;
        use std::sync::Arc;

        use crate::preview::PreviewCache;
        use crate::series::capture::{CaptureInfo, read_local_capture_info};
        use crate::series::cluster::{cluster_log, time_clusters};
        use crate::series::config::SeriesConfig;
        use crate::series::distance::{DistCache, SeriesItem};
        use crate::series::features::compute_local_features;
        use crate::series::{ActiveSeriesSession, build_all_session_dtos_with_warnings};

        let manifest_path = std::env::var("RAPIDSELECT_SERIES_CORPUS_MANIFEST")
            .expect("Set RAPIDSELECT_SERIES_CORPUS_MANIFEST to a corpus JSON file");
        let raw = fs::read_to_string(&manifest_path).expect("read manifest JSON");
        let manifest: CorpusManifest = serde_json::from_str(&raw).expect("parse manifest JSON");

        let mut unique_paths: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for g in &manifest.groups {
            for p in &g.members {
                if seen.insert(p.clone()) {
                    unique_paths.push(p.clone());
                }
            }
        }

        let preview_cache = PreviewCache::new();
        let mut items: Vec<SeriesItem> = unique_paths
            .into_iter()
            .enumerate()
            .map(|(idx, path)| {
                let p = Path::new(&path);
                let meta = fs::metadata(p).ok();
                let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let modified_ms = meta
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(idx as i64 * 1000);
                let cap = read_local_capture_info(p).unwrap_or(CaptureInfo {
                    t_ms: modified_ms,
                    body_hash: 0,
                    exposure_s: None,
                    f_number: None,
                    iso: None,
                    focal_mm: None,
                    exposure_mode: None,
                    exposure_bias_ev: None,
                });
                let feat = compute_local_features(&preview_cache, &path).map(Arc::new);
                let stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                SeriesItem {
                    shot_id: format!("eval_{idx}"),
                    primary_path: path.clone(),
                    preview_path: path,
                    stem,
                    cap,
                    feat,
                    size_bytes,
                    modified_ms,
                    companion_version: None,
                    confirmed_tags: Vec::new(),
                }
            })
            .collect();

        let cfg = SeriesConfig::default();
        let clusters = time_clusters(&mut items, &cfg);
        let mut logs = HashMap::new();
        let mut dist_caches = HashMap::new();
        for (ci, range) in clusters.iter().enumerate() {
            if range.len() < 2 {
                continue;
            }
            let mut dc = DistCache::default();
            let log = cluster_log(&items, range.clone(), &cfg, &mut dc);
            logs.insert(ci, log);
            dist_caches.insert(ci, dc);
        }

        let session = ActiveSeriesSession {
            generation: 1,
            config_revision: 0,
            items,
            clusters,
            logs,
            dist_caches,
            forced_splits: HashSet::new(),
            forced_merges: HashSet::new(),
            completed: true,
        };

        let (dtos, warnings) = build_all_session_dtos_with_warnings(&session, &cfg);
        let predicted: Vec<Vec<String>> = dtos.into_iter().map(|d| d.members).collect();
        let metrics = evaluate_partitions(&manifest.groups, &predicted);
        println!("Corpus: {} (v{})", manifest.description, manifest.version);
        println!("Metrics: {metrics:?}");
        if !warnings.is_empty() {
            println!("Warnings: {warnings:?}");
        }
    }
}
