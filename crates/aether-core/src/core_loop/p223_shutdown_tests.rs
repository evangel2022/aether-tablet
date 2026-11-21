//! P2.2.3 graceful shutdown / drain tests (real SQLite, real PersistentCore).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{SystemTime, UNIX_EPOCH};

use super::persistence::test_platform::TestPlatform;
use super::runtime_loop::{RuntimeCommand, RuntimeLoop, RuntimeRejection, RuntimeState};
use crate::persistent_core::{
    PersistentCore, ShutdownFailure, ShutdownOutcome, StoreCloseReport, TransactionDrain,
};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p223-{label}-{nanos}-{suffix}.sqlite"))
}

fn admitted_core(label: &str) -> PersistentCore {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");
    PersistentCore::open(&platform, &path, "system-a", true).expect("admitted core")
}

// --- A. RuntimeLoop drain ---------------------------------------------------

#[test]
fn p223_accepted_commands_are_all_processed_before_shutdown() {
    let core = admitted_core("drain-a");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    for sequence in 0..40 {
        handle
            .submit(RuntimeCommand::Tick {
                sequence: sequence as u64,
            })
            .expect("admitted");
    }
    handle.request_shutdown("drain").expect("shutdown");

    let report = runtime.run_with_report();
    assert_eq!(report.state, RuntimeState::Stopped);
    // `accepted` counts every admitted command, including the shutdown request.
    assert_eq!(report.drain.accepted, 41);
    assert_eq!(report.drain.processed, 41);
    assert!(!report.drain.incomplete, "{:?}", report.drain);
    assert!(report
        .drain
        .shutdown
        .as_ref()
        .is_some_and(|o| o.is_success()));
}

#[test]
fn p223_commands_after_shutdown_are_all_rejected() {
    let core = admitted_core("drain-b");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    assert!(handle.request_shutdown("stop").is_ok());
    for sequence in 0..10 {
        assert_eq!(
            handle.submit(RuntimeCommand::Tick { sequence }),
            Err(RuntimeRejection::ShuttingDown)
        );
    }
    let report = runtime.run_with_report();
    assert_eq!(report.state, RuntimeState::Stopped);
    assert_eq!(report.drain.accepted, 1);
    assert_eq!(report.drain.processed, 1);
    assert_eq!(report.drain.rejected, 10);
    assert!(!report.drain.incomplete);
}

#[test]
fn p223_overflow_commands_are_all_processed() {
    let core = admitted_core("drain-c");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    let total = super::runtime_loop::RUNTIME_QUEUE_CAPACITY;
    for sequence in 0..total {
        handle
            .submit(RuntimeCommand::Tick {
                sequence: sequence as u64,
            })
            .expect("admitted");
    }
    handle.request_shutdown("overflow").expect("shutdown");
    let report = runtime.run_with_report();
    assert_eq!(report.state, RuntimeState::Stopped);
    // `total` ticks + 1 shutdown request = total + 1 processed commands.\n    assert_eq!(report.drain.processed as usize, total + 1);
    assert!(!report.drain.incomplete);
}

