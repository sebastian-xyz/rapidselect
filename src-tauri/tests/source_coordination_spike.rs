#[path = "../src/source_coordination_spike.rs"]
mod source_coordination_spike;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use source_coordination_spike::{
    AutomaticReason, AutomaticRequest, BeginOutcome, CoordinatorDescriptor, NativePathOrAssetId,
    PathIdentityError, Reason, SourceCoordinator, SourceVersion, TerminalOutcome,
};

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("rapidselect_spike1_{label}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn path_source(path: &Path, revision: u64) -> SourceVersion {
    SourceVersion {
        identity: NativePathOrAssetId::from_path(path).unwrap(),
        revision,
    }
}

fn source(identity: &str, revision: u64) -> SourceVersion {
    SourceVersion {
        identity: NativePathOrAssetId::from_asset(identity).unwrap(),
        revision,
    }
}

fn issued(outcome: BeginOutcome) -> u64 {
    match outcome {
        BeginOutcome::Issued { ticket, .. } => ticket,
        other => panic!("expected issued ticket, got {other:?}"),
    }
}

fn rejected(outcome: BeginOutcome) -> (CoordinatorDescriptor, Reason) {
    match outcome {
        BeginOutcome::Rejected { descriptor, reason } => (descriptor, reason),
        other => panic!("expected rejection, got {other:?}"),
    }
}

fn committed(outcome: TerminalOutcome) -> CoordinatorDescriptor {
    match outcome {
        TerminalOutcome::Committed { descriptor } => descriptor,
        other => panic!("expected commit, got {other:?}"),
    }
}

fn superseded(outcome: TerminalOutcome) -> (CoordinatorDescriptor, Reason) {
    match outcome {
        TerminalOutcome::Superseded { descriptor, reason } => (descriptor, reason),
        other => panic!("expected superseded outcome, got {other:?}"),
    }
}

fn failed(outcome: TerminalOutcome) -> (String, CoordinatorDescriptor) {
    match outcome {
        TerminalOutcome::Failed { error, descriptor } => (error, descriptor),
        other => panic!("expected failure, got {other:?}"),
    }
}

fn open(coordinator: &SourceCoordinator, prepared: SourceVersion) -> u64 {
    issued(coordinator.begin_open(prepared))
}

fn begin_automatic(
    coordinator: &SourceCoordinator,
    descriptor: &CoordinatorDescriptor,
    prepared: SourceVersion,
) -> BeginOutcome {
    coordinator.begin_automatic(AutomaticRequest::new(
        AutomaticReason::Refresh,
        descriptor,
        prepared,
    ))
}

fn assert_reason(outcome: TerminalOutcome, expected: Reason) {
    let (_, actual) = superseded(outcome);
    assert_eq!(actual, expected);
}

#[test]
fn multiple_open_tickets_only_latest_commits() {
    let coordinator = SourceCoordinator::new();
    let first = open(&coordinator, source("A", 1));
    let second = open(&coordinator, source("B", 1));

    let (historical, reason) = superseded(coordinator.commit(first));
    assert_eq!(reason, Reason::NewerOpen);
    assert_eq!(historical.next_ticket, 1);
    assert_eq!(historical.intent_counter, 1);
    assert_eq!(historical.latest_open, None);
    assert_eq!(historical.generation, 0);
    assert_eq!(historical.committed_source, None);

    let descriptor = committed(coordinator.commit(second));
    assert_eq!(descriptor.generation, 1);
    assert_eq!(descriptor.committed_source, Some(source("B", 1)));
    assert_eq!(descriptor.committed_open_ticket, Some(second));
    assert_eq!(descriptor.latest_open, None);
}

#[test]
fn a_b_a_uses_revision_not_only_path_identity() {
    let coordinator = SourceCoordinator::new();
    let a1 = open(&coordinator, source("A", 1));
    let first_outcome = coordinator.commit(a1);
    let b = open(&coordinator, source("B", 1));
    let second_outcome = coordinator.commit(b);
    let a2 = open(&coordinator, source("A", 2));
    let descriptor = committed(coordinator.commit(a2));

    assert_eq!(descriptor.generation, 3);
    assert_eq!(descriptor.committed_source, Some(source("A", 2)));
    assert_eq!(descriptor.committed_open_ticket, Some(a2));
    assert_eq!(coordinator.commit(a1), first_outcome);
    assert_eq!(coordinator.fail(a1, "late".to_string()), first_outcome);
    assert_eq!(coordinator.commit(b), second_outcome);
}

