//! Process-level fault-test helper.
//!
//! This is not a normal test. It is a test binary driven by
//! `tools/persistence-fault-tests/run-fault-verification.ps1`:
//!
//! - `AETHER_FAULT_MODE` selects the operation;
//! - `AETHER_FAULT_DB` supplies the isolated temp database path;
//! - optional `AETHER_FAULT_BACKUP`, `AETHER_FAULT_RESTORE` and
//!   `AETHER_FAULT_COUNT` supply additional paths/counts.
//!
//! The helper deliberately uses no filesystem, process or network APIs. The
//! PowerShell driver owns file creation/corruption/permissions and process
//! termination.

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use super::{
    payload_fingerprint, CommandRequest, IdempotentCommand, MutationPlan, PersistenceError, Store,
};
use rusqlite::Connection;
use serde_json::json;

fn signal(line: &str) {
    println!("{line}");
    let _ = io::stdout().flush();
}

fn path_from(name: &str) -> PathBuf {
    PathBuf::from(env::var(name).unwrap_or_else(|_| panic!("{name} is unavailable")))
}

fn command(key: &str, payload: serde_json::Value) -> CommandRequest {
    CommandRequest {
        scope: "fault-test".to_owned(),
        idempotency_key: key.to_owned(),
        command_identity: "fault.command/v1".to_owned(),
        payload,
    }
}

fn seed(store: &mut Store) {
    store
        .initialize_system("fault-system", "0.1.0", 1, 1_000)
        .expect("initialize");
}

fn idempotent(request: &CommandRequest, response: &str, plan: MutationPlan) -> IdempotentCommand {
    IdempotentCommand {
        request: request.clone(),
        response_json: response.to_owned(),
        plan,
    }
}

fn run_seed(db: &PathBuf) {
    let mut store = Store::open(db).expect("open seed store");
    seed(&mut store);
    let request = command("seed-command", json!({"kind": "seed"}));
    let outcome = store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"seeded\":true}",
                MutationPlan::new()
                    .allocate_sequences("task", "task-seed", 1_100)
                    .bump_system_revision(0, 1_100),
            ),
            1_100,
        )
        .expect("seed command");
    signal(&format!(
        "SEED_REVISION={} REPLAYED={}",
        outcome.committed_revision, outcome.replayed
    ));
}

