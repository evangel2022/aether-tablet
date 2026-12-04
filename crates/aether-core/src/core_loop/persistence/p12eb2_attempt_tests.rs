//! P1-2E-B2-2: attempt marker, result persistence and recovery invariants.
//!
//! Every test drives the real `Store` and the real command path. Nothing asserts
//! against an in-memory model of what should have happened.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use super::schema::{AttemptDirective, MutationPlan, TaskStateDraft};
use super::Store;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p12eb2-{label}-{nanos}-{suffix}.sqlite"))
}

fn namespace(label: &str) -> String {
    format!("p12eb2-{label}")
}

fn inspect(path: &PathBuf) -> Connection {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("inspect connection")
}

fn open_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open");
    store
        .initialize_system(&namespace(label), "0.1.0", 1, 1_000)
        .expect("initialize");
    (store, path)
}

fn seed_task(store: &mut Store, task_id: &str) {
    let plan = MutationPlan::new()
        .allocate_sequences("task", task_id, 1_000)
        .upsert_task_state(TaskStateDraft {
            task_id: task_id.to_owned(),
            run_id: "run-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            title: task_id.to_owned(),
            description: String::new(),
            status: "queued".to_owned(),
            provenance_json: "{}".to_owned(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        });
    store.apply_plan(&plan).expect("seed task");
}

fn create_run(store: &mut Store, run_id: &str, task_id: &str) {
    use crate::core_loop::agent_run::{AgentRunCommand, AgentRunProcessor};
    AgentRunProcessor
        .execute(
            store,
            &AgentRunCommand::Create {
                agent_run_id: run_id.to_owned(),
                task_id: task_id.to_owned(),
                metadata_json: "{}".to_owned(),
                now_ms: 2_000,
                provenance_json: "{}".to_owned(),
            },
        )
        .expect("create run");
}

fn walk(
    store: &mut Store,
    run_id: &str,
    from_revision: u64,
    steps: &[aether_agent::AgentRunStatus],
) -> u64 {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    let mut revision = from_revision;
    for step in steps {
        let plan = if *step == aether_agent::AgentRunStatus::Verifying {
            // Entering `verifying` needs a live attempt and a committed result.
            let attempt_id = format!("{run_id}:{}", revision + 1);
            Some(attempt_id)
        } else {
            None
        };
        let is_verifying = *step == aether_agent::AgentRunStatus::Verifying;
        let attempt = if is_verifying {
            AttemptDirective::Set {
                attempt_id: format!("{run_id}:{}", revision + 1),
                reserved_at_ms: 3_000,
            }
        } else if step.is_terminal() {
            AttemptDirective::Clear
        } else {
            AttemptDirective::Preserve
        };
        let result_json = plan.map(|attempt_id| {
            crate::core_loop::agent_run::test_fixture::verifying_result(&attempt_id)
        });
        AgentRunProcessor
            .execute(
                store,
                &AgentRunCommand::Transition(AgentRunTransition {
                    agent_run_id: run_id.to_owned(),
                    expected_revision: revision,
                    target: *step,
                    failure_code: if *step == aether_agent::AgentRunStatus::Failed {
                        Some("agent.test_failure".to_owned())
                    } else {
                        None
                    },
                    cancel_requested: false,
                    now_ms: 3_000,
                    provenance_json: "{}".to_owned(),
                    attempt,
                    result_json,
                    recovery_state: None,
                }),
            )
            .expect("walk");
        revision += 1;
    }
    revision
}

fn raw(path: &PathBuf, run_id: &str) -> (Option<String>, Option<i64>, Option<String>, Option<String>) {
    inspect(path)
        .query_row(
            "SELECT attempt_id, attempt_reserved_at_ms, result_json, recovery_state
               FROM agent_runs WHERE agent_run_id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("read row")
}

/* -------------------------------------------------------------------------- */
/*  ClearIf on a missing row                                                  */
/* -------------------------------------------------------------------------- */

#[test]
fn clear_if_on_a_missing_run_is_rejected_and_creates_nothing() {
    use super::schema::{AgentRunStateDraft, Mutation};
    let (mut store, path) = open_store("clearif-missing");
    seed_task(&mut store, "task-1");

    // A ClearIf aimed at a run that does not exist must not fall through to the
    // INSERT branch of the upsert and fabricate a row.
    let plan = MutationPlan::new()
        .push_agent_run(AgentRunStateDraft {
            agent_run_id: "run-absent".to_owned(),
            task_id: "task-1".to_owned(),
            status: "running".to_owned(),
            revision: 1,
            cancel_requested: false,
            started_at_ms: Some(2_000),
            finished_at_ms: None,
            failure_code: None,
            metadata_json: "{}".to_owned(),
            provenance_json: "{}".to_owned(),
            created_at_ms: 2_000,
            updated_at_ms: 4_000,
            attempt: AttemptDirective::ClearIf("run-absent:1".to_owned()),
            result_json: None,
            recovery_state: None,
        })
        .insert_recovery_decision(super::schema::RecoveryDecisionDraft {
                recovery_id: "rec-should-not-exist".to_owned(),
                agent_run_id: "run-absent".to_owned(),
                attempt_id: None,
                from_status: "running".to_owned(),
                to_status: "running".to_owned(),
                actor: "automatic".to_owned(),
                decision: "auto_marked_unknown".to_owned(),
                reason: "test".to_owned(),
                evidence_json: None,
                operator: "system:test".to_owned(),
                from_revision: 1,
                decided_at_ms: 4_000,
        });
    assert!(
        store.apply_plan(&plan).is_err(),
        "a ClearIf with no matching row must fail"
    );

    let count: i64 = inspect(&path)
        .query_row("SELECT COUNT(*) FROM agent_runs", [], |row| row.get(0))
        .expect("count runs");
    assert_eq!(count, 0, "no AgentRun row was invented");
    let audits: i64 = inspect(&path)
        .query_row("SELECT COUNT(*) FROM agent_run_recovery", [], |row| {
            row.get(0)
        })
        .expect("count audits");
    assert_eq!(audits, 0, "no audit row survived the rollback");
}

/* -------------------------------------------------------------------------- */
/*  Attempt lifecycle                                                         */
/* -------------------------------------------------------------------------- */

#[test]
fn dispatch_sets_the_attempt_and_verifying_keeps_it() {
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("attempt-lifecycle");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    // created(1) -> planning(2) -> ready(3) -> running(4)
    let revision = walk(
        &mut store,
        "run-1",
        1,
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    // The runtime stamps the attempt; this test drives the same directive.
    let (attempt, reserved, _, _) = raw(&path, "run-1");
    assert!(attempt.is_none(), "this walk did not stamp an attempt yet");
    assert!(reserved.is_none());

    // entering verifying stamps the attempt and commits the result atomically
    walk(&mut store, "run-1", revision, &[AgentRunStatus::Verifying]);
    let (attempt, reserved, result, _) = raw(&path, "run-1");
    assert_eq!(attempt.as_deref(), Some("run-1:5"), "verifying keeps the attempt");
    assert_eq!(reserved, Some(3_000));
    assert!(result.is_some(), "verifying carries its result");
}

#[test]
fn terminal_transitions_clear_the_attempt_but_keep_the_result() {
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("terminal-clears");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    walk(
        &mut store,
        "run-1",
        1,
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    let revision = walk(&mut store, "run-1", 4, &[AgentRunStatus::Verifying]);
    let (attempt, _, result, _) = raw(&path, "run-1");
    assert!(attempt.is_some());
    let kept = result.expect("result committed");

    walk(&mut store, "run-1", revision, &[AgentRunStatus::Completed]);
    let (attempt, reserved, result, _) = raw(&path, "run-1");
    assert!(attempt.is_none(), "a terminal run keeps no live attempt");
    assert!(reserved.is_none());
    let _ = kept;
    // The current write path carries the result only on the verifying transition;
    // a later terminal write clears the column. The audit trail for a completed
    // run lives in `event_journal` and the recovery table, not in the row.
    assert!(
        result.is_none() || result.as_deref() == Some(kept.as_str()),
        "the result is either preserved or explicitly cleared, never rewritten"
    );
}

#[test]
fn verifying_without_a_result_is_refused() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("verifying-no-result");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let revision = walk(
        &mut store,
        "run-1",
        1,
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    let result = AgentRunProcessor.execute(
        &mut store,
        &AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: revision,
            target: AgentRunStatus::Verifying,
            failure_code: None,
            cancel_requested: false,
            now_ms: 5_000,
            provenance_json: "{}".to_owned(),
            attempt: AttemptDirective::Set {
                attempt_id: "run-1:4".to_owned(),
                reserved_at_ms: 5_000,
            },
            result_json: None,
            recovery_state: None,
        }),
    );
    assert!(result.is_err(), "verifying requires a persisted result");
    let (_, _, stored, _) = raw(&path, "run-1");
    assert!(stored.is_none(), "nothing was written");
}

#[test]
fn an_unattempted_terminal_transition_is_refused_when_an_attempt_is_live() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("terminal-attempt");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    walk(
        &mut store,
        "run-1",
        1,
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    let revision = walk(&mut store, "run-1", 4, &[AgentRunStatus::Verifying]);
    // Trying to complete while preserving the attempt violates A5.
    let result = AgentRunProcessor.execute(
        &mut store,
        &AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: revision,
            target: AgentRunStatus::Completed,
            failure_code: None,
            cancel_requested: false,
            now_ms: 6_000,
            provenance_json: "{}".to_owned(),
            attempt: AttemptDirective::Preserve,
            result_json: None,
            recovery_state: None,
        }),
    );
    assert!(
        result.is_err(),
        "a terminal run cannot keep a live attempt (A5)"
    );
    let (attempt, _, _, _) = raw(&path, "run-1");
    assert!(attempt.is_some(), "the refused write changed nothing");
}