#[test]
fn delayed_automatic_after_open_driven_aba_is_newer_open() {
    let coordinator = SourceCoordinator::new();
    let a1 = open(&coordinator, source("A", 1));
    committed(coordinator.commit(a1));
    let stale = coordinator.descriptor();
    let b = open(&coordinator, source("B", 1));
    committed(coordinator.commit(b));
    let a2 = open(&coordinator, source("A", 2));
    committed(coordinator.commit(a2));

    let (descriptor, reason) = rejected(begin_automatic(&coordinator, &stale, source("A", 99)));
    assert_eq!(reason, Reason::NewerOpen);
    assert_eq!(descriptor.committed_source, Some(source("A", 2)));
    assert_ne!(descriptor.committed_source, stale.committed_source);
}

#[test]
fn open_begin_then_fail_still_fences_automatic() {
    let coordinator = SourceCoordinator::new();
    let initial = open(&coordinator, source("R", 1));
    committed(coordinator.commit(initial));
    let before = coordinator.descriptor();
    let automatic = issued(begin_automatic(&coordinator, &before, source("R", 2)));

    let open_ticket = open(&coordinator, source("R", 3));
    let (error, descriptor) = failed(coordinator.fail(open_ticket, "cancel".to_string()));
    assert_eq!(error, "cancel");
    assert_eq!(descriptor.latest_open, None);
    assert_eq!(descriptor.generation, before.generation);
    assert_eq!(descriptor.committed_source, before.committed_source);

    assert_reason(coordinator.commit(automatic), Reason::NewerOpen);
}

#[test]
fn stale_automatic_completion_preserves_newer_open_pointer() {
    let coordinator = SourceCoordinator::new();
    let initial = open(&coordinator, source("R", 1));
    committed(coordinator.commit(initial));
    let descriptor = coordinator.descriptor();
    let automatic = issued(begin_automatic(&coordinator, &descriptor, source("R", 2)));
    let newer_open = open(&coordinator, source("R", 3));

    let (outcome_descriptor, reason) = superseded(coordinator.commit(automatic));
    assert_eq!(reason, Reason::NewerOpen);
    assert_eq!(outcome_descriptor.latest_open, Some(newer_open));
    assert_eq!(coordinator.descriptor().latest_open, Some(newer_open));
}

#[test]
fn automatic_and_open_begin_order_is_enforced() {
    let coordinator = SourceCoordinator::new();
    let initial = open(&coordinator, source("R", 1));
    committed(coordinator.commit(initial));
    let descriptor = coordinator.descriptor();
    let automatic = issued(begin_automatic(&coordinator, &descriptor, source("R", 2)));
    let _open = open(&coordinator, source("R", 3));
    assert_reason(coordinator.commit(automatic), Reason::NewerOpen);

    let other = SourceCoordinator::new();
    let initial = open(&other, source("R", 1));
    committed(other.commit(initial));
    let open_ticket = open(&other, source("R", 2));
    let before = other.descriptor();
    let (descriptor, reason) = rejected(begin_automatic(&other, &before, source("R", 3)));
    assert_eq!(reason, Reason::NewerOpen);
    assert_eq!(descriptor.next_ticket, before.next_ticket);
    assert_eq!(descriptor.last_automatic_ticket, 0);
    assert_eq!(other.issued_count(), 2);
    assert_eq!(other.pending_count(), 1);
    let _ = open_ticket;
}

#[test]
fn automatic_commit_publishes_source_and_preserves_open_pointers() {
    let coordinator = SourceCoordinator::new();
    let open_ticket = open(&coordinator, source("A", 1));
    committed(coordinator.commit(open_ticket));
    let before = coordinator.descriptor();

    let first = issued(begin_automatic(&coordinator, &before, source("A", 2)));
    let first_descriptor = committed(coordinator.commit(first));
    assert_eq!(first_descriptor.generation, before.generation + 1);
    assert_eq!(first_descriptor.committed_source, Some(source("A", 2)));
    assert_eq!(
        first_descriptor.committed_open_ticket,
        before.committed_open_ticket
    );
    assert_eq!(first_descriptor.latest_open, before.latest_open);
    assert_eq!(first_descriptor.last_automatic_ticket, first);

    let second = issued(begin_automatic(
        &coordinator,
        &first_descriptor,
        source("A", 3),
    ));
    let second_descriptor = committed(coordinator.commit(second));
    assert_eq!(
        second_descriptor.generation,
        first_descriptor.generation + 1
    );
    assert_eq!(second_descriptor.committed_source, Some(source("A", 3)));
    assert_eq!(
        second_descriptor.committed_open_ticket,
        first_descriptor.committed_open_ticket
    );
    assert_eq!(second_descriptor.latest_open, first_descriptor.latest_open);
    assert_eq!(second_descriptor.last_automatic_ticket, second);
}

