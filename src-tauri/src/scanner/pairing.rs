use std::collections::{BTreeMap, HashMap};

use crate::scanner::{MediaFile, MediaKind, Shot, SortBy, ViewMode, cmp_ignore_ascii_case};
use crate::sidecar::SidecarSummary;

pub(crate) fn jpg_priority(ext: &str) -> u8 {
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => 0,
        "webp" => 1,
        "png" => 2,
        _ => 3,
    }
}

fn build_single_shot(file: &MediaFile, sidecars: &HashMap<String, SidecarSummary>) -> Shot {
    let summary = sidecars.get(&file.path).cloned().unwrap_or_default();
    let (raw_file, jpg_file, raw_summary, jpg_summary) = match file.kind {
        MediaKind::Raw => (Some(file.clone()), None, Some(summary.clone()), None),
        MediaKind::Standard => (None, Some(file.clone()), None, Some(summary.clone())),
    };

    Shot {
        id: file.path.clone(),
        stem: file.stem.clone(),
        display_name: file.file_name.clone(),
        primary_path: file.path.clone(),
        preview_path: file.path.clone(),
        raw_file,
        jpg_file,
        is_pair: false,
        flag: summary.flag,
        rating: summary.rating,
        color_label: summary.color_label,
        has_edits: summary.has_edits,
        raw_summary,
        jpg_summary,
        modified_ms: file.modified_ms,
        size_bytes: file.size_bytes,
    }
}

/// Projects raw folder files into logical `Shot` items according to the active `ViewMode` and `SortBy`.
pub fn build_shots(
    files: &[MediaFile],
    sidecars: &HashMap<String, SidecarSummary>,
    mode: ViewMode,
    sort_by: SortBy,
) -> Vec<Shot> {
    let mut shots = match mode {
        ViewMode::AllSeparate => files
            .iter()
            .map(|f| build_single_shot(f, sidecars))
            .collect(),
        ViewMode::RawOnly => files
            .iter()
            .filter(|f| f.kind == MediaKind::Raw)
            .map(|f| build_single_shot(f, sidecars))
            .collect(),
        ViewMode::JpgOnly => files
            .iter()
            .filter(|f| f.kind == MediaKind::Standard)
            .map(|f| build_single_shot(f, sidecars))
            .collect(),
        ViewMode::SmartPair => build_smart_pairs(files, sidecars),
    };

    sort_shots(&mut shots, sort_by);
    shots
}

type PairGroup<'a> = (Vec<&'a MediaFile>, Vec<&'a MediaFile>);

