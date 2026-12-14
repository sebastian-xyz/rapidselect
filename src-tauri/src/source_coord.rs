//! Production source-coordination layer fencing stale folder/Immich opens,
//! session invalidations, and destructive operations (WP-01: RS-001, RS-002, RS-003, RS-013).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::source_coordination_spike::{
    AutomaticReason, AutomaticRequest, BeginOutcome, CoordinatorDescriptor, NativePathOrAssetId,
    Reason, SourceCoordinator, SourceVersion, TerminalOutcome,
};

/// Coordinates source transitions and serializes sidecar mutations against destructive operations
/// across local folders and Immich.
#[derive(Default)]
pub struct SourceCoord {
    inner: SourceCoordinator,
    next_revision: AtomicU64,
    committed_is_asset: AtomicBool,
    pending_ticket_is_asset: Mutex<HashMap<u64, bool>>,
    /// Serializes the synchronous commit + backend state swap so two winning opens or post-await
    /// cache updates can never interleave mutations to `active_root`, `last_scan`, or `immich` (RS-001).
    pub state_commit_lock: Mutex<()>,
    /// Shared read / exclusive write lock serializing sidecar mutations (`read`) against destructive
    /// operations (`trash_files`, `batch_process_picked`, `open_in_rapidraw` -> `write`) so sidecar
    /// writes cannot race with file moves/deletes or create orphan sidecars (RS-013).
    pub io_lock: tokio::sync::RwLock<()>,
}

impl SourceCoord {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn descriptor(&self) -> CoordinatorDescriptor {
        self.inner.descriptor()
    }

    pub fn current_generation(&self) -> u64 {
        self.inner.descriptor().generation
    }

    /// Returns true if the currently committed source is an Immich asset source (not a local folder).
    pub fn is_committed_asset(&self) -> bool {
        self.inner.descriptor().committed_source.is_some()
            && self.committed_is_asset.load(Ordering::SeqCst)
    }

    fn record_pending_ticket(&self, ticket: u64, is_asset: bool) {
        if let Ok(mut guard) = self.pending_ticket_is_asset.lock() {
            guard.insert(ticket, is_asset);
        }
    }