#[test]
fn same_root_open_between_automatic_begin_and_commit_is_rejected() {
    let coordinator = SourceCoordinator::new();
    let initial = open(&coordinator, source("R", 1));
    committed(coordinator.commit(initial));
    let descriptor = coordinator.descriptor();
    let automatic = issued(begin_automatic(&coordinator, &descriptor, source("R", 2)));
    let open_ticket = open(&coordinator, source("R", 3));
    committed(coordinator.commit(open_ticket));

    assert_reason(coordinator.commit(automatic), Reason::NewerOpen);
    assert_eq!(
        coordinator.descriptor().committed_source,
        Some(source("R", 3))
    );
}

#[test]
fn newest_automatic_failure_does_not_revive_older_work() {
    let coordinator = SourceCoordinator::new();
    let initial = open(&coordinator, source("R", 1));
    committed(coordinator.commit(initial));
    let first = issued(begin_automatic(
        &coordinator,
        &coordinator.descriptor(),
        source("R", 2),
    ));
    let second = issued(begin_automatic(
        &coordinator,
        &coordinator.descriptor(),
        source("R", 3),
    ));

    let (error, _) = failed(coordinator.fail(second, "second failed".to_string()));
    assert_eq!(error, "second failed");
    assert_reason(coordinator.commit(first), Reason::NewerAutomatic);
    let (duplicate_error, _) = failed(coordinator.fail(second, "different error".to_string()));
    assert_eq!(duplicate_error, "second failed");
}

#[test]
fn duplicates_return_historical_outcome_without_effects() {
    let coordinator = SourceCoordinator::new();
    let first = open(&coordinator, source("A", 1));
    let first_outcome = coordinator.commit(first);
    let second = open(&coordinator, source("B", 1));
    committed(coordinator.commit(second));

    assert_eq!(coordinator.commit(first), first_outcome);
    assert_eq!(coordinator.fail(first, "late".to_string()), first_outcome);

    let third = open(&coordinator, source("C", 1));
    let failed = coordinator.fail(third, "stop".to_string());
    assert_eq!(coordinator.commit(third), failed);
    assert_eq!(coordinator.fail(third, "again".to_string()), failed);

    assert_eq!(coordinator.descriptor().generation, 2);
    assert_eq!(
        coordinator.descriptor().committed_source,
        Some(source("B", 1))
    );
}

#[test]
fn invalidation_orders_preserve_the_correct_history() {
    let coordinator = SourceCoordinator::new();
    let ticket = open(&coordinator, source("A", 1));
    let historical = coordinator.commit(ticket);
    let current = coordinator.invalidate();
    assert_eq!(current.generation, 2);
    assert_eq!(current.committed_source, None);
    assert_eq!(coordinator.commit(ticket), historical);
    assert_eq!(
        coordinator.fail(ticket, "duplicate".to_string()),
        historical
    );
    assert_eq!(coordinator.descriptor().generation, 2);
    assert_eq!(coordinator.descriptor().committed_source, None);

    let other = SourceCoordinator::new();
    let ticket = open(&other, source("A", 1));
    let invalidated = other.invalidate();
    assert_eq!(invalidated.generation, 1);
    assert_eq!(invalidated.committed_source, None);
    let outcome = other.commit(ticket);
    let (descriptor, reason) = superseded(outcome.clone());
    assert_eq!(reason, Reason::Invalidated);
    assert_eq!(descriptor, invalidated);
    assert_eq!(other.commit(ticket), outcome);
}