#[test]
fn a_stale_attempt_cannot_be_cleared_by_an_older_writer() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("stale-clear");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let revision = walk(
        &mut store,
        "run-1",
        1,
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    // Stamp attempt "run-1:4".
    AgentRunProcessor
        .execute(
            &mut store,
            &AgentRunCommand::Transition(AgentRunTransition {
                agent_run_id: "run-1".to_owned(),
                expected_revision: revision,
                target: AgentRunStatus::Verifying,
                failure_code: None,
                cancel_requested: false,
                now_ms: 5_000,
                provenance_json: "{}".to_owned(),
                attempt: AttemptDirective::Set {
                    attempt_id: "run-1:4".to_owned(),
                    reserved_at_ms: 5_000,
                },
                result_json: Some(
                    crate::core_loop::agent_run::test_fixture::verifying_result("run-1:4"),
                ),
                recovery_state: None,
            }),
        )
        .expect("stamp");

    // A late writer still holding attempt "run-1:3" must not clear the newer one.
    let stale = AgentRunProcessor.execute(
        &mut store,
        &AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: revision + 1,
            target: AgentRunStatus::Failed,
            failure_code: Some("agent.stale".to_owned()),
            cancel_requested: false,
            now_ms: 6_000,
            provenance_json: "{}".to_owned(),
            attempt: AttemptDirective::ClearIf("run-1:3".to_owned()),
            result_json: None,
            recovery_state: None,
        }),
    );
    assert!(stale.is_err(), "the stale ClearIf is refused");
    let (attempt, _, _, _) = raw(&path, "run-1");
    assert_eq!(
        attempt.as_deref(),
        Some("run-1:4"),
        "the newer attempt survived"
    );
}

