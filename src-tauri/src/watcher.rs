use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

use crate::path_utils::{canonicalize_or_self, path_lookup_key};
use crate::preview::PreviewCache;
use crate::scanner::{FolderScanResult, classify_extension};
use crate::sidecar::{SidecarSummary, parse_sidecar_name, read_sidecar};

const SELF_WRITE_SUPPRESS_MS: u64 = 750;

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SidecarChangedEvent {
    pub image_path: String,
    pub summary: SidecarSummary,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WatcherErrorEvent {
    pub folder_path: String,
    pub message: String,
}

pub(crate) enum WatcherEmitEvent {
    SidecarChanged(SidecarChangedEvent),
    FolderChanged(String),
    WatcherError(WatcherErrorEvent),
}

pub(crate) struct WatchContext {
    pub(crate) folder: PathBuf,
    pub(crate) suppress_map: Arc<Mutex<HashMap<String, Instant>>>,
    pub(crate) last_scan: Arc<Mutex<Option<FolderScanResult>>>,
    pub(crate) preview_cache: Arc<PreviewCache>,
    pub(crate) last_error: Arc<Mutex<Option<String>>>,
}

pub struct FolderWatcher {
    watcher: Mutex<Option<RecommendedWatcher>>,
    recent_self_writes: Arc<Mutex<HashMap<String, Instant>>>,
    last_error: Arc<Mutex<Option<String>>>,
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
            last_error: Arc::new(Mutex::new(None)),
        }
    }

    pub fn stop(&self) {
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = None;
        }
    }

    /// Returns the most recent watcher setup or runtime error, if any.
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
        preview_cache: Arc<PreviewCache>,
    ) {
        self.watch_with_emitter(
            folder_path,
            recursive,
            last_scan,
            preview_cache,
            move |evt| match evt {
                WatcherEmitEvent::SidecarChanged(payload) => {
                    let _ = app_handle.emit("sidecar-changed", payload);
                }
                WatcherEmitEvent::FolderChanged(folder_str) => {
                    let _ = app_handle.emit("folder-changed", folder_str);
                }
                WatcherEmitEvent::WatcherError(payload) => {
                    let _ = app_handle.emit("watcher-error", payload);
                }
            },
        );
    }

    pub(crate) fn watch_with_emitter<F>(
        &self,
        folder_path: &Path,
        recursive: bool,
        last_scan: Arc<Mutex<Option<FolderScanResult>>>,
        preview_cache: Arc<PreviewCache>,
        emit_event: F,
    ) where
        F: Fn(WatcherEmitEvent) + Send + Sync + 'static,
    {
        // Always drop previous folder watcher first so a watch error never leaves stale events running
        if let Ok(mut guard) = self.watcher.lock() {
            *guard = None;
        }
        {
            let mut guard = self
                .last_error
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *guard = None;
        }

        let folder = canonicalize_or_self(folder_path);
        let emit_arc: Arc<dyn Fn(WatcherEmitEvent) + Send + Sync> = Arc::new(emit_event);
        let emit_cb = Arc::clone(&emit_arc);
        let ctx = WatchContext {
            folder: folder.clone(),
            suppress_map: Arc::clone(&self.recent_self_writes),
            last_scan,
            preview_cache,
            last_error: Arc::clone(&self.last_error),
        };

        let created = notify::recommended_watcher(move |res: notify::Result<Event>| {
            handle_watch_callback_result(res, &ctx, emit_cb.as_ref());
        });

        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };

        match created {
            Ok(mut w) => match w.watch(folder_path, mode) {
                Ok(()) => {
                    if let Ok(mut guard) = self.watcher.lock() {
                        *guard = Some(w);
                    }
                }
                Err(err) => {
                    let evt = record_watcher_error(
                        &self.last_error,
                        &folder,
                        "Failed to watch folder",
                        &err,
                    );
                    emit_arc(WatcherEmitEvent::WatcherError(evt));
                }
            },
            Err(err) => {
                let evt = record_watcher_error(
                    &self.last_error,
                    &folder,
                    "Failed to initialize file watcher",
                    &err,
                );
                emit_arc(WatcherEmitEvent::WatcherError(evt));
            }
        }
    }
}