fn print_summary(db: &PathBuf) {
    let store = match Store::open(db) {
        Ok(store) => store,
        Err(error) => {
            signal(&format!("SUMMARY_OPEN_ERR={error}"));
            return;
        }
    };
    let revision = store.system_revision().unwrap_or(u64::MAX);
    let fingerprint = payload_fingerprint(&json!({"kind": "seed"}));
    let record = store
        .lookup_idempotency("fault-test", "seed-command")
        .ok()
        .flatten();
    let crash_record = store
        .lookup_idempotency("fault-test", "crash-command")
        .ok()
        .flatten();
    drop(store);

    let connection = match Connection::open(db) {
        Ok(connection) => connection,
        Err(error) => {
            signal(&format!("SUMMARY_DB_ERR={error}"));
            return;
        }
    };
    let global_next: i64 = connection
        .query_row(
            "SELECT next_global_sequence FROM global_sequence WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap_or(-1);
    let aggregate_next: i64 = connection
        .query_row(
            "SELECT next_sequence FROM aggregate_sequences
             WHERE aggregate_type = 'task' AND aggregate_id = 'task-seed'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(-1);
    let aggregate_count: i64 = connection
        .query_row("SELECT COUNT(*) FROM aggregate_sequences", [], |row| {
            row.get(0)
        })
        .unwrap_or(-1);
    let idempotency_count: i64 = connection
        .query_row("SELECT COUNT(*) FROM command_idempotency", [], |row| {
            row.get(0)
        })
        .unwrap_or(-1);
    let record_text = record.map_or_else(
        || "none".to_owned(),
        |record| {
            format!(
                "{}|{}|{}|{}",
                record.status,
                record.committed_revision,
                record.request_fingerprint,
                record.response_json
            )
        },
    );
    let crash_text = crash_record.map_or_else(
        || "none".to_owned(),
        |record| {
            format!(
                "{}|{}|{}|{}",
                record.status,
                record.committed_revision,
                record.request_fingerprint,
                record.response_json
            )
        },
    );
    signal(&format!(
        "SUMMARY revision={revision} global_next={global_next} aggregate_next={aggregate_next} aggregate_count={aggregate_count} idempotency_count={idempotency_count} expected_fingerprint={fingerprint} seed_record={record_text} crash_record={crash_text}"
    ));
}

fn initialize_only(db: &PathBuf) {
    let mut store = Store::open(db).expect("open init store");
    seed(&mut store);
    signal("INIT_OK");
}

fn open_probe(db: &PathBuf) {
    match Store::open(db) {
        Ok(store) => signal(&format!(
            "OPEN_OK version={}",
            store.schema_version().unwrap_or(u32::MAX)
        )),
        Err(error) => signal(&format!("OPEN_ERR={error}")),
    }
}

fn write_probe(db: &PathBuf) {
    let mut store = match Store::open(db) {
        Ok(store) => store,
        Err(error) => {
            signal(&format!("WRITE_OPEN_ERR={error}"));
            return;
        }
    };
    match store.bump_system_revision(store.system_revision().unwrap_or(0), 5_000) {
        Ok(revision) => signal(&format!("WRITE_OK revision={revision}")),
        Err(error) => signal(&format!("WRITE_ERR={error}")),
    }
}

fn pre_commit_hold(db: &PathBuf) {
    let mut store = Store::open(db).expect("open pre-commit store");
    seed(&mut store);
    let plan = MutationPlan::new()
        .allocate_sequences("task", "task-crash", 2_000)
        .bump_system_revision(0, 2_000);
    store
        .apply_plan_with_test_hook(&plan, || {
            signal("SYNC_PRE_COMMIT");
            thread::sleep(Duration::from_secs(30));
        })
        .expect("pre-commit plan");
}

fn post_commit_hold(db: &PathBuf) {
    let mut store = Store::open(db).expect("open post-commit store");
    seed(&mut store);
    let request = command("crash-command", json!({"kind": "crash-after-commit"}));
    let outcome = store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"committed\":true}",
                MutationPlan::new()
                    .allocate_sequences("task", "task-crash", 2_100)
                    .bump_system_revision(0, 2_100),
            ),
            2_100,
        )
        .expect("post-commit command");
    let _ = outcome;
    signal("SYNC_POST_COMMIT");
    thread::sleep(Duration::from_secs(30));
}

fn migration_before_hold() {
    signal("SYNC_BEFORE_MIGRATION");
    thread::sleep(Duration::from_secs(30));
}

fn migration_after_hold(db: &PathBuf) {
    let store = Store::open(db).expect("open migrated store");
    signal(&format!(
        "SYNC_AFTER_MIGRATION version={}",
        store.schema_version().unwrap_or(u32::MAX)
    ));
    thread::sleep(Duration::from_secs(30));
}

fn replay(db: &PathBuf) {
    let mut store = Store::open(db).expect("open replay store");
    let request = command("crash-command", json!({"kind": "crash-after-commit"}));
    match store.execute_idempotent(
        &idempotent(&request, "{\"ignored\":true}", MutationPlan::new()),
        9_000,
    ) {
        Ok(outcome) => signal(&format!(
            "REPLAY_OK replayed={} revision={} response={}",
            outcome.replayed, outcome.committed_revision, outcome.response_json
        )),
        Err(error) => signal(&format!("REPLAY_ERR={error}")),
    }
}

