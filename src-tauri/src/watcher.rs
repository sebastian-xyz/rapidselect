use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

use crate::path_utils::{canonicalize_or_self, path_lookup_key};
use crate::scanner::{FolderScanResult, classify_extension};
use crate::sidecar::{SidecarSummary, parse_sidecar_name, read_sidecar};

const SELF_WRITE_SUPPRESS_MS: u64 = 750;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SidecarChangedEvent {
    pub image_path: String,
    pub summary: SidecarSummary,
}

pub struct FolderWatcher {
    watcher: Mutex<Option<RecommendedWatcher>>,
    recent_self_writes: Arc<Mutex<HashMap<String, Instant>>>,
}

impl Default for FolderWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl FolderWatcher {
    pub fn new() -> Self {
        Self {
            watcher: Mutex::new(None),
            recent_self_writes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn stop(&self) {
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = None;
        }
    }

    pub fn mark_self_write(&self, image_path: &Path) {
        let key = path_lookup_key(image_path);
        if let Ok(mut map) = self.recent_self_writes.lock() {
            let now = Instant::now();
            map.retain(|_, t| now.duration_since(*t) < Duration::from_secs(5));
            map.insert(key, now);
        }
    }

    pub fn watch(
        &self,
        app_handle: AppHandle,
        folder_path: &Path,
        recursive: bool,
        last_scan: Arc<Mutex<Option<FolderScanResult>>>,
    ) {
        // Always drop previous folder watcher first so a watch error never leaves stale events running
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = None;
        }

        let suppress_map = Arc::clone(&self.recent_self_writes);
        let folder = canonicalize_or_self(folder_path);

        let created = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            if !matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            ) {
                return;
            }

            let mut media_changed = false;

            for path in event.paths {
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                // Ignore temp atomic files
                if file_name.starts_with('.') {
                    continue;
                }

                if let Some((image_name, vc_id)) = parse_sidecar_name(file_name) {
                    // Ignore RapidRAW virtual-copy sidecars for primary library status
                    if vc_id.is_some() {
                        continue;
                    }
                    let image_path = canonicalize_or_self(&path.with_file_name(image_name));
                    if is_recently_written(&suppress_map, &image_path) {
                        continue;
                    }
                    // Only emit when file is cleanly readable or genuinely removed;
                    // ignore transient parse errors from half-written external saves.
                    let summary = match read_sidecar(&path) {
                        Ok(Some(meta)) => meta.summary(),
                        Ok(None) => SidecarSummary::default(),
                        Err(_) => continue,
                    };
                    let image_path_str = image_path.to_string_lossy().into_owned();
                    if let Ok(mut scan_guard) = last_scan.lock()
                        && let Some(scan) = scan_guard.as_mut()
                    {
                        scan.sidecars
                            .insert(image_path_str.clone(), summary.clone());
                    }
                    let _ = app_handle.emit(
                        "sidecar-changed",
                        SidecarChangedEvent {
                            image_path: image_path_str,
                            summary,
                        },
                    );
                } else if let Some(ext) = path.extension().and_then(|e| e.to_str())
                    && classify_extension(ext).is_some()
                    && matches!(event.kind, EventKind::Create(_) | EventKind::Remove(_))
                    && !is_recently_written(&suppress_map, &path)
                {
                    media_changed = true;
                }
            }

            if media_changed {
                let _ = app_handle.emit("folder-changed", folder.to_string_lossy().into_owned());
            }
        });

        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };

        if let Ok(mut w) = created
            && w.watch(folder_path, mode).is_ok()
            && let Ok(mut guard) = self.watcher.lock()
        {
            *guard = Some(w);
        }
    }
}

fn is_recently_written(map: &Arc<Mutex<HashMap<String, Instant>>>, image_path: &Path) -> bool {
    let Ok(guard) = map.lock() else {
        return false;
    };
    let key = path_lookup_key(image_path);
    guard
        .get(&key)
        .is_some_and(|t| t.elapsed() < Duration::from_millis(SELF_WRITE_SUPPRESS_MS))
}