fn record_watcher_error(
    last_error: &Arc<Mutex<Option<String>>>,
    folder: &Path,
    context: &str,
    err: &notify::Error,
) -> WatcherErrorEvent {
    let folder_str = folder.to_string_lossy().into_owned();
    let message = format!("{context} ({folder_str}): {err}");
    eprintln!("[watcher] {message}");
    let mut guard = last_error.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = Some(message.clone());
    WatcherErrorEvent {
        folder_path: folder_str,
        message,
    }
}

pub(crate) fn handle_watch_callback_result<F>(
    res: notify::Result<Event>,
    ctx: &WatchContext,
    emit_event: &F,
) where
    F: Fn(WatcherEmitEvent) + ?Sized,
{
    let event = match res {
        Ok(event) => event,
        Err(err) => {
            let evt = record_watcher_error(
                &ctx.last_error,
                &ctx.folder,
                "File watcher runtime error",
                &err,
            );
            emit_event(WatcherEmitEvent::WatcherError(evt));
            return;
        }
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
            // Reject symlinked sidecars and anything resolving outside the watched root (RS-008)
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if !meta.file_type().is_file() {
                    continue;
                }
                let (Ok(canon_root), Ok(canon_sidecar)) = (
                    crate::path_utils::canonicalize_clean(&ctx.folder),
                    crate::path_utils::canonicalize_clean(&path),
                ) else {
                    continue;
                };
                if !canon_sidecar.starts_with(&canon_root) {
                    continue;
                }
            }
            let image_path = canonicalize_or_self(&path.with_file_name(image_name));
            if is_recently_written(&ctx.suppress_map, &image_path) {
                continue;
            }
            // Only emit when file is cleanly readable or genuinely removed;
            // ignore transient parse errors from half-written external saves.
            let summary = match read_sidecar(&path) {
                Ok(Some(meta)) => meta.summary(),
                Ok(None) => SidecarSummary::default(),
                Err(_) => continue,
            };
            let Ok(image_path_str) = crate::path_utils::path_to_utf8_strict(&image_path) else {
                continue;
            };
            if let Ok(mut scan_guard) = ctx.last_scan.lock()
                && let Some(scan) = scan_guard.as_mut()
            {
                scan.sidecars
                    .insert(image_path_str.clone(), summary.clone());
            }
            emit_event(WatcherEmitEvent::SidecarChanged(SidecarChangedEvent {
                image_path: image_path_str,
                summary,
            }));
        } else if handle_media_watch_event(
            &event.kind,
            &path,
            &ctx.suppress_map,
            &ctx.preview_cache,
        ) {
            media_changed = true;
        }
    }

    if media_changed {
        emit_event(WatcherEmitEvent::FolderChanged(
            ctx.folder.to_string_lossy().into_owned(),
        ));
    }
}