#[test]
fn null_source_rejection_distinguishes_snapshot_age() {
    let coordinator = SourceCoordinator::new();
    let initial = coordinator.descriptor();
    let (descriptor, reason) = rejected(begin_automatic(&coordinator, &initial, source("A", 1)));
    assert_eq!(reason, Reason::NoSource);
    assert_eq!(descriptor.next_ticket, 0);
    assert_eq!(coordinator.pending_count(), 0);
    assert_eq!(coordinator.issued_count(), 0);
    assert_eq!(descriptor.last_automatic_ticket, 0);

    let ticket = open(&coordinator, source("A", 1));
    committed(coordinator.commit(ticket));
    let stale = coordinator.descriptor();
    coordinator.invalidate();
    let fresh = coordinator.descriptor();
    let (_, stale_reason) = rejected(begin_automatic(&coordinator, &stale, source("A", 2)));
    assert_eq!(stale_reason, Reason::Invalidated);

    let before = coordinator.descriptor();
    let (descriptor, fresh_reason) =
        rejected(begin_automatic(&coordinator, &fresh, source("A", 2)));
    assert_eq!(fresh_reason, Reason::NoSource);
    assert_eq!(descriptor.next_ticket, before.next_ticket);
    assert_eq!(
        descriptor.last_automatic_ticket,
        before.last_automatic_ticket
    );
    assert_eq!(coordinator.pending_count(), 0);
    assert_eq!(coordinator.issued_count(), before.next_ticket as usize);
}

#[test]
fn future_unknown_id_does_not_block_the_real_ticket() {
    let coordinator = SourceCoordinator::new();
    assert_reason(
        coordinator.fail(1, "future".to_string()),
        Reason::UnknownTicket,
    );
    assert_eq!(coordinator.descriptor().next_ticket, 0);
    assert_eq!(coordinator.completed_count(), 0);
    assert_eq!(coordinator.issued_count(), 0);
    assert_reason(
        coordinator.fail(1, "future again".to_string()),
        Reason::UnknownTicket,
    );
    assert_eq!(coordinator.completed_count(), 0);

    let ticket = open(&coordinator, source("A", 1));
    assert_eq!(ticket, 1);
    committed(coordinator.commit(ticket));
}

#[test]
fn rejected_descriptor_retry_requires_a_fresh_descriptor() {
    let coordinator = SourceCoordinator::new();
    let initial = coordinator.descriptor();
    let (rejected_descriptor, reason) =
        rejected(begin_automatic(&coordinator, &initial, source("A", 1)));
    assert_eq!(reason, Reason::NoSource);
    assert_eq!(rejected_descriptor, initial);

    let ticket = open(&coordinator, source("A", 1));
    committed(coordinator.commit(ticket));
    let fresh = coordinator.descriptor();
    let (_, old_reason) = rejected(begin_automatic(
        &coordinator,
        &rejected_descriptor,
        source("A", 2),
    ));
    assert_eq!(old_reason, Reason::NoSource);

    let retry = begin_automatic(&coordinator, &fresh, source("A", 2));
    let retry_ticket = issued(retry);
    assert_eq!(retry_ticket, 2);
    assert_eq!(coordinator.descriptor().last_automatic_ticket, retry_ticket);
}

#[test]
fn source_changed_fixture_has_its_own_reason() {
    let coordinator = SourceCoordinator::new();
    let initial = open(&coordinator, source("A", 1));
    committed(coordinator.commit(initial));
    let descriptor = coordinator.descriptor();
    let automatic = issued(begin_automatic(&coordinator, &descriptor, source("A", 2)));

    coordinator.fixture_replace_source(99, source("A", 99));
    let (current, reason) = superseded(coordinator.commit(automatic));
    assert_eq!(reason, Reason::SourceChanged);
    assert_eq!(current.intent_counter, descriptor.intent_counter);
    assert_eq!(
        current.invalidation_counter,
        descriptor.invalidation_counter
    );
    assert_eq!(
        current.committed_open_ticket,
        descriptor.committed_open_ticket
    );
    assert_eq!(current.last_automatic_ticket, automatic);
}

#[test]
fn reason_precedence_is_deterministic() {
    let coordinator = SourceCoordinator::new();
    let initial = open(&coordinator, source("A", 1));
    committed(coordinator.commit(initial));
    let descriptor = coordinator.descriptor();
    let automatic = issued(begin_automatic(&coordinator, &descriptor, source("A", 2)));
    let _open = open(&coordinator, source("B", 1));
    coordinator.fixture_replace_source(99, source("B", 99));
    assert_reason(coordinator.commit(automatic), Reason::NewerOpen);

    let other = SourceCoordinator::new();
    let initial = open(&other, source("A", 1));
    committed(other.commit(initial));
    let first = issued(begin_automatic(&other, &other.descriptor(), source("A", 2)));
    let _second = issued(begin_automatic(&other, &other.descriptor(), source("A", 3)));
    other.fixture_replace_source(99, source("A", 99));
    assert_reason(other.commit(first), Reason::NewerAutomatic);

    let unknown = SourceCoordinator::new();
    assert_reason(unknown.commit(999), Reason::UnknownTicket);
}

