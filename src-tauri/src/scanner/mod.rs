pub mod pairing;

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::sidecar::{ImageFlag, SidecarSummary, load_sidecar_summary};

pub const RAW_EXTENSIONS: &[&str] = &[
    "arw", "cr2", "cr3", "nef", "nrw", "raf", "orf", "rw2", "dng", "pef", "srw", "3fr", "iiq",
    "rwl", "erf", "mrw", "dcr",
];

pub const STANDARD_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "tif", "tiff"];

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum MediaKind {
    Raw,
    Standard,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ViewMode {
    SmartPair,
    RawOnly,
    JpgOnly,
    AllSeparate,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SortBy {
    NameAsc,
    NameDesc,
    DateAsc,
    DateDesc,
    SizeDesc,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MediaFile {
    pub path: String,
    pub file_name: String,
    pub stem: String,
    pub ext: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub modified_ms: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Shot {
    pub id: String,
    pub stem: String,
    pub display_name: String,
    pub primary_path: String,
    pub preview_path: String,
    pub raw_file: Option<MediaFile>,
    pub jpg_file: Option<MediaFile>,
    pub is_pair: bool,
    pub flag: Option<ImageFlag>,
    pub rating: u8,
    pub color_label: Option<String>,
    pub has_edits: bool,
    pub modified_ms: i64,
    pub size_bytes: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FolderScanResult {
    pub folder_path: String,
    pub files: Vec<MediaFile>,
    pub sidecars: std::collections::HashMap<String, SidecarSummary>,
}

pub(crate) fn cmp_ignore_ascii_case(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

pub fn classify_extension(ext: &str) -> Option<MediaKind> {
    let lower = ext.to_ascii_lowercase();
    if RAW_EXTENSIONS.contains(&lower.as_str()) {
        Some(MediaKind::Raw)
    } else if STANDARD_EXTENSIONS.contains(&lower.as_str()) {
        Some(MediaKind::Standard)
    } else {
        None
    }
}

fn read_media_entry(entry: fs::DirEntry) -> Option<MediaFile> {
    let path = entry.path();
    let file_name = path.file_name()?.to_string_lossy().into_owned();
    if file_name.starts_with('.') {
        return None;
    }
    let ext_raw = path.extension()?.to_string_lossy().into_owned();
    let kind = classify_extension(&ext_raw)?;
    let stem = path.file_stem()?.to_string_lossy().into_owned();

    let meta = entry.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }

    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    Some(MediaFile {
        path: path.to_string_lossy().into_owned(),
        file_name,
        stem,
        ext: ext_raw.to_ascii_uppercase(),
        kind,
        size_bytes: meta.len(),
        modified_ms,
    })
}

const MAX_SCAN_DEPTH: usize = 32;

fn collect_dir_entries(
    dir: &Path,
    recursive: bool,
    depth: usize,
    out: &mut Vec<fs::DirEntry>,
) -> Result<()> {
    let rd =
        fs::read_dir(dir).with_context(|| format!("Failed to read folder {}", dir.display()))?;

    for entry in rd.flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && s.starts_with('.')
        {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if recursive && depth < MAX_SCAN_DEPTH {
                let _ = collect_dir_entries(&entry.path(), true, depth + 1, out);
            }
        } else if ft.is_file() {
            out.push(entry);
        }
    }
    Ok(())
}

/// Scans a folder (optionally including subfolders) for supported RAW & Standard image files
/// and loads existing `.rrdata` summaries in parallel.
pub fn scan_folder(folder_path: &Path, recursive: bool) -> Result<FolderScanResult> {
    let mut entries = Vec::new();
    collect_dir_entries(folder_path, recursive, 0, &mut entries)?;

    let mut files: Vec<MediaFile> = entries
        .into_par_iter()
        .filter_map(read_media_entry)
        .collect();

    files.sort_by(|a, b| cmp_ignore_ascii_case(&a.path, &b.path));

    let sidecars = files
        .par_iter()
        .map(|f| {
            let summary = load_sidecar_summary(Path::new(&f.path));
            (f.path.clone(), summary)
        })
        .collect();

    Ok(FolderScanResult {
        folder_path: folder_path.to_string_lossy().into_owned(),
        files,
        sidecars,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidecar::ImageFlag;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn scan_folder_respects_recursive_skips_hidden_and_loads_rrdata() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_scanner_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let sub = dir.join("day2");
        let hidden_dir = dir.join(".trash");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&hidden_dir).unwrap();

        let root_raw = dir.join("DSC0001.ARW");
        fs::write(&root_raw, b"raw").unwrap();
        fs::write(
            dir.join("DSC0001.ARW.rrdata"),
            r#"{"version":1,"flag":"pick","rating":4,"tags":["color:red"],"adjustments":{"exposure":0.5}}"#,
        )
        .unwrap();
        fs::write(dir.join(".hidden.jpg"), b"hidden").unwrap();
        fs::write(dir.join("readme.txt"), b"ignore").unwrap();
        fs::write(sub.join("DSC0002.JPG"), b"jpg").unwrap();
        fs::write(hidden_dir.join("DSC0003.JPG"), b"ignored").unwrap();

        let flat = scan_folder(&dir, false).unwrap();
        assert_eq!(flat.files.len(), 1);
        assert_eq!(flat.files[0].file_name, "DSC0001.ARW");
        assert_eq!(flat.files[0].kind, MediaKind::Raw);
        let summary = flat.sidecars.get(&flat.files[0].path).unwrap();
        assert_eq!(summary.flag, Some(ImageFlag::Pick));
        assert_eq!(summary.rating, 4);
        assert_eq!(summary.color_label.as_deref(), Some("red"));
        assert!(summary.has_edits);

        let deep = scan_folder(&dir, true).unwrap();
        let names: Vec<&str> = deep.files.iter().map(|f| f.file_name.as_str()).collect();
        assert_eq!(names, vec!["DSC0002.JPG", "DSC0001.ARW"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
