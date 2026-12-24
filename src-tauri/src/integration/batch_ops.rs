use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::path_utils::{canonicalize_clean, is_regular_non_symlink, path_lookup_key};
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
    #[serde(default)]
    pub succeeded_paths: Vec<String>,
    #[serde(default)]
    pub failed_paths: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TrashResult {
    pub trashed: Vec<String>,
    pub failed: Vec<String>,
}

fn is_cross_device_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(18) // EXDEV
    }
    #[cfg(windows)]
    {
        err.raw_os_error() == Some(17) // ERROR_NOT_SAME_DEVICE
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn candidate_name(file_name: &str, attempt: usize) -> String {
    if attempt == 0 {
        return file_name.to_string();
    }
    let p = Path::new(file_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);
    match p.extension().and_then(|e| e.to_str()) {
        Some(e) => format!("{stem}_{attempt}.{e}"),
        None => format!("{stem}_{attempt}"),
    }
}

fn copy_exclusive(src: &Path, dst: &Path) -> io::Result<()> {
    // Reject symlinks / non-regular sources and verify identity after opening to harden against
    // symlink-swap TOCTOU (RS-010).
    let pre_meta = fs::symlink_metadata(src)?;
    if pre_meta.file_type().is_symlink() || !pre_meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to copy non-regular or symlink source file",
        ));
    }
    let mut dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;
    let mut src_file = match fs::File::open(src) {
        Ok(f) => f,
        Err(e) => {
            drop(dst_file);
            let _ = fs::remove_file(dst);
            return Err(e);
        }
    };
    let open_meta = match src_file.metadata() {
        Ok(m) => m,
        Err(e) => {
            drop(dst_file);
            let _ = fs::remove_file(dst);
            return Err(e);
        }
    };
    let mut identity_ok = open_meta.file_type().is_file();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        identity_ok =
            identity_ok && pre_meta.dev() == open_meta.dev() && pre_meta.ino() == open_meta.ino();
    }
    if !identity_ok {
        drop(dst_file);
        let _ = fs::remove_file(dst);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Source file changed identity or became non-regular during copy",
        ));
    }
    if let Err(e) = io::copy(&mut src_file, &mut dst_file) {
        drop(dst_file);
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    Ok(())
}

fn create_symlink_exclusive(abs_src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(abs_src, dst)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(abs_src, dst)
    }
}

/// Transfers a single file to `dst` exclusively (never overwrites existing files or dangling symlinks).
/// Returns `Ok(true)` on success, `Ok(false)` when `dst` already exists (collision), or `Err` on fatal I/O error.
fn try_transfer_to_exact_dst(src: &Path, dst: &Path, action: BatchAction) -> Result<bool> {
    if fs::symlink_metadata(dst).is_ok() {
        return Ok(false);
    }
    match action {
        BatchAction::Copy => match copy_exclusive(src, dst) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e)
                .with_context(|| format!("Failed to copy {} to {}", src.display(), dst.display())),
        },
        BatchAction::Move => match fs::hard_link(src, dst) {
            Ok(()) => {
                if let Err(e) = fs::remove_file(src) {
                    let _ = fs::remove_file(dst);
                    return Err(e).with_context(|| {
                        format!("Failed to remove source file {} after move", src.display())
                    });
                }
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) if is_cross_device_error(&e) => match copy_exclusive(src, dst) {
                Ok(()) => {
                    if let Err(re) = fs::remove_file(src) {
                        let _ = fs::remove_file(dst);
                        return Err(re).with_context(|| {
                            format!(
                                "Failed to remove source file {} after cross-device copy",
                                src.display()
                            )
                        });
                    }
                    Ok(true)
                }
                Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(ce) => Err(ce).with_context(|| {
                    format!(
                        "Failed cross-device move from {} to {}",
                        src.display(),
                        dst.display()
                    )
                }),
            },
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                // Fallback for filesystems without hard-link support (e.g., FAT32/exFAT):
                // use exclusive `create_new` copy + unlink instead of `fs::rename` so an existing
                // target file can NEVER be overwritten concurrently (RS-007).
                match copy_exclusive(src, dst) {
                    Ok(()) => {
                        if let Err(rm_err) = fs::remove_file(src) {
                            let _ = fs::remove_file(dst);
                            return Err(rm_err).with_context(|| {
                                format!(
                                    "Failed to remove source file {} after copy-move fallback",
                                    src.display()
                                )
                            });
                        }
                        Ok(true)
                    }
                    Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                    Err(ce) => Err(ce).with_context(|| {
                        format!("Failed to move {} to {}", src.display(), dst.display())
                    }),
                }
            }
            Err(e) => Err(e)
                .with_context(|| format!("Failed to move {} to {}", src.display(), dst.display())),
        },
        BatchAction::Symlink => {
            let abs_src = canonicalize_clean(src).with_context(|| {
                format!("Failed to canonicalize symlink source {}", src.display())
            })?;
            match create_symlink_exclusive(&abs_src, dst) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e).with_context(|| {
                    format!(
                        "Failed to create symlink {} -> {}",
                        dst.display(),
                        abs_src.display()
                    )
                }),
            }
        }
    }
}