#[test]
fn serde_contract_is_exact() {
    let descriptor = CoordinatorDescriptor {
        next_ticket: 7,
        intent_counter: 3,
        invalidation_counter: 1,
        latest_open: Some(4),
        committed_open_ticket: Some(2),
        generation: 5,
        committed_source: Some(source("A", 9)),
        last_automatic_ticket: 6,
    };
    let expected_descriptor = serde_json::json!({
        "nextTicket": 7,
        "intentCounter": 3,
        "invalidationCounter": 1,
        "latestOpen": 4,
        "committedOpenTicket": 2,
        "generation": 5,
        "committedSource": { "identity": { "asset": "A" }, "revision": 9 },
        "lastAutomaticTicket": 6
    });
    assert_eq!(
        serde_json::to_value(&descriptor).unwrap(),
        expected_descriptor
    );

    assert_eq!(
        serde_json::to_value(BeginOutcome::Rejected {
            descriptor: descriptor.clone(),
            reason: Reason::NoSource,
        })
        .unwrap(),
        serde_json::json!({
            "status": "rejected",
            "descriptor": expected_descriptor,
            "reason": "no_source"
        })
    );
    assert_eq!(
        serde_json::to_value(TerminalOutcome::Superseded {
            descriptor: descriptor.clone(),
            reason: Reason::NewerOpen,
        })
        .unwrap(),
        serde_json::json!({
            "status": "superseded",
            "descriptor": expected_descriptor,
            "reason": "newer_open"
        })
    );
    assert_eq!(
        serde_json::to_value(TerminalOutcome::Committed {
            descriptor: descriptor.clone(),
        })
        .unwrap(),
        serde_json::json!({
            "status": "committed",
            "descriptor": expected_descriptor
        })
    );
    assert_eq!(
        serde_json::to_value(TerminalOutcome::Failed {
            error: "x".to_string(),
            descriptor: descriptor.clone(),
        })
        .unwrap(),
        serde_json::json!({
            "status": "failed",
            "error": "x",
            "descriptor": expected_descriptor
        })
    );

    let issued_outcome = BeginOutcome::Issued {
        ticket: 7,
        descriptor: descriptor.clone(),
    };
    assert_eq!(
        serde_json::to_value(&issued_outcome).unwrap(),
        serde_json::json!({
            "status": "issued",
            "ticket": 7,
            "descriptor": expected_descriptor
        })
    );
}