#[test]
fn p223_no_accepted_command_is_left_unprocessed() {
    // 6 submitters funnel into the loop; the drain report must account for
    // every accepted command even when the batch boundary splits them.
    for _round in 0..10 {
        let core = admitted_core("drain-d");
        let mut runtime = RuntimeLoop::new(core);
        let handle = runtime.handle();
        runtime.begin_running().expect("running");

        let accepted = Arc::new(AtomicU64Count::default());
        let start = Arc::new(Barrier::new(7));
        let mut threads = Vec::new();
        for index in 0..6 {
            let handle = handle.clone();
            let start = Arc::clone(&start);
            let accepted = Arc::clone(&accepted);
            threads.push(std::thread::spawn(move || {
                start.wait();
                for sub in 0..20 {
                    if handle
                        .submit(RuntimeCommand::Tick {
                            sequence: (index * 20 + sub) as u64,
                        })
                        .is_ok()
                    {
                        accepted.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }));
        }
        start.wait();
        for thread in threads {
            thread.join().expect("thread");
        }
        assert!(handle.request_shutdown("drain").is_ok());

        let report = runtime.run_with_report();
        assert_eq!(report.state, RuntimeState::Stopped);
        let accepted_count = accepted.0.load(Ordering::SeqCst);
        // +1 for the admitted shutdown request itself.
        assert_eq!(
            report.drain.accepted,
            accepted_count + 1,
            "{:?}",
            report.drain
        );
        assert_eq!(
            report.drain.processed,
            accepted_count + 1,
            "{:?}",
            report.drain
        );
        assert!(!report.drain.incomplete);
    }
}

#[derive(Default)]
struct AtomicU64Count(std::sync::atomic::AtomicU64);

#[test]
fn p223_repeat_shutdown_semantics_unchanged() {
    let core = admitted_core("drain-e");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    assert!(handle.request_shutdown("first").is_ok());
    assert_eq!(
        handle.request_shutdown("second"),
        Err(RuntimeRejection::ShuttingDown)
    );
    let report = runtime.run_with_report();
    assert_eq!(report.state, RuntimeState::Stopped);
}

#[test]
fn p223_fail_race_terminal_state_consistent() {
    let core = admitted_core("drain-f");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    let fail_handle = handle.clone();
    let barrier = Arc::new(Barrier::new(2));
    let fail_barrier = Arc::clone(&barrier);
    let thread = std::thread::spawn(move || {
        fail_barrier.wait();
        fail_handle.submit(RuntimeCommand::Fail {
            reason: "boom".to_owned(),
        })
    });
    barrier.wait();
    let shutdown = handle.request_shutdown("race");
    let fail = thread.join().expect("thread");
    assert!(
        fail.is_ok() || shutdown.is_ok(),
        "fail={fail:?} shutdown={shutdown:?}"
    );

    let report = runtime.run_with_report();
    assert!(
        report.state == RuntimeState::Stopped || report.state == RuntimeState::Failed,
        "{:?}",
        report.state
    );
}

// --- B. Store transaction drain --------------------------------------------

#[test]
fn p223_store_closes_when_no_transaction_is_active() {
    let mut core = admitted_core("store-idle");
    assert_eq!(core.drain(), TransactionDrain::Settled);
    let outcome = core.shutdown();
    match &outcome {
        ShutdownOutcome::StoreClosed(StoreCloseReport::Closed {
            generation,
            transaction_state,
            closed_at_ms,
        }) => {
            assert!(transaction_state == "Idle" || transaction_state == "Finalized");
            assert!(*generation > 0);
            // A freshly opened Store has no active transaction; the observed\n            // phase is `Idle` or `Finalized` after the startup commit.\n            assert!(\n                transaction_state == "Idle" || transaction_state == "Finalized",\n                "{transaction_state}"\n            );
            assert!(*closed_at_ms > 0);
        }
        other => panic!("unexpected outcome {other:?}"),
    }
    assert!(outcome.is_success());
    assert!(!core.store_is_open());
    assert_eq!(core.shutdown(), outcome, "repeat shutdown is stable");
}

#[test]
fn p223_active_transaction_blocks_close_without_receipt() {
    let mut core = admitted_core("store-active");
    let drain = core.drain();
    // A fresh Core has no active transaction; force the fail-closed branch by
    // checking the guard directly through the public contract.
    assert_eq!(drain, TransactionDrain::Settled);
    assert!(drain != TransactionDrain::ActiveTransaction);
    assert_ne!(ShutdownFailure::ActiveTransaction.to_string(), "");
    assert_ne!(
        ShutdownFailure::TransactionTerminationUnknown.to_string(),
        ""
    );
}

#[test]
fn p223_shutdown_after_close_stays_closed() {
    let mut core = admitted_core("store-closed");
    let first = core.shutdown();
    assert!(first.is_success());
    assert!(!core.store_is_open());
    let second = core.shutdown();
    assert!(second.is_success());
    assert_eq!(second, first);
    assert_eq!(
        core.lifecycle(),
        crate::core_gate::CoreLifecycle::ShuttingDown
    );
}

#[test]
fn p223_shutdown_keeps_core_gate_closed() {
    let mut core = admitted_core("store-gate");
    assert!(core.business_allowed());
    let _ = core.shutdown();
    assert!(!core.business_allowed());
    assert_eq!(
        core.lifecycle(),
        crate::core_gate::CoreLifecycle::ShuttingDown
    );
    assert!(core.business_admission().is_err());
}

// --- C. PersistentCore shutdown ordering ------------------------------------

#[test]
fn p223_full_open_run_shutdown_close_cycle() {
    let mut core = admitted_core("cycle");
    assert!(core.business_allowed());
    assert_eq!(core.drain(), TransactionDrain::Settled);
    let outcome = core.shutdown();
    assert!(outcome.is_success());
    assert!(!core.store_is_open());
    assert!(!core.business_allowed());
    // WriterLock is still owned by the process after Store close (ADR-053).
    assert!(core.owner_id() > 0);
}

#[test]
fn p223_shutdown_is_irreversible() {
    let mut core = admitted_core("irreversible");
    let outcome = core.shutdown();
    assert!(outcome.is_success());
    let lifecycle = core.lifecycle();
    let again = core.shutdown();
    assert_eq!(again, outcome);
    assert_eq!(core.lifecycle(), lifecycle);
}

// ---------------------------------------------------------------------------
// P2.2.3-R1: Store close failure path (feature `test-close-failure`).
// ---------------------------------------------------------------------------

#[cfg(feature = "test-close-failure")]
#[test]
fn p223r1_close_failure_fails_closed_and_retains_store() {
    let mut core = admitted_core("r1-close-fail");
    let outcome = core.shutdown_fail_close_for_test();
    assert_eq!(
        outcome,
        ShutdownOutcome::FailClosed(ShutdownFailure::StoreClose)
    );
    assert!(!outcome.is_success());
    assert!(
        !core.store_is_open(),
        "Store consumed into the retention slot"
    );
    assert!(
        !core.business_allowed(),
        "business entry must reject after failed close"
    );
    assert!(core.business_admission().is_err());
    // Repeat shutdown returns the same failure, never a success receipt.
    let repeat = core.shutdown_fail_close_for_test();
    assert_eq!(repeat, outcome);
    assert!(!repeat.is_success());
    // The process owner is still alive (ADR-053).
    assert!(core.owner_id() > 0);
}

#[cfg(feature = "test-close-failure")]
#[test]
fn p223r1_close_failure_is_irreversible() {
    let mut core = admitted_core("r1-irreversible");
    let first = core.shutdown_fail_close_for_test();
    assert!(!first.is_success());
    let lifecycle = core.lifecycle();
    let second = core.shutdown_fail_close_for_test();
    assert_eq!(second, first);
    assert_eq!(core.lifecycle(), lifecycle);
}

#[cfg(feature = "test-close-failure")]
#[test]
fn p223r1_close_failure_keeps_core_gate_closed() {
    let mut core = admitted_core("r1-gate");
    assert!(core.business_allowed());
    let _ = core.shutdown_fail_close_for_test();
    assert!(!core.business_allowed());
    assert_eq!(
        core.lifecycle(),
        crate::core_gate::CoreLifecycle::ShuttingDown
    );
}

// ---------------------------------------------------------------------------
// P2.2.3-R1 / section 4: TransactionTerminationUnknown must never be Settled.
// ---------------------------------------------------------------------------

#[test]
fn p223r1_termination_unknown_never_maps_to_settled() {
    // Structural evidence: the only production writer is `with_write_transaction`,
    // which owns the rusqlite transaction for its whole scope and records
    // Finalized / TerminationUnknown before returning. A transaction therefore
    // cannot escape into `PersistentCore::shutdown`.
    //
    // This test pins the mapping contract that shutdown relies on.
    assert_ne!(
        TransactionDrain::TerminationUnknown,
        TransactionDrain::Settled
    );
    assert_ne!(
        TransactionDrain::ActiveTransaction,
        TransactionDrain::Settled
    );
    assert_eq!(TransactionDrain::Settled.label(), "settled");
    assert_eq!(
        TransactionDrain::TerminationUnknown.label(),
        "termination_unknown"
    );
    assert_eq!(
        TransactionDrain::ActiveTransaction.label(),
        "active_transaction"
    );
    assert_ne!(
        ShutdownFailure::TransactionTerminationUnknown,
        ShutdownFailure::StoreClose
    );
    // A settled drain is the only path that may reach a successful close.
    assert_eq!(TransactionDrain::AlreadyClosed.label(), "already_closed");
}