/// Handles a filesystem watch event for a media file path:
/// evicts stale cached previews/thumbnails on external `Create`, `Modify`, or `Remove`
/// events (when not suppressed as a recent self-write) and returns `true` when the UI
/// should refresh the active folder (RS-053).
fn handle_media_watch_event(
    kind: &EventKind,
    path: &Path,
    suppress_map: &Arc<Mutex<HashMap<String, Instant>>>,
    preview_cache: &PreviewCache,
) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if classify_extension(ext).is_none() {
        return false;
    }
    if !matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) {
        return false;
    }
    if is_recently_written(suppress_map, path) {
        return false;
    }

    let raw_str = path.to_string_lossy().into_owned();
    let canon_str = canonicalize_or_self(path).to_string_lossy().into_owned();
    if raw_str == canon_str {
        preview_cache.evict(&[raw_str]);
    } else {
        preview_cache.evict(&[raw_str, canon_str]);
    }
    true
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::ProtocolKind;
    use image::codecs::jpeg::JpegEncoder;
    use image::{ImageEncoder, Rgb, RgbImage};
    use notify::event::{DataChange, ModifyKind};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn handle_media_watch_event_evicts_versioned_preview_on_modify() {
        let dir = std::env::temp_dir().join(format!(
            "rapidselect_watcher_modify_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let img_path = dir.join("sample.jpg");

        let img = RgbImage::from_pixel(16, 16, Rgb([120, 140, 160]));
        let mut jpeg_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg_bytes, 90)
            .write_image(img.as_raw(), 16, 16, image::ExtendedColorType::Rgb8)
            .unwrap();
        fs::write(&img_path, &jpeg_bytes).unwrap();

        let canon_path = canonicalize_or_self(&img_path);
        let canon_str = canon_path.to_string_lossy().into_owned();
        let preview_cache = PreviewCache::new();
        let suppress_map = Arc::new(Mutex::new(HashMap::new()));

        let _ = preview_cache.get_preview(&canon_str).unwrap();
        assert!(
            preview_cache
                .try_get_cached_local(ProtocolKind::Preview, &canon_path)
                .is_some(),
            "preview cache should hold the versioned local entry before modify"
        );

        let changed = handle_media_watch_event(
            &EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            &img_path,
            &suppress_map,
            &preview_cache,
        );
        assert!(
            changed,
            "external media Modify event should trigger refresh"
        );
        assert!(
            preview_cache
                .try_get_cached_local(ProtocolKind::Preview, &canon_path)
                .is_none(),
            "external media Modify event must evict the versioned local preview cache entry"
        );

        // Self-write suppression should prevent eviction and refresh notifications
        let _ = preview_cache.get_preview(&canon_str).unwrap();
        suppress_map
            .lock()
            .unwrap()
            .insert(path_lookup_key(&canon_path), Instant::now());
        let suppressed = handle_media_watch_event(
            &EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            &img_path,
            &suppress_map,
            &preview_cache,
        );
        assert!(!suppressed);
        assert!(
            preview_cache
                .try_get_cached_local(ProtocolKind::Preview, &canon_path)
                .is_some()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_watch_callback_result_records_and_emits_notify_errors() {
        let watcher = FolderWatcher::new();
        assert!(watcher.last_error().is_none());

        let ctx = WatchContext {
            folder: PathBuf::from("/photos/session"),
            suppress_map: Arc::clone(&watcher.recent_self_writes),
            last_scan: Arc::new(Mutex::new(None)),
            preview_cache: Arc::new(PreviewCache::new()),
            last_error: Arc::clone(&watcher.last_error),
        };
        let emitted: Mutex<Vec<WatcherErrorEvent>> = Mutex::new(Vec::new());

        handle_watch_callback_result(
            Err(notify::Error::generic(
                "simulated inotify watch limit reached",
            )),
            &ctx,
            &|evt| {
                if let WatcherEmitEvent::WatcherError(err_evt) = evt {
                    emitted.lock().unwrap().push(err_evt);
                }
            },
        );

        let recorded = watcher
            .last_error()
            .expect("watcher callback error must be recorded in last_error()");
        assert!(
            recorded.contains("simulated inotify watch limit reached"),
            "unexpected recorded error: {recorded}"
        );
        let events = emitted.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].folder_path, "/photos/session");
        assert!(
            events[0]
                .message
                .contains("simulated inotify watch limit reached")
        );
    }

    #[test]
    fn watch_records_error_on_nonexistent_directory_and_clears_on_valid_directory() {
        let watcher = FolderWatcher::new();
        let missing_dir = std::env::temp_dir().join(format!(
            "rapidselect_watcher_missing_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&missing_dir);

        let emitted: Arc<Mutex<Vec<WatcherErrorEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let emitted_cb = Arc::clone(&emitted);
        let last_scan = Arc::new(Mutex::new(None));
        let preview_cache = Arc::new(PreviewCache::new());

        watcher.watch_with_emitter(
            &missing_dir,
            true,
            Arc::clone(&last_scan),
            Arc::clone(&preview_cache),
            move |evt| {
                if let WatcherEmitEvent::WatcherError(err_evt) = evt {
                    emitted_cb.lock().unwrap().push(err_evt);
                }
            },
        );

        let err = watcher
            .last_error()
            .expect("watching a nonexistent directory must record an error in last_error()");
        assert!(
            err.contains("Failed to watch folder"),
            "unexpected watch error message: {err}"
        );
        assert_eq!(emitted.lock().unwrap().len(), 1);

        // Watching a valid directory clears the previous error
        let valid_dir = std::env::temp_dir().join(format!(
            "rapidselect_watcher_valid_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&valid_dir).unwrap();
        watcher.watch_with_emitter(&valid_dir, false, last_scan, preview_cache, |_| {});
        assert!(
            watcher.last_error().is_none(),
            "successfully watching a valid folder should clear last_error()"
        );
        watcher.stop();
        let _ = fs::remove_dir_all(&valid_dir);
    }
}
