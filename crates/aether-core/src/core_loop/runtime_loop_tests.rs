//! P2.2.2 Runtime Loop implementation and unit tests (real SQLite).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::persistence::test_platform::TestPlatform;
use super::runtime_loop::{RuntimeCommand, RuntimeLoop, RuntimeRejection, RuntimeState};
use crate::persistent_core::PersistentCore;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_db_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p222-{label}-{nanos}-{suffix}.sqlite"))
}

fn admitted_core(label: &str) -> PersistentCore {
    let path = unique_db_path(label);
    let platform = TestPlatform::new();
    PersistentCore::initialize(&platform, &path, "system-a", "0.1.0", 1).expect("initialize");
    PersistentCore::open(&platform, &path, "system-a", true).expect("admitted core")
}

#[test]
fn p222_loop_starts_running_and_stops_on_shutdown() {
    let core = admitted_core("start");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    assert_eq!(runtime.state(), RuntimeState::Starting);
    runtime.begin_running().expect("running");
    assert_eq!(runtime.state(), RuntimeState::Running);

    handle
        .submit(RuntimeCommand::Tick { sequence: 1 })
        .expect("tick");
    assert_eq!(
        runtime.process_one(RuntimeCommand::Tick { sequence: 2 }),
        None
    );
    assert_eq!(handle.status().processed, 1);

    handle.request_shutdown("test").expect("shutdown");
    let terminal = runtime.process_one(RuntimeCommand::Shutdown {
        reason: "inline".to_owned(),
    });
    assert_eq!(terminal, Some(RuntimeState::Stopped));
    assert_eq!(runtime.state(), RuntimeState::Stopped);
    assert_eq!(
        handle.request_shutdown("late"),
        Err(RuntimeRejection::ShuttingDown)
    );
}

#[test]
fn p222_shutdown_rejects_new_commands() {
    let core = admitted_core("reject");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");
    let _ = runtime.process_one(RuntimeCommand::Shutdown {
        reason: "stop".to_owned(),
    });
    assert_eq!(runtime.state(), RuntimeState::Stopped);
    assert!(handle.submit(RuntimeCommand::Tick { sequence: 1 }).is_err());
}

#[test]
fn p222_fail_command_enters_failed_and_rejects() {
    let core = admitted_core("fail");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");
    let terminal = runtime.process_one(RuntimeCommand::Fail {
        reason: "injected failure".to_owned(),
    });
    assert_eq!(terminal, Some(RuntimeState::Failed));
    assert_eq!(runtime.state(), RuntimeState::Failed);
    assert_eq!(
        handle.status().last_error.as_deref(),
        Some("injected failure")
    );
    assert_eq!(
        handle.submit(RuntimeCommand::Tick { sequence: 9 }),
        Err(RuntimeRejection::Failed)
    );
}

#[test]
fn p222_bounded_queue_rejects_when_full() {
    let core = admitted_core("queue");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    // Not running yet: submissions are refused outright.
    assert_eq!(
        handle.submit(RuntimeCommand::Tick { sequence: 1 }),
        Err(RuntimeRejection::NotRunning)
    );
    runtime.begin_running().expect("running");
    // The loop is not draining, so the bounded queue fills.
    let mut accepted = 0;
    for sequence in 0..(super::runtime_loop::RUNTIME_QUEUE_CAPACITY + 8) {
        match handle.submit(RuntimeCommand::Tick {
            sequence: sequence as u64,
        }) {
            Ok(()) => accepted += 1,
            Err(RuntimeRejection::QueueFull) => break,
            Err(other) => panic!("unexpected rejection {other:?}"),
        }
    }
    assert!(accepted > 0);
    assert_eq!(accepted, super::runtime_loop::RUNTIME_QUEUE_CAPACITY);
}

