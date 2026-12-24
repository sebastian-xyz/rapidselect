pub mod pairing;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::path_utils::path_to_utf8_strict;
use crate::sidecar::rrdata::try_load_sidecar_summary;
use crate::sidecar::{ImageFlag, SidecarSummary};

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
    #[serde(default)]
    pub raw_summary: Option<SidecarSummary>,
    #[serde(default)]
    pub jpg_summary: Option<SidecarSummary>,
    pub modified_ms: i64,
    pub size_bytes: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FolderScanResult {
    pub folder_path: String,
    pub files: Vec<MediaFile>,
    pub sidecars: HashMap<String, SidecarSummary>,
    #[serde(default)]
    pub warnings: Vec<String>,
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
    let path_str = path.to_str()?.to_owned();
    let file_name = path.file_name()?.to_str()?.to_owned();
    if file_name.starts_with('.') {
        return None;
    }
    let ext_raw = path.extension()?.to_str()?;
    let kind = classify_extension(ext_raw)?;
    let stem = path.file_stem()?.to_str()?.to_owned();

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
        path: path_str,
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
    warnings: &mut Vec<String>,
) -> Result<()> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if depth == 0 => {
            return Err(e).with_context(|| format!("Failed to read folder {}", dir.display()));
        }
        Err(e) => {
            warnings.push(format!(
                "Skipped unreadable subfolder {}: {e}",
                dir.display()
            ));
            return Ok(());
        }
    };

    for entry_res in rd {
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                warnings.push(format!(
                    "Failed to read directory entry in {}: {e}",
                    dir.display()
                ));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            warnings.push(format!(
                "Skipped non-UTF-8 path: {}",
                entry.path().display()
            ));
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.to_str().is_none() {
            warnings.push(format!("Skipped non-UTF-8 path: {}", path.display()));
            continue;
        }
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) => {
                warnings.push(format!("Failed to inspect entry {}: {e}", path.display()));
                continue;
            }
        };
        if ft.is_dir() {
            if recursive {
                if depth < MAX_SCAN_DEPTH {
                    collect_dir_entries(&path, true, depth + 1, out, warnings)?;
                } else {
                    warnings.push(format!(
                        "Skipped subfolder beyond maximum scan depth ({MAX_SCAN_DEPTH}): {}",
                        path.display()
                    ));
                }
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
    let folder_path_str = match path_to_utf8_strict(folder_path) {
        Ok(s) => s,
        Err(e) => bail!("{e}"),
    };

    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    collect_dir_entries(folder_path, recursive, 0, &mut entries, &mut warnings)?;

    let mut files: Vec<MediaFile> = entries
        .into_par_iter()
        .filter_map(read_media_entry)
        .collect();

    files.sort_by(|a, b| cmp_ignore_ascii_case(&a.path, &b.path));

    let sidecar_results: Vec<(String, SidecarSummary, Option<String>)> = files
        .par_iter()
        .map(|f| match try_load_sidecar_summary(Path::new(&f.path)) {
            Ok(summary) => (f.path.clone(), summary, None),
            Err(e) => (
                f.path.clone(),
                SidecarSummary::default(),
                Some(format!("Sidecar warning for {}: {e}", f.file_name)),
            ),
        })
        .collect();

    let mut sidecars = HashMap::with_capacity(sidecar_results.len());
    for (path, summary, warning) in sidecar_results {
        sidecars.insert(path, summary);
        if let Some(w) = warning {
            warnings.push(w);
        }
    }

    Ok(FolderScanResult {
        folder_path: folder_path_str,
        files,
        sidecars,
        warnings,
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
        assert!(flat.warnings.is_empty());
        assert!(deep.warnings.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn scan_folder_skips_non_utf8_files_without_colliding_with_literal_replacement_char() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = std::env::temp_dir().join(format!(
            "rapidselect_scanner_utf8_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let bad1 = dir.join(OsString::from_vec(b"img_\xff.ARW".to_vec()));
        let bad2 = dir.join(OsString::from_vec(b"img_\xfe.ARW".to_vec()));
        let valid_fffd = dir.join("img_\u{FFFD}.ARW");

        if cfg!(target_os = "macos") && fs::write(&bad1, b"bad1").is_err() {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        fs::write(&bad1, b"bad1").unwrap();
        fs::write(&bad2, b"bad2").unwrap();
        fs::write(&valid_fffd, b"valid").unwrap();

        let res = scan_folder(&dir, false).unwrap();
        assert_eq!(res.files.len(), 1);
        assert_eq!(res.files[0].file_name, "img_\u{FFFD}.ARW");
        assert_eq!(
            res.warnings.len(),
            2,
            "expected warnings for both skipped non-UTF-8 files: {:?}",
            res.warnings
        );
        assert!(res.warnings.iter().all(|w| w.contains("non-UTF-8")));

        // Non-UTF-8 root folder itself must be rejected
        let bad_root = dir.join(OsString::from_vec(b"root_\xff".to_vec()));
        assert!(scan_folder(&bad_root, false).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_folder_reports_warnings_for_corrupt_sidecars_and_unreadable_subfolders() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_scanner_warnings_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let ok_sub = dir.join("ok_sub");
        let locked_sub = dir.join("locked_sub");
        fs::create_dir_all(&ok_sub).unwrap();
        fs::create_dir_all(&locked_sub).unwrap();

        let root_raw = dir.join("DSC0001.ARW");
        let sub_jpg = ok_sub.join("DSC0002.JPG");
        fs::write(&root_raw, b"raw").unwrap();
        fs::write(&sub_jpg, b"jpg").unwrap();
        fs::write(dir.join("DSC0001.ARW.rrdata"), b"{corrupt json").unwrap();
        fs::write(locked_sub.join("LOCKED.ARW"), b"secret").unwrap();

        #[cfg(unix)]
        let subdir_blocked = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).unwrap();
            fs::read_dir(&locked_sub).is_err()
        };

        let res = scan_folder(&dir, true).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o755));
        }

        let names: Vec<&str> = res.files.iter().map(|f| f.file_name.as_str()).collect();
        assert!(names.contains(&"DSC0001.ARW"));
        assert!(names.contains(&"DSC0002.JPG"));
        let root_key = root_raw.to_str().unwrap();
        assert_eq!(res.sidecars.get(root_key), Some(&SidecarSummary::default()));
        assert!(
            res.warnings
                .iter()
                .any(|w| w.contains("Sidecar warning for DSC0001.ARW")),
            "expected corrupt sidecar warning: {:?}",
            res.warnings
        );

        #[cfg(unix)]
        if subdir_blocked {
            assert!(!names.contains(&"LOCKED.ARW"));
            assert!(
                res.warnings
                    .iter()
                    .any(|w| w.contains("locked_sub") && w.contains("unreadable")),
                "expected unreadable subfolder warning: {:?}",
                res.warnings
            );
        }

        // Unreadable / missing root directory must return Err
        assert!(scan_folder(&dir.join("missing_root"), true).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_folder_warns_when_subfolder_exceeds_max_scan_depth() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_scanner_depth_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut cursor = dir.clone();
        let mut at_limit_dir = dir.clone();
        for i in 0..=MAX_SCAN_DEPTH {
            cursor = cursor.join(format!("d{i}"));
            if i == MAX_SCAN_DEPTH - 1 {
                at_limit_dir = cursor.clone();
            }
        }
        fs::create_dir_all(&cursor).unwrap();
        fs::write(at_limit_dir.join("AT_LIMIT.JPG"), b"jpg").unwrap();
        fs::write(cursor.join("TOO_DEEP.JPG"), b"jpg").unwrap();

        let res = scan_folder(&dir, true).unwrap();
        let names: Vec<&str> = res.files.iter().map(|f| f.file_name.as_str()).collect();
        assert_eq!(names, vec!["AT_LIMIT.JPG"]);
        assert!(
            res.warnings.iter().any(|w| {
                w.contains(&format!(
                    "Skipped subfolder beyond maximum scan depth ({MAX_SCAN_DEPTH}):"
                )) && w.contains(&format!("d{MAX_SCAN_DEPTH}"))
            }),
            "expected maximum scan depth warning: {:?}",
            res.warnings
        );

        let flat = scan_folder(&dir, false).unwrap();
        assert!(flat.warnings.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