#[test]
fn serde_roundtrips_cover_all_outcomes_reasons_and_null_source() {
    let temp = TempTestDir::new("serde_roundtrip");
    let root = temp.path().join("photos");
    fs::create_dir_all(&root).unwrap();
    let canonical_root = fs::canonicalize(&root).unwrap();
    let canonical_root_str = canonical_root.to_str().unwrap();

    // 1. Descriptor with committed_source: None (explicit JSON null)
    let null_descriptor = CoordinatorDescriptor {
        next_ticket: 0,
        intent_counter: 1,
        invalidation_counter: 1,
        latest_open: None,
        committed_open_ticket: None,
        generation: 1,
        committed_source: None,
        last_automatic_ticket: 0,
    };
    let expected_null_json = serde_json::json!({
        "nextTicket": 0,
        "intentCounter": 1,
        "invalidationCounter": 1,
        "latestOpen": null,
        "committedOpenTicket": null,
        "generation": 1,
        "committedSource": null,
        "lastAutomaticTicket": 0
    });
    let serialized_null = serde_json::to_value(&null_descriptor).unwrap();
    assert_eq!(serialized_null, expected_null_json);
    let roundtripped_null: CoordinatorDescriptor = serde_json::from_value(serialized_null).unwrap();
    assert_eq!(roundtripped_null, null_descriptor);

    // 2. Descriptor with real canonical Path SourceVersion
    let path_descriptor = CoordinatorDescriptor {
        next_ticket: 3,
        intent_counter: 2,
        invalidation_counter: 0,
        latest_open: None,
        committed_open_ticket: Some(1),
        generation: 2,
        committed_source: Some(path_source(&root, 4)),
        last_automatic_ticket: 2,
    };
    let expected_path_json = serde_json::json!({
        "nextTicket": 3,
        "intentCounter": 2,
        "invalidationCounter": 0,
        "latestOpen": null,
        "committedOpenTicket": 1,
        "generation": 2,
        "committedSource": {
            "identity": { "path": canonical_root_str },
            "revision": 4
        },
        "lastAutomaticTicket": 2
    });
    let serialized_path = serde_json::to_value(&path_descriptor).unwrap();
    assert_eq!(serialized_path, expected_path_json);
    let roundtripped_path: CoordinatorDescriptor = serde_json::from_value(serialized_path).unwrap();
    assert_eq!(roundtripped_path, path_descriptor);

    // 3. All Reason variants: exact snake_case JSON + roundtrip
    let reason_cases = [
        (Reason::Invalidated, "invalidated"),
        (Reason::NoSource, "no_source"),
        (Reason::NewerOpen, "newer_open"),
        (Reason::NewerAutomatic, "newer_automatic"),
        (Reason::SourceChanged, "source_changed"),
        (Reason::UnknownTicket, "unknown_ticket"),
    ];
    for (variant, expected_wire) in reason_cases {
        let encoded = serde_json::to_value(variant).unwrap();
        assert_eq!(encoded, serde_json::json!(expected_wire));
        let decoded: Reason = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, variant);
    }

    // 4. All AutomaticReason variants: exact snake_case JSON + roundtrip
    let auto_reason_cases = [
        (AutomaticReason::Refresh, "refresh"),
        (AutomaticReason::Recover, "recover"),
    ];
    for (variant, expected_wire) in auto_reason_cases {
        let encoded = serde_json::to_value(variant).unwrap();
        assert_eq!(encoded, serde_json::json!(expected_wire));
        let decoded: AutomaticReason = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, variant);
    }

    // 5. All BeginOutcome variants (including null source and every Reason)
    let begin_cases = vec![
        BeginOutcome::Issued {
            ticket: 1,
            descriptor: null_descriptor.clone(),
        },
        BeginOutcome::Issued {
            ticket: 2,
            descriptor: path_descriptor.clone(),
        },
        BeginOutcome::Rejected {
            descriptor: null_descriptor.clone(),
            reason: Reason::NoSource,
        },
        BeginOutcome::Rejected {
            descriptor: path_descriptor.clone(),
            reason: Reason::Invalidated,
        },
        BeginOutcome::Rejected {
            descriptor: path_descriptor.clone(),
            reason: Reason::NewerOpen,
        },
        BeginOutcome::Rejected {
            descriptor: path_descriptor.clone(),
            reason: Reason::NewerAutomatic,
        },
        BeginOutcome::Rejected {
            descriptor: path_descriptor.clone(),
            reason: Reason::SourceChanged,
        },
        BeginOutcome::Rejected {
            descriptor: null_descriptor.clone(),
            reason: Reason::UnknownTicket,
        },
    ];
    for outcome in begin_cases {
        let json = serde_json::to_string(&outcome).unwrap();
        let decoded: BeginOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, outcome);
    }

    // 6. All TerminalOutcome variants (including null source and every Reason)
    let terminal_cases = vec![
        TerminalOutcome::Committed {
            descriptor: path_descriptor.clone(),
        },
        TerminalOutcome::Superseded {
            descriptor: null_descriptor.clone(),
            reason: Reason::Invalidated,
        },
        TerminalOutcome::Superseded {
            descriptor: null_descriptor.clone(),
            reason: Reason::NoSource,
        },
        TerminalOutcome::Superseded {
            descriptor: path_descriptor.clone(),
            reason: Reason::NewerOpen,
        },
        TerminalOutcome::Superseded {
            descriptor: path_descriptor.clone(),
            reason: Reason::NewerAutomatic,
        },
        TerminalOutcome::Superseded {
            descriptor: path_descriptor.clone(),
            reason: Reason::SourceChanged,
        },
        TerminalOutcome::Superseded {
            descriptor: null_descriptor.clone(),
            reason: Reason::UnknownTicket,
        },
        TerminalOutcome::Failed {
            error: "io failure".to_string(),
            descriptor: null_descriptor,
        },
        TerminalOutcome::Failed {
            error: "scan failed".to_string(),
            descriptor: path_descriptor,
        },
    ];
    for outcome in terminal_cases {
        let json = serde_json::to_string(&outcome).unwrap();
        let decoded: TerminalOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, outcome);
    }
}