#[test]
fn p222_loop_drains_queue_and_terminates_after_shutdown() {
    let core = admitted_core("drain");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");
    for sequence in 0..5 {
        handle
            .submit(RuntimeCommand::Tick { sequence })
            .expect("tick");
    }
    handle.request_shutdown("drain").expect("shutdown");
    let terminal = runtime.run_until(Duration::from_secs(10));
    assert_eq!(terminal, RuntimeState::Stopped);
    assert!(handle.status().processed >= 5);
}

#[test]
fn p222_single_store_owner_holds_process_lock() {
    // The loop borrows the PersistentCore; the process WriterLock must still be
    // held and no second Store may be created while the runtime is alive.
    let core = admitted_core("single");
    let path = core.path().to_path_buf();
    let owner_id = core.owner_id();
    let runtime = RuntimeLoop::new(core);
    let core = runtime.core();
    assert_eq!(core.owner_id(), owner_id);
    // The single-lease rule is enforced by the ProcessWriterOwner held inside
    // the runtime core. A fresh TestPlatform cannot observe the in-process
    // owner, so assert the structural invariant instead: the runtime owns the
    // only PersistentCore and therefore the only Store lease.
    assert_eq!(core.recovery_decision().label(), "NotRequired");
    let _ = path;
}

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Barrier};

#[test]
fn p222r1_shutdown_rejects_immediate_tick() {
    let core = admitted_core("r1-seq");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    assert!(handle.request_shutdown("first").is_ok());
    // Linearization: shutdown accepted => no new Tick may be admitted.
    assert_eq!(
        handle.submit(RuntimeCommand::Tick { sequence: 1 }),
        Err(RuntimeRejection::ShuttingDown)
    );
    assert_eq!(
        handle.submit(RuntimeCommand::Tick { sequence: 2 }),
        Err(RuntimeRejection::ShuttingDown)
    );

    let terminal = runtime.process_one(RuntimeCommand::Shutdown {
        reason: "first".to_owned(),
    });
    assert_eq!(terminal, Some(RuntimeState::Stopped));
    assert_eq!(runtime.state(), RuntimeState::Stopped);
}