fn conflict(db: &PathBuf) {
    let mut store = Store::open(db).expect("open conflict store");
    let request = command("crash-command", json!({"kind": "different-payload"}));
    match store.execute_idempotent(
        &idempotent(&request, "{\"unexpected\":true}", MutationPlan::new()),
        9_001,
    ) {
        Ok(outcome) => signal(&format!(
            "CONFLICT_UNEXPECTED_OK replayed={}",
            outcome.replayed
        )),
        Err(PersistenceError::IdempotencyConflict { .. }) => signal("CONFLICT_OK"),
        Err(error) => signal(&format!("CONFLICT_OTHER_ERR={error}")),
    }
}

fn idempotent_same(db: &PathBuf) {
    let mut store = Store::open(db).expect("open idempotent store");
    let request = command("concurrent-command", json!({"kind": "same"}));
    match store.execute_idempotent(
        &idempotent(
            &request,
            "{\"same\":true}",
            MutationPlan::new().bump_system_revision(0, 3_000),
        ),
        3_000,
    ) {
        Ok(outcome) => signal(&format!(
            "IDEM_SAME_OK replayed={} revision={}",
            outcome.replayed, outcome.committed_revision
        )),
        Err(error) => signal(&format!("IDEM_SAME_ERR={error}")),
    }
}

fn idempotent_different(db: &PathBuf) {
    let mut store = Store::open(db).expect("open conflict store");
    let request = command("concurrent-command", json!({"kind": "different"}));
    match store.execute_idempotent(
        &idempotent(&request, "{\"unexpected\":true}", MutationPlan::new()),
        3_001,
    ) {
        Ok(outcome) => signal(&format!(
            "IDEM_DIFF_UNEXPECTED_OK replayed={}",
            outcome.replayed
        )),
        Err(PersistenceError::IdempotencyConflict { .. }) => signal("IDEM_DIFF_CONFLICT_OK"),
        Err(error) => signal(&format!("IDEM_DIFF_OTHER_ERR={error}")),
    }
}