#[test]
fn path_identity_normalizes_canonical_dot_and_dotdot_segments() {
    let temp = TempTestDir::new("canonical_dotdot");
    let alpha = temp.path().join("alpha");
    let beta = alpha.join("beta");
    fs::create_dir_all(&beta).unwrap();

    let canonical = NativePathOrAssetId::from_path(&beta).unwrap();
    let with_dots = beta.join(".").join("..").join("beta").join(".");
    let normalized = NativePathOrAssetId::from_path(&with_dots).unwrap();
    assert_eq!(canonical, normalized);

    let sibling = NativePathOrAssetId::from_path(&alpha).unwrap();
    assert_ne!(canonical, sibling);

    // Path identity and Asset identity never compare equal even with the same text
    let canonical_str = fs::canonicalize(&beta)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let asset_same_text = NativePathOrAssetId::from_asset(canonical_str).unwrap();
    assert_ne!(canonical, asset_same_text);

    // Coordinator accepts automatic work when path is supplied via canonical vs ./.. form
    let coordinator = SourceCoordinator::new();
    let open_ticket = open(&coordinator, path_source(&with_dots, 1));
    committed(coordinator.commit(open_ticket));
    let mut fresh = coordinator.descriptor();
    fresh.committed_source = Some(path_source(&beta, 1));
    let auto_ticket = issued(begin_automatic(&coordinator, &fresh, path_source(&beta, 2)));
    let done = committed(coordinator.commit(auto_ticket));
    assert_eq!(done.committed_source, Some(path_source(&with_dots, 2)));
}

#[test]
fn path_identity_comparison_is_case_sensitive() {
    let temp = TempTestDir::new("case_sensitive");
    let upper = temp.path().join("CaseDir");
    let lower = temp.path().join("casedir");
    fs::create_dir_all(&upper).unwrap();
    fs::create_dir_all(&lower).unwrap();

    let canon_upper = fs::canonicalize(&upper).unwrap();
    let canon_lower = fs::canonicalize(&lower).unwrap();
    assert_ne!(
        canon_upper, canon_lower,
        "test requires distinct case-sensitive directory entries"
    );

    let id_upper = NativePathOrAssetId::from_path(&upper).unwrap();
    let id_lower = NativePathOrAssetId::from_path(&lower).unwrap();
    assert_ne!(id_upper, id_lower);
    assert_ne!(
        NativePathOrAssetId::from_asset("AssetA").unwrap(),
        NativePathOrAssetId::from_asset("asseta").unwrap()
    );

    // Coordinator treats differing case as distinct source identities
    let coordinator = SourceCoordinator::new();
    let open_ticket = open(&coordinator, path_source(&upper, 1));
    committed(coordinator.commit(open_ticket));
    let mut wrong_case_descriptor = coordinator.descriptor();
    wrong_case_descriptor.committed_source = Some(path_source(&lower, 1));
    let (_, reason) = rejected(begin_automatic(
        &coordinator,
        &wrong_case_descriptor,
        path_source(&lower, 2),
    ));
    assert_eq!(reason, Reason::SourceChanged);
}

#[cfg(unix)]
#[test]
fn path_identity_resolves_symlinks_to_canonical_target() {
    use std::os::unix::fs::symlink;

    let temp = TempTestDir::new("symlinks");
    let target = temp.path().join("real_target");
    fs::create_dir_all(&target).unwrap();
    let link = temp.path().join("alias_link");
    symlink(&target, &link).unwrap();

    let id_target = NativePathOrAssetId::from_path(&target).unwrap();
    let id_link = NativePathOrAssetId::from_path(&link).unwrap();
    assert_eq!(id_link, id_target);
    assert_eq!(
        serde_json::to_value(&id_link).unwrap(),
        serde_json::to_value(&id_target).unwrap()
    );

    // Coordinator treats symlink and canonical target as the exact same source identity
    let coordinator = SourceCoordinator::new();
    let open_ticket = open(&coordinator, path_source(&link, 1));
    committed(coordinator.commit(open_ticket));
    let mut target_desc = coordinator.descriptor();
    target_desc.committed_source = Some(path_source(&target, 1));
    let auto_ticket = issued(begin_automatic(
        &coordinator,
        &target_desc,
        path_source(&target, 2),
    ));
    let committed_desc = committed(coordinator.commit(auto_ticket));
    assert_eq!(committed_desc.committed_source, Some(path_source(&link, 2)));

    // Dangling symlink must fail closed visibly
    let dangling = temp.path().join("dangling_link");
    symlink(temp.path().join("does_not_exist"), &dangling).unwrap();
    let err = NativePathOrAssetId::from_path(&dangling).unwrap_err();
    assert!(
        matches!(err, PathIdentityError::Canonicalize { .. }),
        "expected Canonicalize error for dangling symlink, got {err:?}"
    );
    assert!(err.to_string().contains("cannot canonicalize"));
}

