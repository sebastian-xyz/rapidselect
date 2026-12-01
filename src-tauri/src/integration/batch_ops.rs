use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::path_utils::{canonicalize_or_self, path_lookup_key};
use crate::scanner::classify_extension;
use crate::sidecar::{get_darktable_xmp_path, get_sidecar_path, get_xmp_path, parse_sidecar_name};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum BatchAction {
    Copy,
    Move,
    Symlink,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BatchResult {
    pub processed: usize,
    pub sidecars_processed: usize,
    pub skipped: usize,
    pub target_dir: String,
}

fn unique_dest_path(target_dir: &Path, file_name: &str) -> Result<PathBuf> {
    let candidate = target_dir.join(file_name);
    if !candidate.exists() {
        return Ok(candidate);
    }

    let p = Path::new(file_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);
    let ext = p.extension().and_then(|e| e.to_str());

    for n in 1..10_000 {
        let numbered = match ext {
            Some(e) => format!("{stem}_{n}.{e}"),
            None => format!("{stem}_{n}"),
        };
        let next = target_dir.join(numbered);
        if !next.exists() {
            return Ok(next);
        }
    }
    bail!(
        "Could not find an available filename for {} in {}.",
        file_name,
        target_dir.display()
    )
}

fn apply_file_action(src: &Path, dst: &Path, action: BatchAction) -> Result<()> {
    match action {
        BatchAction::Copy => {
            fs::copy(src, dst).with_context(|| {
                format!("Failed to copy {} to {}", src.display(), dst.display())
            })?;
        }
        BatchAction::Move => {
            if fs::rename(src, dst).is_err() {
                // Cross-device fallback: copy + remove
                fs::copy(src, dst).with_context(|| {
                    format!("Failed to move {} to {}", src.display(), dst.display())
                })?;
                fs::remove_file(src).with_context(|| {
                    format!("Failed to remove source file {} after copy", src.display())
                })?;
            }
        }
        BatchAction::Symlink => {
            let abs_src = canonicalize_or_self(src);
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&abs_src, dst).with_context(|| {
                    format!(
                        "Failed to create symlink {} -> {}",
                        dst.display(),
                        abs_src.display()
                    )
                })?;
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&abs_src, dst).with_context(|| {
                    format!(
                        "Failed to create symlink {} -> {} (Developer Mode may be required)",
                        dst.display(),
                        abs_src.display()
                    )
                })?;
            }
        }
    }
    Ok(())
}

/// One-shot directory index so bulk copy/move/trash operations read each parent folder only once
/// (O(N + M) instead of O(N * M) `read_dir` + `canonicalize` syscalls).
struct DirIndex {
    media_by_stem: HashMap<String, Vec<PathBuf>>,
    virtual_copies: HashMap<String, Vec<(PathBuf, String)>>,
}

impl DirIndex {
    fn build(dir: &Path) -> Self {
        let mut media_by_stem: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut virtual_copies: HashMap<String, Vec<(PathBuf, String)>> = HashMap::new();

        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let path = entry.path();
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };

                if let Some((base, Some(vc_id))) = parse_sidecar_name(file_name) {
                    let base_owned = base.to_string();
                    let vc_id_owned = vc_id.to_string();
                    virtual_copies
                        .entry(base_owned)
                        .or_default()
                        .push((path, vc_id_owned));
                } else if let Some(ext) = path.extension().and_then(|e| e.to_str())
                    && classify_extension(ext).is_some()
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                {
                    let stem_lower = stem.to_ascii_lowercase();
                    media_by_stem.entry(stem_lower).or_default().push(path);
                }
            }
        }

        Self {
            media_by_stem,
            virtual_copies,
        }
    }

    fn has_remaining_sibling(&self, stem_lower: &str, removing_keys: &HashSet<String>) -> bool {
        let Some(siblings) = self.media_by_stem.get(stem_lower) else {
            return false;
        };
        siblings
            .iter()
            .any(|p| !removing_keys.contains(&path_lookup_key(p)))
    }

    fn virtual_copies_for(&self, file_name: &str) -> &[(PathBuf, String)] {
        self.virtual_copies
            .get(file_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

fn canonicalize_set(paths: &[String]) -> HashSet<String> {
    paths
        .iter()
        .map(|s| path_lookup_key(Path::new(s)))
        .collect()
}

fn get_or_build_dir_index<'a>(
    cache: &'a mut HashMap<PathBuf, DirIndex>,
    parent: &Path,
) -> &'a DirIndex {
    if !cache.contains_key(parent) {
        cache.insert(parent.to_path_buf(), DirIndex::build(parent));
    }
    &cache[parent]
}

fn transfer_sidecar_if_exists(
    src: &Path,
    dst: &Path,
    action: BatchAction,
    sidecars_processed: &mut usize,
) -> Result<()> {
    if src.is_file() && !dst.exists() {
        apply_file_action(src, dst, action)?;
        *sidecars_processed += 1;
    }
    Ok(())
}