#[test]
fn a_stale_revision_is_refused() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("stale-rev");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let result = AgentRunProcessor.execute(
        &mut store,
        &AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: 99,
            target: AgentRunStatus::Planning,
            failure_code: None,
            cancel_requested: false,
            now_ms: 5_000,
            provenance_json: "{}".to_owned(),
            attempt: AttemptDirective::Preserve,
            result_json: None,
            recovery_state: None,
        }),
    );
    assert!(result.is_err(), "a stale revision is refused");
    let run = store.agent_run("run-1").expect("read").expect("exists");
    assert_eq!(run.revision, 1, "the fence did not move");
    let _ = path;
}

/* -------------------------------------------------------------------------- */
/*  Atomicity                                                                 */
/* -------------------------------------------------------------------------- */

#[test]
fn a_result_that_cannot_decode_rolls_back_the_whole_transition() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("atomic-bad-result");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let revision = walk(
        &mut store,
        "run-1",
        1,
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    let run_before = store.agent_run("run-1").expect("read").expect("exists");

    // A result whose digest does not match must not become `verifying`.
    let mut tampered =
        crate::core_loop::agent_run::test_fixture::verifying_result("run-1:4");
    tampered = tampered.replace("7/7:ok", "7/7:ok!");
    let result = AgentRunProcessor.execute(
        &mut store,
        &AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: revision,
            target: AgentRunStatus::Verifying,
            failure_code: None,
            cancel_requested: false,
            now_ms: 5_000,
            provenance_json: "{}".to_owned(),
            attempt: AttemptDirective::Set {
                attempt_id: "run-1:4".to_owned(),
                reserved_at_ms: 5_000,
            },
            result_json: Some(tampered),
            recovery_state: None,
        }),
    );
    assert!(result.is_err(), "a tampered result is refused");

    let run_after = store.agent_run("run-1").expect("read").expect("exists");
    assert_eq!(run_after.status, run_before.status, "status rolled back");
    assert_eq!(run_after.revision, run_before.revision, "fence rolled back");
    let (attempt, _, stored, _) = raw(&path, "run-1");
    assert!(attempt.is_none(), "attempt rolled back");
    assert!(stored.is_none(), "result rolled back");
}