#[test]
fn path_identity_visibly_rejects_empty_asset_ids_and_invalid_paths() {
    for empty in ["", " ", "   \t\n  "] {
        let err = NativePathOrAssetId::from_asset(empty).unwrap_err();
        assert!(
            matches!(err, PathIdentityError::EmptyAssetId),
            "expected EmptyAssetId for {empty:?}, got {err:?}"
        );
        assert!(err.to_string().contains("must not be empty"));

        let serde_err =
            serde_json::from_value::<NativePathOrAssetId>(serde_json::json!({ "asset": empty }))
                .unwrap_err();
        assert!(serde_err.to_string().contains("must not be empty"));
    }

    let missing = std::env::temp_dir().join("rapidselect_spike1_definitely_missing_path");
    let err = NativePathOrAssetId::from_path(&missing).unwrap_err();
    assert!(
        matches!(err, PathIdentityError::Canonicalize { .. }),
        "expected Canonicalize error for missing path, got {err:?}"
    );
    assert!(err.to_string().contains("cannot canonicalize"));

    let serde_path_err = serde_json::from_value::<NativePathOrAssetId>(serde_json::json!({
        "path": missing.to_string_lossy()
    }))
    .unwrap_err();
    assert!(serde_path_err.to_string().contains("cannot canonicalize"));
}

#[cfg(unix)]
#[test]
fn path_identity_visibly_rejects_non_utf8_paths() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let temp = TempTestDir::new("non_utf8");
    let non_utf8_name = OsStr::from_bytes(b"folder_\xff_bad");
    let non_utf8_dir = temp.path().join(non_utf8_name);

    // 1. Existing non-UTF8 directory on filesystem -> canonicalize succeeds, UTF-8 check rejects visibly
    let created_on_fs = if cfg!(target_os = "linux") {
        fs::create_dir(&non_utf8_dir).expect("Linux filesystem should allow raw non-UTF8 dir name");
        true
    } else {
        fs::create_dir(&non_utf8_dir).is_ok()
    };
    if created_on_fs {
        let err = NativePathOrAssetId::from_path(&non_utf8_dir).unwrap_err();
        assert!(
            matches!(err, PathIdentityError::NonUtf8 { .. }),
            "expected NonUtf8 for existing non-UTF8 directory, got {err:?}"
        );
        assert!(err.to_string().contains("UTF-8"));

        // 2. UTF-8 symlink pointing to a non-UTF8 target -> canonical path is non-UTF8 and rejected visibly
        let utf8_link = temp.path().join("utf8_link_to_non_utf8");
        symlink(&non_utf8_dir, &utf8_link).unwrap();
        let link_err = NativePathOrAssetId::from_path(&utf8_link).unwrap_err();
        assert!(
            matches!(link_err, PathIdentityError::NonUtf8 { .. }),
            "expected NonUtf8 for UTF-8 symlink to non-UTF8 target, got {link_err:?}"
        );
        assert!(link_err.to_string().contains("UTF-8"));
    }

    // 3. Non-existent non-UTF8 path -> still visibly rejected as NonUtf8
    let missing_non_utf8 = temp.path().join(OsStr::from_bytes(b"missing_\xfe_bad"));
    let missing_err = NativePathOrAssetId::from_path(&missing_non_utf8).unwrap_err();
    assert!(
        matches!(missing_err, PathIdentityError::NonUtf8 { .. }),
        "expected NonUtf8 for missing non-UTF8 path, got {missing_err:?}"
    );
    assert!(missing_err.to_string().contains("UTF-8"));
}