/// Copies, moves, or symlinks selected image files (and optionally their `.rrdata` / virtual-copy / `.xmp` sidecars)
/// into `target_dir` with collision protection.
pub fn execute_batch_action(
    base_folder: &Path,
    paths: &[String],
    target_dir_input: &str,
    action: BatchAction,
    include_sidecars: bool,
) -> Result<BatchResult> {
    let trimmed = target_dir_input.trim();
    if trimmed.is_empty() {
        bail!("Target folder must not be empty.");
    }

    let raw_target = PathBuf::from(trimmed);
    let target_dir = if raw_target.is_absolute() {
        raw_target
    } else {
        if raw_target
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            bail!("Relative target folder must not contain '..'.");
        }
        base_folder.join(raw_target)
    };

    fs::create_dir_all(&target_dir)
        .with_context(|| format!("Failed to create target folder {}", target_dir.display()))?;

    let target_key = path_lookup_key(&target_dir);

    let batch_set = canonicalize_set(paths);
    let mut dir_cache: HashMap<PathBuf, DirIndex> = HashMap::new();

    let mut processed = 0usize;
    let mut sidecars_processed = 0usize;
    let mut skipped = 0usize;

    for p_str in paths {
        let src = PathBuf::from(p_str);
        if !src.is_file() {
            skipped += 1;
            continue;
        }
        if let Some(parent) = src.parent()
            && path_lookup_key(parent) == target_key
        {
            skipped += 1;
            continue;
        }

        let Some(file_name) = src.file_name().and_then(|n| n.to_str()) else {
            skipped += 1;
            continue;
        };

        let dst = unique_dest_path(&target_dir, file_name)?;
        apply_file_action(&src, &dst, action)?;
        processed += 1;

        if include_sidecars {
            // 1. Primary .rrdata
            transfer_sidecar_if_exists(
                &get_sidecar_path(&src),
                &get_sidecar_path(&dst),
                action,
                &mut sidecars_processed,
            )?;

            // 2. RapidRAW virtual-copy sidecars (<file>.<ext>.<6-hex>.rrdata) via cached DirIndex
            if let Some(parent) = src.parent() {
                let idx = get_or_build_dir_index(&mut dir_cache, parent);
                let dst_name = dst.file_name().unwrap_or_default().to_string_lossy();
                for (vc_src, vc_id) in idx.virtual_copies_for(file_name) {
                    let vc_dst = dst.with_file_name(format!("{dst_name}.{vc_id}.rrdata"));
                    transfer_sidecar_if_exists(vc_src, &vc_dst, action, &mut sidecars_processed)?;
                }
            }

            // 3. darktable-style <file>.<ext>.xmp (always belongs exclusively to this file)
            transfer_sidecar_if_exists(
                &get_darktable_xmp_path(&src),
                &get_darktable_xmp_path(&dst),
                action,
                &mut sidecars_processed,
            )?;

            // 4. Shared <stem>.xmp: on Move, copy instead of moving if a sibling (e.g. RAW) remains!
            let xmp_src = get_xmp_path(&src);
            if xmp_src.is_file() {
                let has_sibling = action == BatchAction::Move
                    && src
                        .parent()
                        .zip(src.file_stem().and_then(|s| s.to_str()))
                        .is_some_and(|(parent, stem)| {
                            let idx = get_or_build_dir_index(&mut dir_cache, parent);
                            idx.has_remaining_sibling(&stem.to_ascii_lowercase(), &batch_set)
                        });
                let xmp_action = if has_sibling {
                    BatchAction::Copy
                } else {
                    action
                };
                transfer_sidecar_if_exists(
                    &xmp_src,
                    &get_xmp_path(&dst),
                    xmp_action,
                    &mut sidecars_processed,
                )?;
            }
        }
    }

    Ok(BatchResult {
        processed,
        sidecars_processed,
        skipped,
        target_dir: target_dir.to_string_lossy().into_owned(),
    })
}

/// Collects all existing files to move to the OS trash, including matching `.rrdata`,
/// virtual-copy `.rrdata`, and `.xmp` sidecars (protecting shared `<stem>.xmp` if a sibling remains).
pub fn collect_paths_with_sidecars(paths: &[String]) -> Vec<PathBuf> {
    let removing_set = canonicalize_set(paths);
    let mut dir_cache: HashMap<PathBuf, DirIndex> = HashMap::new();
    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(paths.len() * 2);
    let mut out = Vec::with_capacity(paths.len() * 2);

    let mut push_unique = |p: PathBuf| {
        if p.exists() && seen.insert(p.clone()) {
            out.push(p);
        }
    };

    for p_str in paths {
        let p = PathBuf::from(p_str);
        push_unique(p.clone());
        push_unique(get_sidecar_path(&p));
        push_unique(get_darktable_xmp_path(&p));

        if let Some(parent) = p.parent() {
            let idx = get_or_build_dir_index(&mut dir_cache, parent);
            if let Some(file_name) = p.file_name().and_then(|n| n.to_str()) {
                for (vc_path, _) in idx.virtual_copies_for(file_name) {
                    push_unique(vc_path.clone());
                }
            }
            let xmp = get_xmp_path(&p);
            if xmp.exists()
                && p.file_stem().and_then(|s| s.to_str()).is_none_or(|stem| {
                    !idx.has_remaining_sibling(&stem.to_ascii_lowercase(), &removing_set)
                })
            {
                push_unique(xmp);
            }
        }
    }
    out
}