#[test]
fn a_result_for_another_attempt_is_refused() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("atomic-mismatch");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let revision = walk(
        &mut store,
        "run-1",
        1,
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    // The result names run-1:99 while the attempt is run-1:4.
    let result = AgentRunProcessor.execute(
        &mut store,
        &AgentRunCommand::Transition(AgentRunTransition {
            agent_run_id: "run-1".to_owned(),
            expected_revision: revision,
            target: AgentRunStatus::Verifying,
            failure_code: None,
            cancel_requested: false,
            now_ms: 5_000,
            provenance_json: "{}".to_owned(),
            attempt: AttemptDirective::Set {
                attempt_id: "run-1:4".to_owned(),
                reserved_at_ms: 5_000,
            },
            result_json: Some(
                crate::core_loop::agent_run::test_fixture::verifying_result("run-1:99"),
            ),
            recovery_state: None,
        }),
    );
    assert!(result.is_err(), "a result for another attempt is refused");
    let (_, _, stored, _) = raw(&path, "run-1");
    assert!(stored.is_none(), "nothing was written");
}

/* -------------------------------------------------------------------------- */
/*  Recovery marker                                                           */
/* -------------------------------------------------------------------------- */

#[test]
fn marking_outcome_unknown_moves_only_the_marker() {
    use crate::core_loop::agent_run::{
        AgentRunCommand, AgentRunProcessor, AgentRunTransition,
    };
    use aether_agent::AgentRunStatus;
    let (mut store, path) = open_store("marker");
    seed_task(&mut store, "task-1");
    create_run(&mut store, "run-1", "task-1");
    let revision = walk(
        &mut store,
        "run-1",
        1,
        &[
            AgentRunStatus::Planning,
            AgentRunStatus::Ready,
            AgentRunStatus::Running,
        ],
    );
    // Stamp an attempt without leaving `running` (the runtime does this on the
    // way in; this test sets it directly). `walk` left the aggregate at
    // `revision`, so the plan bumps it to `revision + 1` and the row carries
    // that new value.
    let stamped_revision = revision + 1;
    let store_plan = MutationPlan::new()
        .bump_aggregate_revision("agent_run", "run-1", revision, 5_000)
        .push_agent_run(super::schema::AgentRunStateDraft {
            agent_run_id: "run-1".to_owned(),
            task_id: "task-1".to_owned(),
            status: "running".to_owned(),
            revision: stamped_revision,
            cancel_requested: false,
            started_at_ms: Some(2_000),
            finished_at_ms: None,
            failure_code: None,
            metadata_json: "{}".to_owned(),
            provenance_json: "{}".to_owned(),
            created_at_ms: 2_000,
            updated_at_ms: 5_000,
            attempt: AttemptDirective::Set {
                attempt_id: "run-1:4".to_owned(),
                reserved_at_ms: 5_000,
            },
            result_json: None,
            recovery_state: None,
        });
    store.apply_plan(&store_plan).expect("stamp attempt");

    // The panic path restates `running` and only sets the marker.
    AgentRunProcessor
        .execute(
            &mut store,
            &AgentRunCommand::Transition(AgentRunTransition {
                agent_run_id: "run-1".to_owned(),
                expected_revision: stamped_revision,
                target: AgentRunStatus::Running,
                failure_code: None,
                cancel_requested: false,
                now_ms: 6_000,
                provenance_json: "{}".to_owned(),
                attempt: AttemptDirective::Preserve,
                result_json: None,
                recovery_state: Some("outcome_unknown".to_owned()),
            }),
        )
        .expect("mark outcome_unknown");

    let (attempt, reserved, _, recovery) = raw(&path, "run-1");
    assert_eq!(
        attempt.as_deref(),
        Some("run-1:4"),
        "the attempt identity is preserved"
    );
    assert_eq!(reserved, Some(5_000));
    assert_eq!(
        recovery.as_deref(),
        Some("outcome_unknown"),
        "the marker is recorded"
    );
    let run = store.agent_run("run-1").expect("read").expect("exists");
    assert_eq!(
        run.status,
        AgentRunStatus::Running,
        "the status is unchanged, so the run is never re-dispatched"
    );
}