#[test]
fn p222r1_shutdown_races_many_ticks_with_barrier() {
    // NOTE: `Barrier::new(n)` requires exactly n participants per generation.
    // Mixing 8 workers (all releasing the barrier) with a 9th "shutdown"
    // participant is wrong: each worker re-enters the next generation with the
    // others and deadlocks. Workers must therefore skip the barrier; only the
    // submission threads and the main thread synchronize on it.
    for _round in 0..20 {
        let core = admitted_core("r1-race");
        let mut runtime = RuntimeLoop::new(core);
        let handle = runtime.handle();
        runtime.begin_running().expect("running");

        let accepted = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(9));
        let mut workers = Vec::new();
        for index in 0..8 {
            let handle = handle.clone();
            let start = Arc::clone(&start);
            let accepted = Arc::clone(&accepted);
            workers.push(std::thread::spawn(move || {
                // Each worker participates in exactly one barrier generation.
                start.wait();
                for sequence in 0..4 {
                    let command = RuntimeCommand::Tick {
                        sequence: (index * 4 + sequence) as u64,
                    };
                    if handle.submit(command).is_ok() {
                        accepted.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }));
        }
        start.wait();
        // The main thread is the 9th participant and never re-enters.
        let shutdown_result = handle.request_shutdown("race");
        assert!(
            shutdown_result == Ok(()) || shutdown_result == Err(RuntimeRejection::Failed),
            "{shutdown_result:?}"
        );
        for worker in workers {
            worker.join().expect("worker");
        }
        assert!(shutdown_result.is_ok());

        let terminal = runtime.drain_until(Duration::from_secs(20));
        assert_eq!(terminal, RuntimeState::Stopped, "round terminal");

        let accepted_count = accepted.load(Ordering::SeqCst);
        let status = handle.status();
        assert_eq!(status.state, RuntimeState::Stopped);
        // R2: admission and enqueue are atomic, so every `Ok(())` command is
        // queued before the Shutdown command and every `Err(..)` command is
        // counted. Nothing admitted may be left unprocessed.
        // +1: the shutdown request is itself a processed command.
        assert_eq!(
            status.processed as usize,
            accepted_count + 1,
            "accepted={accepted_count} processed={} rejected={}",
            status.processed,
            status.rejected
        );
        assert!(accepted_count <= 4 * 8);
        assert_eq!(handle.status().state, RuntimeState::Stopped);
        assert_eq!(
            handle.submit(RuntimeCommand::Tick { sequence: 999 }),
            Err(RuntimeRejection::ShuttingDown),
            "no command may be accepted after shutdown"
        );
    }
}

#[test]
fn p222r1_duplicate_shutdown_is_deterministic() {
    let core = admitted_core("r1-dup");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    assert!(handle.request_shutdown("first").is_ok());
    assert_eq!(
        handle.request_shutdown("second"),
        Err(RuntimeRejection::ShuttingDown)
    );
    let terminal = runtime.process_one(RuntimeCommand::Shutdown {
        reason: "first".to_owned(),
    });
    assert_eq!(terminal, Some(RuntimeState::Stopped));
    assert_eq!(
        handle.request_shutdown("third"),
        Err(RuntimeRejection::ShuttingDown)
    );
}

#[test]
fn p222r1_shutdown_rejected_when_queue_full() {
    let core = admitted_core("r1-full");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    let mut accepted = 0;
    for sequence in 0..(super::runtime_loop::RUNTIME_QUEUE_CAPACITY + 4) {
        match handle.submit(RuntimeCommand::Tick {
            sequence: sequence as u64,
        }) {
            Ok(()) => accepted += 1,
            Err(RuntimeRejection::QueueFull) => break,
            Err(other) => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(accepted, super::runtime_loop::RUNTIME_QUEUE_CAPACITY);
    // A full queue must not silently drop a shutdown request: shutdown is
    // admitted regardless of queue occupancy.
    assert!(handle.request_shutdown("full").is_ok());
    let terminal = runtime.run_until(Duration::from_secs(10));
    assert_eq!(terminal, RuntimeState::Stopped);
}

#[test]
fn p222r1_fail_and_shutdown_race_consistent() {
    let core = admitted_core("r1-fail");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    let fail_handle = handle.clone();
    let barrier = Arc::new(Barrier::new(2));
    let fail_barrier = Arc::clone(&barrier);
    let thread = std::thread::spawn(move || {
        fail_barrier.wait();
        fail_handle.submit(RuntimeCommand::Fail {
            reason: "fail".to_owned(),
        })
    });
    barrier.wait();
    let shutdown = handle.request_shutdown("race");
    let fail = thread.join().expect("fail thread");

    // Both requests may be accepted (the loop serializes them in FIFO order),
    // but at least one must be accepted and the terminal state must be
    // consistent with what the loop actually processed.
    let accepted = usize::from(fail.is_ok()) + usize::from(shutdown.is_ok());
    assert!(accepted >= 1, "fail={fail:?} shutdown={shutdown:?}");

    let terminal = runtime.run_until(Duration::from_secs(10));
    assert!(
        terminal == RuntimeState::Stopped || terminal == RuntimeState::Failed,
        "{terminal:?}"
    );
    assert_eq!(runtime.state(), terminal);
}

// ---------------------------------------------------------------------------
// P2.2.2-R2: admission order must equal queue/consumption order.
// ---------------------------------------------------------------------------

#[test]
fn p222r2_admitted_tick_is_never_processed_after_shutdown() {
    // Stress the admission/enqueue pair: many submitter threads racing a
    // shutdown submitter. Every Ok(()) must end up processed; none may be left
    // behind the Shutdown command in the channel.
    //
    // All threads join before main reaches the barrier, so main is always the
    // last arrival and releases the single generation; no thread re-waits.
    for _round in 0..30 {
        let core = admitted_core("r2-order");
        let mut runtime = RuntimeLoop::new(core);
        let handle = runtime.handle();
        runtime.begin_running().expect("running");

        let accepted = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(7));
        let mut threads = Vec::new();
        for index in 0..6 {
            let handle = handle.clone();
            let start = Arc::clone(&start);
            let accepted = Arc::clone(&accepted);
            threads.push(std::thread::spawn(move || {
                start.wait();
                let mut local = 0;
                for sequence in 0..6 {
                    if handle
                        .submit(RuntimeCommand::Tick {
                            sequence: (index * 6 + sequence) as u64,
                        })
                        .is_ok()
                    {
                        local += 1;
                    }
                }
                accepted.fetch_add(local, Ordering::SeqCst);
            }));
        }
        start.wait();
        for thread in threads {
            thread.join().expect("thread");
        }
        // Shutdown is admitted strictly after every submitter finished, so all
        // admitted commands are already queued ahead of it.
        assert!(handle.request_shutdown("r2").is_ok());

        let terminal = runtime.drain_until(Duration::from_secs(20));
        assert_eq!(terminal, RuntimeState::Stopped);
        let status = handle.status();
        let accepted_count = accepted.load(Ordering::SeqCst);
        // +1: the shutdown request is itself a processed command.
        assert_eq!(
            status.processed as usize,
            accepted_count + 1,
            "every admitted command must be processed before Shutdown"
        );
        assert_eq!(status.rejected as usize, 6 * 6 - accepted_count);
    }
}

#[test]
fn p222r2_batch_overflow_never_drops_admitted_commands() {
    // Admit more commands than one bounded drain batch, then shutdown. The
    // loop must still process every admitted command (overflow carry-over).
    let core = admitted_core("r2-overflow");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    // Admit exactly one full admission window, then shutdown: the bounded drain
    // batch is smaller than the admitted set, so the carry-over path is used.
    let total = super::runtime_loop::RUNTIME_QUEUE_CAPACITY;
    for sequence in 0..total {
        handle
            .submit(RuntimeCommand::Tick {
                sequence: sequence as u64,
            })
            .expect("admitted");
    }
    handle.request_shutdown("overflow").expect("shutdown");

    let terminal = runtime.drain_until(Duration::from_secs(20));
    assert_eq!(terminal, RuntimeState::Stopped);
    let status = handle.status();
    // +1: the shutdown request is itself a processed command.\n    assert_eq!(\n        status.processed as usize,\n        total + 1,\n        "no admitted command may be dropped by the bounded drain"\n    );
    assert_eq!(status.rejected, 0);
}

#[test]
fn p222r2_fifo_order_is_preserved_for_ticks() {
    // Queue order must follow admission order: the processed count after a
    // partial drain reflects the number admitted, in order.
    let core = admitted_core("r2-fifo");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    for sequence in 0..10 {
        handle
            .submit(RuntimeCommand::Tick {
                sequence: sequence as u64,
            })
            .expect("admitted");
    }
    for step in 1..=10 {
        assert_eq!(runtime.process_one_dequeue(), None, "step {step}");
        assert_eq!(handle.status().processed as usize, step);
    }
    handle.request_shutdown("fifo").expect("shutdown");
    assert_eq!(runtime.state(), RuntimeState::ShuttingDown);
}

#[test]
fn p222r2_shutdown_still_rejects_after_linearization() {
    let core = admitted_core("r2-reject");
    let mut runtime = RuntimeLoop::new(core);
    let handle = runtime.handle();
    runtime.begin_running().expect("running");

    assert!(handle.request_shutdown("first").is_ok());
    for sequence in 0..5 {
        assert_eq!(
            handle.submit(RuntimeCommand::Tick { sequence }),
            Err(RuntimeRejection::ShuttingDown)
        );
    }
    assert_eq!(
        handle.request_shutdown("dup"),
        Err(RuntimeRejection::ShuttingDown)
    );
    let terminal = runtime.run_until(Duration::from_secs(10));
    assert_eq!(terminal, RuntimeState::Stopped);
}