fn transfer_unique_exclusively(
    src: &Path,
    target_dir: &Path,
    file_name: &str,
    action: BatchAction,
) -> Result<PathBuf> {
    for attempt in 0..10_000 {
        let candidate = target_dir.join(candidate_name(file_name, attempt));
        if try_transfer_to_exact_dst(src, &candidate, action)? {
            return Ok(candidate);
        }
    }
    bail!(
        "Could not find an available filename for {} in {}.",
        file_name,
        target_dir.display()
    )
}

/// Validates and creates `target_dir_input` without following symlinks on relative targets (RS-007).
fn prepare_safe_target_dir(base_folder: &Path, target_dir_input: &str) -> Result<PathBuf> {
    let trimmed = target_dir_input.trim();
    if trimmed.is_empty() {
        bail!("Target folder must not be empty.");
    }

    let raw_target = PathBuf::from(trimmed);
    if raw_target.is_absolute() {
        if let Ok(meta) = fs::symlink_metadata(&raw_target)
            && meta.file_type().is_symlink()
        {
            bail!(
                "Refusing to use symlink as batch target folder: {}",
                raw_target.display()
            );
        }
        fs::create_dir_all(&raw_target)
            .with_context(|| format!("Failed to create target folder {}", raw_target.display()))?;
        return canonicalize_clean(&raw_target).with_context(|| {
            format!(
                "Failed to canonicalize target folder {}",
                raw_target.display()
            )
        });
    }

    let canon_base = canonicalize_clean(base_folder).with_context(|| {
        format!(
            "Failed to canonicalize base folder {}",
            base_folder.display()
        )
    })?;
    let mut cur = canon_base.clone();
    for comp in raw_target.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            bail!(
                                "Refusing to follow symlink in relative target folder: {}",
                                cur.display()
                            );
                        }
                        if !meta.file_type().is_dir() {
                            bail!(
                                "Target folder component is not a directory: {}",
                                cur.display()
                            );
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => {
                            let meta = fs::symlink_metadata(&cur).with_context(|| {
                                format!("Failed to inspect target directory {}", cur.display())
                            })?;
                            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                                bail!(
                                    "Target folder component is not a safe directory: {}",
                                    cur.display()
                                );
                            }
                        }
                        Err(ce) => {
                            return Err(ce).with_context(|| {
                                format!("Failed to create target directory {}", cur.display())
                            });
                        }
                    },
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("Failed to inspect target directory {}", cur.display())
                        });
                    }
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Relative target folder must not contain '..' or root prefixes.");
            }
        }
    }

    let canon_target = canonicalize_clean(&cur)
        .with_context(|| format!("Failed to canonicalize target folder {}", cur.display()))?;
    if !canon_target.starts_with(&canon_base) {
        bail!(
            "Relative target folder escapes opened folder: {}",
            canon_target.display()
        );
    }
    Ok(canon_target)
}