fn build_smart_pairs(files: &[MediaFile], sidecars: &HashMap<String, SidecarSummary>) -> Vec<Shot> {
    // Group by (parent directory, stem) using case-sensitive keys on Unix so case-distinct
    // directories (/root/A vs /root/a) or filenames (IMG.ARW vs img.JPG) never co-pair or co-delete!
    let mut grouped: BTreeMap<(String, String), PairGroup<'_>> = BTreeMap::new();

    for file in files {
        let parent_raw = std::path::Path::new(&file.path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        #[cfg(windows)]
        let key = (
            parent_raw.to_ascii_lowercase(),
            file.stem.to_ascii_lowercase(),
        );
        #[cfg(not(windows))]
        let key = (parent_raw, file.stem.clone());
        let entry = grouped.entry(key).or_default();
        match file.kind {
            MediaKind::Raw => entry.0.push(file),
            MediaKind::Standard => entry.1.push(file),
        }
    }

    let mut shots = Vec::with_capacity(grouped.len());

    for (_key, (mut raws, mut stds)) in grouped {
        stds.sort_by_key(|f| jpg_priority(&f.ext));
        raws.sort_by(|a, b| a.ext.cmp(&b.ext));

        if raws.is_empty() {
            for std_file in stds {
                shots.push(build_single_shot(std_file, sidecars));
            }
            continue;
        }

        // Pair primary RAW with best companion JPG (if available)
        let primary_raw = raws[0];
        let companion_jpg = stds.first().copied();

        if let Some(jpg) = companion_jpg {
            let raw_summary = sidecars.get(&primary_raw.path).cloned().unwrap_or_default();
            let jpg_summary = sidecars.get(&jpg.path).cloned().unwrap_or_default();

            // Primary source of truth is RAW sidecar; fall back to JPG summary only if RAW has no culling info yet
            let flag = raw_summary.flag.or(jpg_summary.flag);
            let rating = if raw_summary.rating > 0 {
                raw_summary.rating
            } else {
                jpg_summary.rating
            };
            let color_label = raw_summary
                .color_label
                .clone()
                .or_else(|| jpg_summary.color_label.clone());
            let has_edits = raw_summary.has_edits || jpg_summary.has_edits;

            shots.push(Shot {
                id: format!("pair::{}", primary_raw.path),
                stem: primary_raw.stem.clone(),
                display_name: primary_raw.file_name.clone(),
                primary_path: primary_raw.path.clone(),
                preview_path: jpg.path.clone(),
                raw_file: Some(primary_raw.clone()),
                jpg_file: Some(jpg.clone()),
                is_pair: true,
                flag,
                rating,
                color_label,
                has_edits,
                raw_summary: Some(raw_summary),
                jpg_summary: Some(jpg_summary),
                modified_ms: primary_raw.modified_ms,
                size_bytes: primary_raw.size_bytes + jpg.size_bytes,
            });

            // Keep any additional unpaired RAW/Standard variants with the same stem visible
            for extra_raw in raws.into_iter().skip(1) {
                shots.push(build_single_shot(extra_raw, sidecars));
            }
            for extra_std in stds.into_iter().skip(1) {
                shots.push(build_single_shot(extra_std, sidecars));
            }
        } else {
            for raw in raws {
                shots.push(build_single_shot(raw, sidecars));
            }
        }
    }

    shots
}

pub(crate) fn sort_shots(shots: &mut [Shot], sort_by: SortBy) {
    match sort_by {
        SortBy::NameAsc => {
            shots.sort_by(|a, b| cmp_ignore_ascii_case(&a.display_name, &b.display_name))
        }
        SortBy::NameDesc => {
            shots.sort_by(|a, b| cmp_ignore_ascii_case(&b.display_name, &a.display_name))
        }
        SortBy::DateAsc => shots.sort_by(|a, b| {
            a.modified_ms
                .cmp(&b.modified_ms)
                .then_with(|| a.display_name.cmp(&b.display_name))
        }),
        SortBy::DateDesc => shots.sort_by(|a, b| {
            b.modified_ms
                .cmp(&a.modified_ms)
                .then_with(|| a.display_name.cmp(&b.display_name))
        }),
        SortBy::SizeDesc => shots.sort_by(|a, b| {
            b.size_bytes
                .cmp(&a.size_bytes)
                .then_with(|| a.display_name.cmp(&b.display_name))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidecar::ImageFlag;

    fn mf(name: &str, ext: &str, kind: MediaKind, size: u64, mtime: i64) -> MediaFile {
        let stem = name.to_string();
        let file_name = format!("{name}.{ext}");
        MediaFile {
            path: format!("/shoot/{file_name}"),
            file_name,
            stem,
            ext: ext.to_ascii_uppercase(),
            kind,
            size_bytes: size,
            modified_ms: mtime,
        }
    }

    #[test]
    fn smart_pair_combines_same_stem_raw_and_jpg_with_mixed_extension_case() {
        let files = vec![
            mf("DSC0010", "ARW", MediaKind::Raw, 40_000_000, 100),
            mf("DSC0010", "jpg", MediaKind::Standard, 6_000_000, 100),
            mf("DSC0011", "ARW", MediaKind::Raw, 42_000_000, 200),
            mf("DSC0012", "JPG", MediaKind::Standard, 5_000_000, 300),
        ];
        let mut sidecars = HashMap::new();
        sidecars.insert(
            "/shoot/DSC0010.ARW".to_string(),
            SidecarSummary {
                flag: Some(ImageFlag::Pick),
                rating: 4,
                color_label: Some("green".to_string()),
                has_edits: false,
                series_tags: Vec::new(),
            },
        );

        let paired = build_shots(&files, &sidecars, ViewMode::SmartPair, SortBy::NameAsc);
        assert_eq!(paired.len(), 3);

        let first = &paired[0];
        assert!(first.is_pair);
        assert_eq!(first.primary_path, "/shoot/DSC0010.ARW");
        assert_eq!(first.preview_path, "/shoot/DSC0010.jpg");
        assert_eq!(first.flag, Some(ImageFlag::Pick));
        assert_eq!(first.rating, 4);
        assert_eq!(first.color_label.as_deref(), Some("green"));

        // RawOnly
        let raw_only = build_shots(&files, &sidecars, ViewMode::RawOnly, SortBy::NameAsc);
        assert_eq!(raw_only.len(), 2);
        assert!(raw_only.iter().all(|s| !s.is_pair && s.raw_file.is_some()));

        // JpgOnly
        let jpg_only = build_shots(&files, &sidecars, ViewMode::JpgOnly, SortBy::NameAsc);
        assert_eq!(jpg_only.len(), 2);
        assert!(jpg_only.iter().all(|s| !s.is_pair && s.jpg_file.is_some()));

        // AllSeparate
        let all = build_shots(&files, &sidecars, ViewMode::AllSeparate, SortBy::NameAsc);
        assert_eq!(all.len(), 4);
    }

    #[cfg(not(windows))]
    #[test]
    fn smart_pair_keeps_case_distinct_parents_and_stems_separate_on_unix() {
        let mut raw_upper_dir = mf("IMG", "ARW", MediaKind::Raw, 40_000_000, 100);
        raw_upper_dir.path = "/root/A/IMG.ARW".to_string();
        let mut jpg_lower_dir = mf("IMG", "JPG", MediaKind::Standard, 5_000_000, 100);
        jpg_lower_dir.path = "/root/a/IMG.JPG".to_string();

        let dir_shots = build_shots(
            &[raw_upper_dir, jpg_lower_dir],
            &HashMap::new(),
            ViewMode::SmartPair,
            SortBy::NameAsc,
        );
        assert_eq!(dir_shots.len(), 2);
        assert!(dir_shots.iter().all(|s| !s.is_pair));

        let stem_shots = build_shots(
            &[
                mf("DSC0010", "ARW", MediaKind::Raw, 40_000_000, 100),
                mf("dsc0010", "jpg", MediaKind::Standard, 5_000_000, 100),
            ],
            &HashMap::new(),
            ViewMode::SmartPair,
            SortBy::NameAsc,
        );
        assert_eq!(stem_shots.len(), 2);
        assert!(stem_shots.iter().all(|s| !s.is_pair));
    }

    #[test]
    fn smart_pair_prefers_jpg_over_png_for_preview() {
        let files = vec![
            mf("IMG_01", "CR3", MediaKind::Raw, 30_000_000, 100),
            mf("IMG_01", "png", MediaKind::Standard, 12_000_000, 100),
            mf("IMG_01", "JPG", MediaKind::Standard, 5_000_000, 100),
        ];
        let shots = build_shots(
            &files,
            &HashMap::new(),
            ViewMode::SmartPair,
            SortBy::NameAsc,
        );
        assert_eq!(shots.len(), 2); // Pair (CR3+JPG) + extra PNG
        let pair = shots.iter().find(|s| s.is_pair).unwrap();
        assert_eq!(pair.primary_path, "/shoot/IMG_01.CR3");
        assert_eq!(pair.preview_path, "/shoot/IMG_01.JPG");
    }

    #[test]
    fn smart_pair_does_not_mix_different_subfolders() {
        let mut raw_day1 = mf("IMG_001", "ARW", MediaKind::Raw, 40_000_000, 100);
        raw_day1.path = "/shoot/day1/IMG_001.ARW".to_string();
        let mut jpg_day2 = mf("IMG_001", "JPG", MediaKind::Standard, 5_000_000, 200);
        jpg_day2.path = "/shoot/day2/IMG_001.JPG".to_string();

        let shots = build_shots(
            &[raw_day1, jpg_day2],
            &HashMap::new(),
            ViewMode::SmartPair,
            SortBy::NameAsc,
        );
        assert_eq!(shots.len(), 2);
        assert!(shots.iter().all(|s| !s.is_pair));
    }

    #[test]
    fn smart_pair_preserves_per_file_summaries_and_reflects_jpg_edits() {
        let files = vec![
            mf("DSC0050", "ARW", MediaKind::Raw, 40_000_000, 100),
            mf("DSC0050", "JPG", MediaKind::Standard, 5_000_000, 100),
            mf("DSC0051", "ARW", MediaKind::Raw, 41_000_000, 200),
            mf("DSC0052", "JPG", MediaKind::Standard, 6_000_000, 300),
        ];

        let raw_meta = SidecarSummary {
            flag: Some(ImageFlag::Pick),
            rating: 4,
            color_label: Some("green".to_string()),
            has_edits: false,
            series_tags: vec!["series:hdr:20260101-000000-000-1111".to_string()],
        };
        let jpg_meta = SidecarSummary {
            flag: Some(ImageFlag::Reject),
            rating: 2,
            color_label: Some("red".to_string()),
            has_edits: true,
            series_tags: Vec::new(),
        };

        let mut sidecars = HashMap::new();
        sidecars.insert("/shoot/DSC0050.ARW".to_string(), raw_meta.clone());
        sidecars.insert("/shoot/DSC0050.JPG".to_string(), jpg_meta.clone());
        sidecars.insert("/shoot/DSC0051.ARW".to_string(), raw_meta.clone());
        sidecars.insert("/shoot/DSC0052.JPG".to_string(), jpg_meta.clone());

        let shots = build_shots(&files, &sidecars, ViewMode::SmartPair, SortBy::NameAsc);
        assert_eq!(shots.len(), 3);

        let pair = &shots[0];
        assert!(pair.is_pair);
        assert!(
            pair.has_edits,
            "paired shot has_edits must reflect JPG edits when RAW has none"
        );
        assert_eq!(pair.flag, Some(ImageFlag::Pick));
        assert_eq!(pair.rating, 4);
        assert_eq!(pair.color_label.as_deref(), Some("green"));
        assert_eq!(pair.raw_summary.as_ref(), Some(&raw_meta));
        assert_eq!(pair.jpg_summary.as_ref(), Some(&jpg_meta));

        let single_raw = &shots[1];
        assert!(!single_raw.is_pair);
        assert_eq!(single_raw.raw_summary.as_ref(), Some(&raw_meta));
        assert!(single_raw.jpg_summary.is_none());

        let single_jpg = &shots[2];
        assert!(!single_jpg.is_pair);
        assert!(single_jpg.raw_summary.is_none());
        assert_eq!(single_jpg.jpg_summary.as_ref(), Some(&jpg_meta));
    }
}