fn allocations(db: &PathBuf) {
    let count: usize = env::var("AETHER_FAULT_COUNT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4);
    let mut store = Store::open(db).expect("open allocation store");
    for _ in 0..count {
        match store.allocate_sequences("task", "task-concurrent", 4_000) {
            Ok(allocation) => signal(&format!(
                "ALLOC global={} aggregate={}",
                allocation.global_sequence, allocation.aggregate_sequence
            )),
            Err(error) => {
                signal(&format!("ALLOC_ERR={error}"));
                return;
            }
        }
    }
}

fn writer_hold(db: &PathBuf) {
    let mut store = Store::open(db).expect("open writer store");
    let plan = MutationPlan::new()
        .allocate_sequences("task", "task-hold", 5_000)
        .bump_system_revision(0, 5_000);
    store
        .apply_plan_with_test_hook(&plan, || {
            signal("SYNC_WRITE_HELD");
            thread::sleep(Duration::from_secs(30));
        })
        .expect("writer plan");
}

fn writer_hold_then_commit(db: &PathBuf) {
    let mut store = Store::open(db).expect("open writer store");
    let plan = MutationPlan::new()
        .allocate_sequences("task", "task-hold", 5_000)
        .bump_system_revision(0, 5_000);
    store
        .apply_plan_with_test_hook(&plan, || {
            signal("SYNC_WRITE_HELD");
            thread::sleep(Duration::from_secs(2));
        })
        .expect("writer plan");
}

fn writer_busy(db: &PathBuf) {
    let mut store = Store::open_with_busy_timeout(db, 100).expect("open busy store");
    match store.bump_system_revision(0, 5_100) {
        Ok(revision) => signal(&format!("BUSY_UNEXPECTED_OK revision={revision}")),
        Err(error) => signal(&format!("BUSY_ERR={error}")),
    }
}

fn read_revision(db: &PathBuf) {
    match Store::open_read_only(db) {
        Ok(store) => signal(&format!(
            "READ_OK revision={}",
            store.system_revision().unwrap_or(u64::MAX)
        )),
        Err(error) => signal(&format!("READ_ERR={error}")),
    }
}

fn backup(db: &PathBuf) {
    let store = Store::open(db).expect("open backup store");
    let target = path_from("AETHER_FAULT_BACKUP");
    match store.backup_to(&target) {
        Ok(report) => signal(&format!(
            "BACKUP_OK integrity={} path={}",
            report.integrity_verified, report.backup_path
        )),
        Err(error) => signal(&format!("BACKUP_ERR={error}")),
    }
}

fn backup_active_wal(db: &PathBuf) {
    let mut store = Store::open(db).expect("open backup store");
    seed(&mut store);
    let request = command("backup-command", json!({"kind": "backup"}));
    store
        .execute_idempotent(
            &idempotent(
                &request,
                "{\"backup\":true}",
                MutationPlan::new()
                    .allocate_sequences("task", "task-backup", 6_000)
                    .bump_system_revision(0, 6_000),
            ),
            6_000,
        )
        .expect("backup command");
    let target = path_from("AETHER_FAULT_BACKUP");
    match store.backup_to(&target) {
        Ok(report) => signal(&format!(
            "BACKUP_ACTIVE_OK integrity={} path={}",
            report.integrity_verified, report.backup_path
        )),
        Err(error) => signal(&format!("BACKUP_ACTIVE_ERR={error}")),
    }
}

fn restore(db: &PathBuf) {
    let backup_path = path_from("AETHER_FAULT_BACKUP");
    let restore_path = path_from("AETHER_FAULT_RESTORE");
    let _ = db;
    let platform = super::test_platform::TestPlatform::new();
    match Store::restore_to_new(&backup_path, &restore_path, &platform) {
        Ok(store) => signal(&format!(
            "RESTORE_OK revision={} version={}",
            store.system_revision().unwrap_or(u64::MAX),
            store.schema_version().unwrap_or(u32::MAX)
        )),
        Err(error) => signal(&format!("RESTORE_ERR={error}")),
    }
}

fn restore_expect_fail(db: &PathBuf) {
    let backup_path = path_from("AETHER_FAULT_BACKUP");
    let restore_path = path_from("AETHER_FAULT_RESTORE");
    let _ = db;
    let platform = super::test_platform::TestPlatform::new();
    match Store::restore_to_new(&backup_path, &restore_path, &platform) {
        Ok(_) => signal("RESTORE_UNEXPECTED_OK"),
        Err(error) => signal(&format!("RESTORE_FAIL_OK={error}")),
    }
}

#[test]
fn fault_child() {
    let Ok(mode) = env::var("AETHER_FAULT_MODE") else {
        return;
    };
    let db = path_from("AETHER_FAULT_DB");
    match mode.as_str() {
        "seed" => run_seed(&db),
        "init" => initialize_only(&db),
        "summary" => print_summary(&db),
        "open" => open_probe(&db),
        "write" => write_probe(&db),
        "pre_commit" => pre_commit_hold(&db),
        "post_commit" => post_commit_hold(&db),
        "migration_before" => migration_before_hold(),
        "migration_after" => migration_after_hold(&db),
        "replay" => replay(&db),
        "conflict" => conflict(&db),
        "idem_same" => idempotent_same(&db),
        "idem_different" => idempotent_different(&db),
        "alloc" => allocations(&db),
        "writer_hold" => writer_hold(&db),
        "writer_hold_commit" => writer_hold_then_commit(&db),
        "writer_busy" => writer_busy(&db),
        "read" => read_revision(&db),
        "backup" => backup(&db),
        "backup_active" => backup_active_wal(&db),
        "restore" => restore(&db),
        "restore_expect_fail" => restore_expect_fail(&db),
        unknown => panic!("unknown AETHER_FAULT_MODE: {unknown}"),
    }
}