/// One-shot directory index so bulk copy/move/trash operations read each parent folder only once
/// (O(N + M) instead of O(N * M) `read_dir` + `canonicalize` syscalls).
struct DirIndex {
    media_by_stem: HashMap<String, Vec<PathBuf>>,
    virtual_copies: HashMap<String, Vec<(PathBuf, String)>>,
    read_failed: bool,
}

impl DirIndex {
    fn build(dir: &Path) -> Self {
        let mut media_by_stem: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut virtual_copies: HashMap<String, Vec<(PathBuf, String)>> = HashMap::new();
        let mut read_failed = false;

        match fs::read_dir(dir) {
            Ok(rd) => {
                for entry_res in rd {
                    let Ok(entry) = entry_res else {
                        read_failed = true;
                        continue;
                    };
                    let Ok(ft) = entry.file_type() else {
                        read_failed = true;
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
            Err(_) => {
                read_failed = true;
            }
        }

        Self {
            media_by_stem,
            virtual_copies,
            read_failed,
        }
    }

    fn has_remaining_sibling(&self, stem_lower: &str, removing_keys: &HashSet<String>) -> bool {
        if self.read_failed {
            return true;
        }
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
    base_folder: &Path,
    action: BatchAction,
    sidecars_processed: &mut usize,
) -> Result<()> {
    match fs::symlink_metadata(src) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to inspect sidecar {}", src.display()));
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("Refusing to transfer symlink sidecar {}", src.display());
            }
            if !meta.file_type().is_file() {
                return Ok(());
            }
        }
    }
    let canon_base = canonicalize_clean(base_folder)?;
    let canon_src = canonicalize_clean(src)?;
    if !canon_src.starts_with(&canon_base) {
        bail!("Sidecar escapes opened folder: {}", src.display());
    }
    if try_transfer_to_exact_dst(&canon_src, dst, action)? {
        *sidecars_processed += 1;
        Ok(())
    } else {
        bail!(
            "Destination sidecar already exists and was not overwritten: {}",
            dst.display()
        )
    }
}

/// Copies, moves, or symlinks selected image files (and optionally their `.rrdata` / virtual-copy / `.xmp` sidecars)
/// into `target_dir` with exclusive collision protection and per-file partial-commit tracking.
pub fn execute_batch_action(
    base_folder: &Path,
    paths: &[String],
    target_dir_input: &str,
    action: BatchAction,
    include_sidecars: bool,
) -> Result<BatchResult> {
    let target_dir = prepare_safe_target_dir(base_folder, target_dir_input)?;
    let target_key = path_lookup_key(&target_dir);

    let batch_set = canonicalize_set(paths);
    let mut dir_cache: HashMap<PathBuf, DirIndex> = HashMap::new();
    let mut transferred_shared_xmps: HashSet<(String, String)> = HashSet::new();

    let mut processed = 0usize;
    let mut sidecars_processed = 0usize;
    let mut skipped = 0usize;
    let mut succeeded_paths = Vec::new();
    let mut failed_paths = Vec::new();

    for p_str in paths {
        let src = PathBuf::from(p_str);
        if !is_regular_non_symlink(&src) {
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

        let dst = match transfer_unique_exclusively(&src, &target_dir, file_name, action) {
            Ok(d) => d,
            Err(_) => {
                failed_paths.push(p_str.clone());
                continue;
            }
        };
        processed += 1;
        succeeded_paths.push(p_str.clone());

        if include_sidecars {
            // 1. Primary .rrdata
            if let Err(e) = transfer_sidecar_if_exists(
                &get_sidecar_path(&src),
                &get_sidecar_path(&dst),
                base_folder,
                action,
                &mut sidecars_processed,
            ) {
                skipped += 1;
                failed_paths.push(format!("{p_str} (.rrdata): {e}"));
            }

            // 2. RapidRAW virtual-copy sidecars (<file>.<ext>.<6-hex>.rrdata) via cached DirIndex
            if let Some(parent) = src.parent() {
                let idx = get_or_build_dir_index(&mut dir_cache, parent);
                let dst_name = dst.file_name().unwrap_or_default().to_string_lossy();
                for (vc_src, vc_id) in idx.virtual_copies_for(file_name) {
                    let vc_dst = dst.with_file_name(format!("{dst_name}.{vc_id}.rrdata"));
                    if let Err(e) = transfer_sidecar_if_exists(
                        vc_src,
                        &vc_dst,
                        base_folder,
                        action,
                        &mut sidecars_processed,
                    ) {
                        skipped += 1;
                        failed_paths.push(format!("{p_str} (.{vc_id}.rrdata): {e}"));
                    }
                }
            }

            // 3. darktable-style <file>.<ext>.xmp (always belongs exclusively to this file)
            if let Err(e) = transfer_sidecar_if_exists(
                &get_darktable_xmp_path(&src),
                &get_darktable_xmp_path(&dst),
                base_folder,
                action,
                &mut sidecars_processed,
            ) {
                skipped += 1;
                failed_paths.push(format!("{p_str} (.ext.xmp): {e}"));
            }

            // 4. Shared <stem>.xmp: on Move, copy instead of moving if a sibling (e.g. RAW) remains!
            let xmp_src = get_xmp_path(&src);
            if fs::symlink_metadata(&xmp_src).is_ok() {
                let xmp_dst = get_xmp_path(&dst);
                let xmp_pair_key = (path_lookup_key(&xmp_src), path_lookup_key(&xmp_dst));
                if !transferred_shared_xmps.contains(&xmp_pair_key) {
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
                    match transfer_sidecar_if_exists(
                        &xmp_src,
                        &xmp_dst,
                        base_folder,
                        xmp_action,
                        &mut sidecars_processed,
                    ) {
                        Ok(()) => {
                            transferred_shared_xmps.insert(xmp_pair_key);
                        }
                        Err(e) => {
                            skipped += 1;
                            failed_paths.push(format!("{p_str} (.xmp): {e}"));
                        }
                    }
                }
            }
        }
    }

    Ok(BatchResult {
        processed,
        sidecars_processed,
        skipped,
        target_dir: target_dir.to_string_lossy().into_owned(),
        succeeded_paths,
        failed_paths,
    })
}

/// Collects all existing regular non-symlink files to move to the OS trash, including matching `.rrdata`,
/// virtual-copy `.rrdata`, and `.xmp` sidecars (protecting shared `<stem>.xmp` if a sibling remains).
pub fn collect_paths_with_sidecars(paths: &[String]) -> Vec<PathBuf> {
    let removing_set = canonicalize_set(paths);
    let mut dir_cache: HashMap<PathBuf, DirIndex> = HashMap::new();
    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(paths.len() * 2);
    let mut out = Vec::with_capacity(paths.len() * 2);

    let mut push_unique = |p: PathBuf| {
        if is_regular_non_symlink(&p) && seen.insert(p.clone()) {
            out.push(p);
        }
    };

    for p_str in paths {
        let p = PathBuf::from(p_str);
        if !is_regular_non_symlink(&p) {
            continue;
        }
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
            if is_regular_non_symlink(&xmp)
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

/// Moves the given image files and their associated sidecars to the OS Trash, reporting exact
/// per-file succeeded and failed outcomes so partial commits never misrepresent disk state (RS-011).
pub fn move_files_to_trash_detailed(paths: &[String]) -> TrashResult {
    move_files_to_trash_detailed_with(paths, |group| trash::delete_all(group))
}

/// Core trash-group execution with an injectable backend (`delete_group`) so integration tests can
/// exercise full real-filesystem pair/sidecar/partial-failure reconciliation without mutating the
/// user's OS Trash or process environment (RS-084).
pub fn move_files_to_trash_detailed_with<F, E>(paths: &[String], mut delete_group: F) -> TrashResult
where
    F: FnMut(&[PathBuf]) -> std::result::Result<(), E>,
{
    let removing_set = canonicalize_set(paths);
    let mut dir_cache: HashMap<PathBuf, DirIndex> = HashMap::new();
    let mut trashed = Vec::new();
    let mut failed = Vec::new();

    for p_str in paths {
        let p = PathBuf::from(p_str);
        if !is_regular_non_symlink(&p) {
            failed.push(p_str.clone());
            continue;
        }

        let mut group = Vec::with_capacity(4);
        group.push(p.clone());
        let rr = get_sidecar_path(&p);
        if is_regular_non_symlink(&rr) {
            group.push(rr);
        }
        let dt_xmp = get_darktable_xmp_path(&p);
        if is_regular_non_symlink(&dt_xmp) {
            group.push(dt_xmp);
        }
        if let Some(parent) = p.parent() {
            let idx = get_or_build_dir_index(&mut dir_cache, parent);
            if let Some(file_name) = p.file_name().and_then(|n| n.to_str()) {
                for (vc_path, _) in idx.virtual_copies_for(file_name) {
                    if is_regular_non_symlink(vc_path) {
                        group.push(vc_path.clone());
                    }
                }
            }
            let xmp = get_xmp_path(&p);
            if is_regular_non_symlink(&xmp)
                && p.file_stem().and_then(|s| s.to_str()).is_none_or(|stem| {
                    !idx.has_remaining_sibling(&stem.to_ascii_lowercase(), &removing_set)
                })
            {
                group.push(xmp);
            }
        }

        match delete_group(&group) {
            Ok(()) => trashed.push(p_str.clone()),
            Err(_) => {
                // `trash::delete_all` is not transactional across a file + sidecars; verify whether
                // the primary media file actually disappeared on disk so callers see truth (RS-011).
                if matches!(
                    fs::symlink_metadata(&p),
                    Err(ref e) if e.kind() == io::ErrorKind::NotFound
                ) {
                    trashed.push(p_str.clone());
                } else {
                    failed.push(p_str.clone());
                }
            }
        }
    }

    TrashResult { trashed, failed }
}

/// Moves the given image files and their associated sidecars to the OS Trash.
pub fn move_files_to_trash(paths: &[String]) -> Result<Vec<String>> {
    let res = move_files_to_trash_detailed(paths);
    if !res.failed.is_empty() && res.trashed.is_empty() {
        bail!("Failed to move {} file(s) to Trash", res.failed.len());
    }
    Ok(res.trashed)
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

    #[cfg(unix)]
    #[test]
    fn batch_action_blocks_symlink_target_escape_dangling_target_clobber_and_symlink_sidecars() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink_guards");
        let album = dir.join("album");
        let outside = dir.join("outside");
        fs::create_dir_all(&album).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let img = album.join("DSC001.ARW");
        fs::write(&img, b"raw-data").unwrap();

        // 1. Relative target `_rapidselect` pointing outside via symlink must fail closed (RS-007)
        symlink(&outside, album.join("_rapidselect")).unwrap();
        assert!(
            execute_batch_action(
                &album,
                &[img.to_string_lossy().into_owned()],
                "_rapidselect",
                BatchAction::Copy,
                true,
            )
            .is_err()
        );
        assert!(!outside.join("DSC001.ARW").exists());

        // 2. Dangling symlink at destination filename must NOT be followed/clobbered; picks unique _1 name (RS-007)
        let safe_target = album.join("_safe");
        fs::create_dir_all(&safe_target).unwrap();
        let never_created = outside.join("clobbered.ARW");
        symlink(&never_created, safe_target.join("DSC001.ARW")).unwrap();
        let res = execute_batch_action(
            &album,
            &[img.to_string_lossy().into_owned()],
            "_safe",
            BatchAction::Copy,
            false,
        )
        .unwrap();
        assert_eq!(res.processed, 1);
        assert!(!never_created.exists());
        assert!(safe_target.join("DSC001_1.ARW").is_file());

        // 3. Symlinked sidecar pointing outside album must NOT be copied (RS-008)
        let secret = outside.join("secret.txt");
        fs::write(&secret, b"top-secret").unwrap();
        symlink(&secret, get_sidecar_path(&img)).unwrap();
        let res2 = execute_batch_action(
            &album,
            &[img.to_string_lossy().into_owned()],
            "_safe2",
            BatchAction::Copy,
            true,
        )
        .unwrap();
        assert_eq!(res2.sidecars_processed, 0);
        assert!(!res2.failed_paths.is_empty());
        assert!(!album.join("_safe2/DSC001.ARW.rrdata").exists());

        // 4. collect_paths_with_sidecars ignores symlinked sidecars and directories (RS-008/RS-010)
        let fake_dir = album.join("DirAsImg.ARW");
        fs::create_dir(&fake_dir).unwrap();
        let collected = collect_paths_with_sidecars(&[
            img.to_string_lossy().into_owned(),
            fake_dir.to_string_lossy().into_owned(),
        ]);
        assert_eq!(collected, vec![img]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_moves_to_same_target_never_clobber_each_other() {
        let dir = temp_dir("concurrent_move");
        let sub1 = dir.join("sub1");
        let sub2 = dir.join("sub2");
        fs::create_dir_all(&sub1).unwrap();
        fs::create_dir_all(&sub2).unwrap();

        let img1 = sub1.join("SAME.ARW");
        let img2 = sub2.join("SAME.ARW");
        fs::write(&img1, b"first-payload").unwrap();
        fs::write(&img2, b"second-payload").unwrap();

        let d1 = dir.clone();
        let d2 = dir.clone();
        let p1 = img1.to_string_lossy().into_owned();
        let p2 = img2.to_string_lossy().into_owned();

        let t1 = std::thread::spawn(move || {
            execute_batch_action(&d1, &[p1], "_picked", BatchAction::Move, false).unwrap()
        });
        let t2 = std::thread::spawn(move || {
            execute_batch_action(&d2, &[p2], "_picked", BatchAction::Move, false).unwrap()
        });
        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        assert_eq!(r1.processed, 1);
        assert_eq!(r2.processed, 1);

        let picked = dir.join("_picked");
        let mut contents: Vec<Vec<u8>> = fs::read_dir(&picked)
            .unwrap()
            .map(|e| fs::read(e.unwrap().path()).unwrap())
            .collect();
        contents.sort();
        assert_eq!(
            contents,
            vec![b"first-payload".to_vec(), b"second-payload".to_vec()]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_files_to_trash_detailed_reports_missing_or_directory_as_failed() {
        let dir = temp_dir("trash_partial");
        let missing = dir.join("missing.ARW");
        let fake_dir = dir.join("subdir.ARW");
        fs::create_dir(&fake_dir).unwrap();

        let res = move_files_to_trash_detailed(&[
            missing.to_string_lossy().into_owned(),
            fake_dir.to_string_lossy().into_owned(),
        ]);
        assert!(res.trashed.is_empty());
        assert_eq!(res.failed.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn batch_action_rejects_symlink_xmp_and_symlink_swapped_source() {
        let dir = temp_dir("symlink_xmp_and_swap");
        let album = dir.join("album");
        let outside = dir.join("outside");
        fs::create_dir_all(&album).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let secret_xmp = outside.join("secret.xmp");
        fs::write(&secret_xmp, b"<secret-xmp/>").unwrap();
        let secret_raw = outside.join("secret.ARW");
        fs::write(&secret_raw, b"secret-raw-bytes").unwrap();

        let img = album.join("DSC0020.ARW");
        fs::write(&img, b"legit-raw").unwrap();
        std::os::unix::fs::symlink(&secret_xmp, album.join("DSC0020.xmp")).unwrap();

        let res = execute_batch_action(
            &album,
            &[img.to_string_lossy().into_owned()],
            "_safe",
            BatchAction::Copy,
            true,
        )
        .unwrap();
        assert_eq!(res.processed, 1);
        assert!(
            res.failed_paths.iter().any(|e| e.contains(".xmp")),
            "expected symlinked .xmp sidecar to be rejected: {:?}",
            res.failed_paths
        );
        assert!(!album.join("_safe/DSC0020.xmp").exists());

        // Simulate TOCTOU symlink swap: path was validated earlier, then replaced by a symlink before copy_exclusive
        fs::remove_file(&img).unwrap();
        std::os::unix::fs::symlink(&secret_raw, &img).unwrap();
        let dst = album.join("_safe/swapped.ARW");
        assert!(copy_exclusive(&img, &dst).is_err());
        assert!(!dst.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_action_reports_preexisting_destination_sidecar_collision_without_overwriting() {
        let dir = temp_dir("sidecar_collision");
        let target = dir.join("_out");
        fs::create_dir_all(&target).unwrap();

        let img = dir.join("DSC0100.ARW");
        let src_rrdata = dir.join("DSC0100.ARW.rrdata");
        let src_xmp = dir.join("DSC0100.xmp");
        fs::write(&img, b"raw-payload").unwrap();
        fs::write(&src_rrdata, br#"{"version":1,"rating":5}"#).unwrap();
        fs::write(&src_xmp, b"<source-xmp/>").unwrap();

        // Pre-existing foreign sidecars in target directory must NOT be overwritten
        let foreign_rrdata = target.join("DSC0100.ARW.rrdata");
        let foreign_xmp = target.join("DSC0100.xmp");
        fs::write(&foreign_rrdata, br#"{"version":1,"rating":1}"#).unwrap();
        fs::write(&foreign_xmp, b"<foreign-xmp/>").unwrap();

        let res = execute_batch_action(
            &dir,
            &[img.to_string_lossy().into_owned()],
            "_out",
            BatchAction::Copy,
            true,
        )
        .unwrap();

        assert_eq!(res.processed, 1);
        assert_eq!(res.sidecars_processed, 0);
        assert_eq!(res.skipped, 2);
        assert!(
            res.failed_paths
                .iter()
                .any(|f| f.contains(".rrdata") && f.contains("already exists")),
            "expected .rrdata collision in failed_paths: {:?}",
            res.failed_paths
        );
        assert!(
            res.failed_paths
                .iter()
                .any(|f| f.contains(".xmp") && f.contains("already exists")),
            "expected .xmp collision in failed_paths: {:?}",
            res.failed_paths
        );
        // Foreign destination sidecars remain completely untouched
        assert_eq!(
            fs::read_to_string(&foreign_rrdata).unwrap(),
            r#"{"version":1,"rating":1}"#
        );
        assert_eq!(fs::read_to_string(&foreign_xmp).unwrap(), "<foreign-xmp/>");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_index_fails_closed_when_directory_cannot_be_read() {
        let dir = temp_dir("dir_index_fail_closed");
        let missing = dir.join("nonexistent");
        let idx_missing = DirIndex::build(&missing);
        assert!(idx_missing.read_failed);
        assert!(idx_missing.has_remaining_sibling("dsc0001", &HashSet::new()));

        let idx_direct = DirIndex {
            media_by_stem: HashMap::new(),
            virtual_copies: HashMap::new(),
            read_failed: true,
        };
        assert!(idx_direct.has_remaining_sibling("dsc0001", &HashSet::new()));

        let _ = fs::remove_dir_all(&dir);
    }
}