    fn next_rev(&self) -> u64 {
        self.next_revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Begins an explicit open for a canonical local directory path.
    pub fn begin_open_path(&self, canonical_path: &Path) -> Result<u64, String> {
        let identity = NativePathOrAssetId::from_path(canonical_path).map_err(|e| e.to_string())?;
        let source = SourceVersion {
            identity,
            revision: self.next_rev(),
        };
        match self.inner.begin_open(source) {
            BeginOutcome::Issued { ticket, .. } => {
                self.record_pending_ticket(ticket, false);
                Ok(ticket)
            }
            BeginOutcome::Rejected { reason, .. } => {
                Err(format!("Open operation rejected: {reason:?}"))
            }
        }
    }

    /// Begins an explicit open for an Immich source identifier.
    pub fn begin_open_asset(&self, source_id: &str) -> Result<u64, String> {
        let identity = NativePathOrAssetId::from_asset(source_id).map_err(|e| e.to_string())?;
        let source = SourceVersion {
            identity,
            revision: self.next_rev(),
        };
        match self.inner.begin_open(source) {
            BeginOutcome::Issued { ticket, .. } => {
                self.record_pending_ticket(ticket, true);
                Ok(ticket)
            }
            BeginOutcome::Rejected { reason, .. } => {
                Err(format!("Open operation rejected: {reason:?}"))
            }
        }
    }

    /// Begins an automatic background refresh for the currently committed canonical local folder.
    /// Unlike `begin_open_path`, an automatic refresh can never supersede an in-flight explicit open
    /// or switch to a different folder (RS-019).
    pub fn begin_automatic_refresh(&self, canonical_path: &Path) -> Result<u64, String> {
        let identity = NativePathOrAssetId::from_path(canonical_path).map_err(|e| e.to_string())?;
        let desc = self.inner.descriptor();
        let Some(ref committed) = desc.committed_source else {
            return Err(format!(
                "Automatic refresh rejected: {:?}",
                Reason::NoSource
            ));
        };
        if committed.identity != identity {
            return Err(format!(
                "Automatic refresh rejected: {:?}",
                Reason::SourceChanged
            ));
        }
        let prepared_source = SourceVersion {
            identity,
            revision: self.next_rev(),
        };
        let request = AutomaticRequest::new(AutomaticReason::Refresh, &desc, prepared_source);
        match self.inner.begin_automatic(request) {
            BeginOutcome::Issued { ticket, .. } => {
                self.record_pending_ticket(ticket, false);
                Ok(ticket)
            }
            BeginOutcome::Rejected { reason, .. } => {
                Err(format!("Automatic refresh rejected: {reason:?}"))
            }
        }
    }

    /// Commits a pending automatic refresh ticket only if no newer open, refresh, or invalidation
    /// superseded it. Returns the new committed `generation` on success, or an error if stale (RS-019).
    pub fn commit_automatic_refresh(&self, ticket: u64) -> Result<u64, String> {
        match self.inner.commit(ticket) {
            TerminalOutcome::Committed { descriptor } => {
                if let Ok(mut guard) = self.pending_ticket_is_asset.lock() {
                    guard.remove(&ticket);
                }
                self.committed_is_asset.store(false, Ordering::SeqCst);
                Ok(descriptor.generation)
            }
            TerminalOutcome::Superseded { reason, .. } => {
                if let Ok(mut guard) = self.pending_ticket_is_asset.lock() {
                    guard.remove(&ticket);
                }
                Err(format!(
                    "Automatic refresh superseded before commit ({reason:?})."
                ))
            }
            TerminalOutcome::Failed { error, .. } => {
                if let Ok(mut guard) = self.pending_ticket_is_asset.lock() {
                    guard.remove(&ticket);
                }
                Err(error)
            }
        }
    }

    /// Commits a pending open ticket only if no newer open or invalidation superseded it.
    /// Returns the new committed `generation` on success, or an error if stale.
    pub fn commit_open(&self, ticket: u64) -> Result<u64, String> {
        match self.inner.commit(ticket) {
            TerminalOutcome::Committed { descriptor } => {
                let is_asset = self
                    .pending_ticket_is_asset
                    .lock()
                    .ok()
                    .and_then(|mut guard| {
                        let v = guard.remove(&ticket);
                        guard.retain(|&k, _| k > ticket);
                        v
                    })
                    .unwrap_or(false);
                self.committed_is_asset.store(is_asset, Ordering::SeqCst);
                Ok(descriptor.generation)
            }
            TerminalOutcome::Superseded { reason, .. } => {
                if let Ok(mut guard) = self.pending_ticket_is_asset.lock() {
                    guard.remove(&ticket);
                }
                Err(format!(
                    "Source open superseded before commit ({reason:?})."
                ))
            }
            TerminalOutcome::Failed { error, .. } => {
                if let Ok(mut guard) = self.pending_ticket_is_asset.lock() {
                    guard.remove(&ticket);
                }
                Err(error)
            }
        }
    }

    /// Atomically marks a pending open ticket as failed without clobbering any newer open.
    pub fn fail_open(&self, ticket: u64, error: impl Into<String>) {
        if let Ok(mut guard) = self.pending_ticket_is_asset.lock() {
            guard.remove(&ticket);
        }
        let _ = self.inner.fail(ticket, error.into());
    }

    /// Invalidates the active source (e.g. Immich config change / API key clear), fencing all
    /// pending opens and subsequent stale mutations.
    pub fn invalidate(&self) -> u64 {
        self.committed_is_asset.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.pending_ticket_is_asset.lock() {
            guard.clear();
        }
        self.inner.invalidate().generation
    }

    /// Verifies that a committed source is active, no newer open is currently in flight,
    /// and (when supplied) `expected_generation` still matches the committed generation (RS-001).
    pub fn verify_generation(&self, expected_generation: Option<u64>) -> Result<u64, String> {
        let desc = self.inner.descriptor();
        if desc.latest_open.is_some() {
            return Err("A new source open is already in progress.".to_string());
        }
        if desc.committed_source.is_none() {
            return Err(format!(
                "No active committed source ({:?}).",
                Reason::NoSource
            ));
        }
        if let Some(expected) = expected_generation
            && desc.generation != expected
        {
            return Err(format!(
                "Source changed (expected generation {expected}, current {}).",
                desc.generation
            ));
        }
        Ok(desc.generation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_source_a_cannot_commit_after_fast_source_b_commits() {
        let coord = SourceCoord::new();
        let slow_a = coord.begin_open_asset("immich:album:A").unwrap();
        let fast_b = coord.begin_open_asset("immich:album:B").unwrap();

        let gen_b = coord.commit_open(fast_b).unwrap();
        assert_eq!(gen_b, 1);

        // Slow A finishes later -> must be rejected and must not alter B's committed generation
        assert!(coord.commit_open(slow_a).is_err());
        assert_eq!(coord.current_generation(), gen_b);
        assert!(coord.verify_generation(Some(gen_b)).is_ok());
        assert!(coord.verify_generation(Some(0)).is_err());
    }

    #[test]
    fn invalidation_fences_in_flight_open_and_stale_mutation_generation() {
        let coord = SourceCoord::new();
        let t1 = coord.begin_open_asset("immich:album:A").unwrap();
        let gen1 = coord.commit_open(t1).unwrap();
        assert!(coord.verify_generation(Some(gen1)).is_ok());

        let t2 = coord.begin_open_asset("immich:album:B").unwrap();
        let inv_gen = coord.invalidate();
        assert!(inv_gen > gen1);
        assert!(coord.commit_open(t2).is_err());
        assert!(coord.verify_generation(Some(gen1)).is_err());
        assert!(coord.verify_generation(Some(inv_gen)).is_err());
        // Even callers omitting expected_generation must be fenced when no source is committed or open is pending (RS-001)
        assert!(coord.verify_generation(None).is_err());
        let t3 = coord.begin_open_asset("immich:album:C").unwrap();
        assert!(coord.verify_generation(None).is_err());
        let gen3 = coord.commit_open(t3).unwrap();
        assert_eq!(coord.verify_generation(None).unwrap(), gen3);
        assert!(coord.is_committed_asset());
    }

    #[test]
    fn silent_refresh_cannot_supersede_explicit_open_or_wrong_folder() {
        use std::fs;
        let base = std::env::temp_dir().join(format!(
            "rapidselect_silent_refresh_coord_{}",
            std::process::id()
        ));
        let folder_a = base.join("folder_a");
        let folder_b = base.join("folder_b");
        fs::create_dir_all(&folder_a).unwrap();
        fs::create_dir_all(&folder_b).unwrap();

        let coord = SourceCoord::new();

        // No source open yet -> automatic refresh rejected
        assert!(coord.begin_automatic_refresh(&folder_a).is_err());

        // Open and commit folder A
        let open_a = coord.begin_open_path(&folder_a).unwrap();
        let gen_a = coord.commit_open(open_a).unwrap();
        assert_eq!(gen_a, 1);

        // Happy-path silent refresh on active folder A commits cleanly
        let refresh_a1 = coord.begin_automatic_refresh(&folder_a).unwrap();
        let gen_a2 = coord.commit_automatic_refresh(refresh_a1).unwrap();
        assert_eq!(gen_a2, 2);
        assert!(!coord.is_committed_asset());

        // Start explicit open(B): debounced refresh on A must be rejected and MUST NOT supersede open(B)
        let open_b = coord.begin_open_path(&folder_b).unwrap();
        assert!(coord.begin_automatic_refresh(&folder_a).is_err());
        let gen_b = coord.commit_open(open_b).unwrap();
        assert_eq!(gen_b, 3);

        // Once B is committed, stale debounced refresh for A must be rejected
        assert!(coord.begin_automatic_refresh(&folder_a).is_err());

        // If silent refresh(B) is already in flight and user triggers explicit open(Immich),
        // refresh(B) must fail to commit while open(Immich) succeeds cleanly.
        let refresh_b = coord.begin_automatic_refresh(&folder_b).unwrap();
        let open_immich = coord.begin_open_asset("immich:album:1").unwrap();
        assert!(coord.commit_automatic_refresh(refresh_b).is_err());
        let gen_immich = coord.commit_open(open_immich).unwrap();
        assert_eq!(gen_immich, 4);
        assert!(coord.is_committed_asset());

        // Failed silent refresh clears cleanly via fail_open without disturbing committed state
        let open_a_again = coord.begin_open_path(&folder_a).unwrap();
        let gen_a3 = coord.commit_open(open_a_again).unwrap();
        let refresh_fail = coord.begin_automatic_refresh(&folder_a).unwrap();
        coord.fail_open(refresh_fail, "transient scan error");
        assert!(coord.commit_automatic_refresh(refresh_fail).is_err());
        assert_eq!(coord.current_generation(), gen_a3);

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn io_lock_serializes_sidecar_writes_against_destructive_operations() {
        use std::sync::Arc;
        use tokio::sync::Notify;

        let coord = Arc::new(SourceCoord::new());
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

        let c1 = Arc::clone(&coord);
        let s1 = Arc::clone(&started);
        let r1 = Arc::clone(&release);
        let l1 = Arc::clone(&log);
        let sidecar_task = tokio::spawn(async move {
            let _read_guard = c1.io_lock.read().await;
            l1.lock().unwrap().push("sidecar:start");
            s1.notify_one();
            r1.notified().await;
            l1.lock().unwrap().push("sidecar:end");
        });

        started.notified().await;

        let c2 = Arc::clone(&coord);
        let l2 = Arc::clone(&log);
        let trash_task = tokio::spawn(async move {
            let _write_guard = c2.io_lock.write().await;
            l2.lock().unwrap().push("trash:start");
        });

        tokio::task::yield_now().await;
        assert_eq!(*log.lock().unwrap(), vec!["sidecar:start"]);

        release.notify_one();
        sidecar_task.await.unwrap();
        trash_task.await.unwrap();

        assert_eq!(
            *log.lock().unwrap(),
            vec!["sidecar:start", "sidecar:end", "trash:start"]
        );
    }
}
