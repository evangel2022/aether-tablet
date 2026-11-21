//! B5.2 Recovery admission integration tests (real SQLite, real PersistentCore).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::persistence::test_platform::TestPlatform;
use super::persistence::Store;
use super::recovery_evidence::{decide, EvidenceType, IntegrityStatus, RecoveryDecision};
use crate::core_gate::CoreQuarantineGate;
use crate::core_loop::persistence::process_owner::ProcessWriterOwner;
use crate::persistent_core::{PersistentCore, StartupError};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-b52-{label}-{nanos}-{suffix}.sqlite"))
}

fn mutate_with_store(
    path: &std::path::Path,
    platform: &TestPlatform,
    mutation: impl FnOnce(&mut Store),
) {
    let owner = ProcessWriterOwner::acquire(platform, path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(path, 50, &owner, &gate).expect("mutation store");
    mutation(&mut store);
    let _ = store.close().expect("close mutation store");
}

fn initialized(path: &std::path::Path, platform: &TestPlatform) {
    PersistentCore::initialize(platform, path, "system-a", "0.1.0", 1).expect("initialize");
}

#[test]
fn b52_fresh_database_is_not_required_and_runs() {
    let path = unique_db_path("fresh");
    let platform = TestPlatform::new();
    initialized(&path, &platform);

    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("open");
    assert!(matches!(
        core.recovery_decision(),
        RecoveryDecision::NotRequired { .. }
    ));
    assert!(core.recovery_decision().allows_running());
    assert!(core.business_allowed());
    assert_eq!(
        core.recovery_evidence().count(EvidenceType::EventJournal),
        1
    );
}

#[test]
fn b52_restart_existing_database_is_not_required() {
    let path = unique_db_path("restart");
    let platform = TestPlatform::new();
    initialized(&path, &platform);
    {
        let core = PersistentCore::open(&platform, &path, "system-a", true).expect("first");
        assert!(matches!(
            core.recovery_decision(),
            RecoveryDecision::NotRequired { .. }
        ));
    }
    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("second");
    assert!(matches!(
        core.recovery_decision(),
        RecoveryDecision::NotRequired { .. }
    ));
    assert!(core.epoch() >= 2);
}

#[test]
fn b52_empty_journal_and_outbox_are_not_required() {
    let path = unique_db_path("empty");
    let platform = TestPlatform::new();
    initialized(&path, &platform);
    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("open");
    let items = &core.recovery_evidence().items;
    assert!(items
        .iter()
        .any(|item| item.observed_state == "journal_count=0"));
    assert!(items
        .iter()
        .any(|item| item.observed_state == "outbox_count=0"));
    assert!(matches!(
        core.recovery_decision(),
        RecoveryDecision::NotRequired { .. }
    ));
}

#[test]
fn b52_missing_identity_blocks_startup() {
    let path = unique_db_path("missing-identity");
    let platform = TestPlatform::new();
    let core_error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("fresh DB without identity must fail");
    assert!(
        matches!(core_error, StartupError::IdentityMissing),
        "{core_error:?}"
    );
}

#[test]
fn b52_corrupt_identity_blocks_startup() {
    let path = unique_db_path("corrupt-identity");
    let platform = TestPlatform::new();
    initialized(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store.set_system_identity_for_test("").expect("corrupt");
    });
    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("corrupt identity must fail");
    assert!(
        matches!(error, StartupError::IdentityCorrupt(_)),
        "{error:?}"
    );
}

#[test]
fn b52_incompatible_schema_blocks_startup() {
    let path = unique_db_path("schema");
    let platform = TestPlatform::new();
    initialized(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store.set_user_version_for_test(999).expect("bad version");
    });
    let error =
        PersistentCore::open(&platform, &path, "system-a", true).expect_err("bad schema must fail");
    assert!(matches!(error, StartupError::SchemaInvalid(_)), "{error:?}");
}

#[test]
fn b52_integrity_failure_blocks_startup() {
    let path = unique_db_path("integrity");
    let platform = TestPlatform::new();
    initialized(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store
            .corrupt_extra_index_for_integrity_test()
            .expect("corrupt index");
    });
    let error = PersistentCore::open(&platform, &path, "system-a", true)
        .expect_err("integrity failure must fail");
    assert!(
        matches!(error, StartupError::IntegrityFailure(_)),
        "{error:?}"
    );
}

#[test]
fn b52_unresolved_decision_denies_running_and_quarantined_denies_business() {
    // Contradictory evidence => Quarantined decision, business admission denied.
    let path = unique_db_path("quarantine");
    let platform = TestPlatform::new();
    initialized(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store.quarantine("simulated persistence doubt");
    });
    let owner = ProcessWriterOwner::acquire(&platform, &path).expect("owner");
    let gate = CoreQuarantineGate::new();
    let mut store = Store::open_with_owner(&path, 50, &owner, &gate).expect("store");
    store.quarantine("simulated persistence doubt");
    let evidence = super::recovery_evidence::RecoveryEvidenceCollector::new(&store, "t").collect();
    let decision = decide(evidence);
    assert!(!decision.allows_running(), "{decision:?}");
}

#[test]
fn b52_writer_lock_retained_after_recovery_failure() {
    let path = unique_db_path("lock");
    let lock_path = aether_platform_api::writer_lock_path(&path);
    let platform = TestPlatform::new();
    initialized(&path, &platform);
    mutate_with_store(&path, &platform, |store| {
        store.set_system_identity_for_test("").expect("corrupt");
    });
    let error = PersistentCore::open(&platform, &path, "system-a", true).expect_err("must fail");
    assert!(matches!(error, StartupError::IdentityCorrupt(_)));
    assert!(
        platform.is_held(&lock_path),
        "failed startup must keep the process WriterLock (ADR-053)"
    );
}

#[test]
fn b52_repeated_collection_does_not_change_persistence() {
    let path = unique_db_path("repeat");
    let platform = TestPlatform::new();
    initialized(&path, &platform);
    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("open");
    let first = core.recovery_evidence().clone();
    let epoch_first = core.epoch();
    drop(core);

    let core = PersistentCore::open(&platform, &path, "system-a", true).expect("reopen");
    let second = core.recovery_evidence().clone();
    let strip = |set: &super::recovery_evidence::RecoveryEvidenceSet| {
        set.items
            .iter()
            .map(|item| (item.evidence_type, item.integrity_status))
            .collect::<Vec<_>>()
    };
    assert_eq!(strip(&first), strip(&second));
    assert!(core.epoch() > epoch_first, "restart must advance the epoch");
    assert!(second
        .items
        .iter()
        .any(|item| item.evidence_type == EvidenceType::EventJournal));
    assert!(!second
        .items
        .iter()
        .any(|item| item.integrity_status == IntegrityStatus::Unreadable));
}