/// Moves the given image files and their associated sidecars to the OS Trash.
pub fn move_files_to_trash(paths: &[String]) -> Result<Vec<String>> {
    let to_trash = collect_paths_with_sidecars(paths);
    if to_trash.is_empty() {
        return Ok(Vec::new());
    }
    trash::delete_all(&to_trash).context("Failed to move files to Trash")?;
    Ok(paths.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static BATCH_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_batch_{name}_{}_{}",
            std::process::id(),
            BATCH_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copies_image_with_rrdata_virtual_copies_and_avoids_overwrite() {
        let dir = temp_dir("copy");
        let raw = dir.join("DSC001.ARW");
        let rrdata = dir.join("DSC001.ARW.rrdata");
        let vc = dir.join("DSC001.ARW.a1b2c3.rrdata");
        fs::write(&raw, b"raw-bytes").unwrap();
        fs::write(&rrdata, br#"{"version":1,"flag":"pick"}"#).unwrap();
        fs::write(&vc, br#"{"version":1,"rating":5}"#).unwrap();

        let res1 = execute_batch_action(
            &dir,
            &[raw.to_string_lossy().into_owned()],
            "_rapidselect",
            BatchAction::Copy,
            true,
        )
        .unwrap();
        assert_eq!(res1.processed, 1);
        assert_eq!(res1.sidecars_processed, 2);
        assert!(dir.join("_rapidselect/DSC001.ARW").exists());
        assert!(dir.join("_rapidselect/DSC001.ARW.rrdata").exists());
        assert!(dir.join("_rapidselect/DSC001.ARW.a1b2c3.rrdata").exists());

        // Second copy collides -> creates _1 suffix instead of overwriting
        let res2 = execute_batch_action(
            &dir,
            &[raw.to_string_lossy().into_owned()],
            "_rapidselect",
            BatchAction::Copy,
            true,
        )
        .unwrap();
        assert_eq!(res2.processed, 1);
        assert!(dir.join("_rapidselect/DSC001_1.ARW").exists());
        assert!(dir.join("_rapidselect/DSC001_1.ARW.rrdata").exists());
        assert!(dir.join("_rapidselect/DSC001_1.ARW.a1b2c3.rrdata").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_image_and_sidecar() {
        let dir = temp_dir("symlink");
        let raw = dir.join("IMG_500.CR3");
        let rrdata = dir.join("IMG_500.CR3.rrdata");
        fs::write(&raw, b"raw").unwrap();
        fs::write(&rrdata, br#"{"version":1,"flag":"pick"}"#).unwrap();

        let res = execute_batch_action(
            &dir,
            &[raw.to_string_lossy().into_owned()],
            "_edit",
            BatchAction::Symlink,
            true,
        )
        .unwrap();
        assert_eq!(res.processed, 1);
        assert_eq!(res.sidecars_processed, 1);
        assert!(
            fs::symlink_metadata(dir.join("_edit/IMG_500.CR3"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn protects_shared_xmp_when_deleting_only_jpg_of_raw_pair() {
        let dir = temp_dir("trash_protect_xmp");
        let raw = dir.join("DSC099.ARW");
        let jpg = dir.join("DSC099.JPG");
        let xmp = dir.join("DSC099.xmp");
        let jpg_rrdata = dir.join("DSC099.JPG.rrdata");
        fs::write(&raw, b"raw").unwrap();
        fs::write(&jpg, b"jpg").unwrap();
        fs::write(&xmp, b"<x/>").unwrap();
        fs::write(&jpg_rrdata, b"{}").unwrap();

        // Deleting ONLY the JPG must NOT include DSC099.xmp because DSC099.ARW still exists!
        let only_jpg = collect_paths_with_sidecars(&[jpg.to_string_lossy().into_owned()]);
        assert!(only_jpg.contains(&jpg));
        assert!(only_jpg.contains(&jpg_rrdata));
        assert!(!only_jpg.contains(&xmp));

        // Deleting BOTH RAW and JPG DOES include DSC099.xmp
        let both = collect_paths_with_sidecars(&[
            raw.to_string_lossy().into_owned(),
            jpg.to_string_lossy().into_owned(),
        ]);
        assert!(both.contains(&raw));
        assert!(both.contains(&jpg));
        assert!(both.contains(&xmp));

        let _ = fs::remove_dir_all(&dir);
    }
}
