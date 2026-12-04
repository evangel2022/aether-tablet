//! Embedded, transactional, checksum-verified schema migrations.
//!
//! `PRAGMA user_version` is the runtime schema version and
//! `schema_migrations` is the durable audit/history record. Both are updated in
//! the same transaction, and their consistency is validated fail-closed.

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, Transaction, TransactionBehavior};

use super::error::{PersistenceError, Result};
use super::schema::{MigrationReport, CURRENT_SCHEMA_VERSION};

const INITIAL_SQL: &str = include_str!("../../../migrations/0001_initial.sql");
const VERSION_TWO_SQL: &str =
    include_str!("../../../migrations/0002_idempotency_versions_and_migration_history.sql");
pub(super) const VERSION_THREE_SQL: &str =
    include_str!("../../../migrations/0003_event_journal_outbox.sql");
pub(super) const VERSION_FOUR_SQL: &str = include_str!("../../../migrations/0004_core_epoch.sql");
const VERSION_FIVE_SQL: &str = include_str!("../../../migrations/0005_task_state.sql");
const VERSION_SIX_SQL: &str = include_str!("../../../migrations/0006_agent_runs.sql");
const VERSION_SEVEN_SQL: &str = include_str!("../../../migrations/0007_agent_run_recovery.sql");
// P1-3A-3-B1: the AgentResult delivery table. Additive only: one new table and
// two indexes, no ALTER of an existing table, so an older database upgrades
// without changing the meaning of a single existing row.
const VERSION_EIGHT_SQL: &str = include_str!("../../../migrations/0008_agent_results.sql");
const VERSION_NINE_SQL: &str =
    include_str!("../../../migrations/0009_task_description.sql");
const VERSION_TEN_SQL: &str =
    include_str!("../../../migrations/0010_conversations_and_artifacts.sql");
// P1-8-1: the artifact cleanup queue. Additive only: one new table, four indexes.
// It exists so a delete can record "this file must go" inside the same
// transaction that removes its row, which SQLite and the filesystem cannot
// otherwise agree on.
const VERSION_ELEVEN_SQL: &str =
    include_str!("../../../migrations/0011_artifact_cleanup_queue.sql");

const CHECKSUM_VERSION: u32 = 1;
const INITIAL_CHECKSUM: u64 = 16_425_296_560_739_916_283;
const VERSION_TWO_CHECKSUM: u64 = 3_583_432_469_611_216_262;
const VERSION_THREE_CHECKSUM: u64 = 2_620_536_609_640_538_348;
const VERSION_FOUR_CHECKSUM: u64 = 8_015_440_143_142_296_099;
const VERSION_FIVE_CHECKSUM: u64 = 16_255_013_396_811_858_812;
const VERSION_SIX_CHECKSUM: u64 = 2_541_261_700_267_145_587;
const VERSION_SEVEN_CHECKSUM: u64 = 11_481_757_104_830_171_105;
const VERSION_EIGHT_CHECKSUM: u64 = 10_146_948_793_734_634_923;
const VERSION_NINE_CHECKSUM: u64 = 9_687_629_668_545_884_355;
const VERSION_TEN_CHECKSUM: u64 = 7_203_859_033_078_042_049;
const VERSION_ELEVEN_CHECKSUM: u64 = 17_564_208_590_660_522_894;

struct MigrationSpec {
    version: u32,
    name: &'static str,
    sql: &'static str,
    checksum: u64,
}

const MIGRATIONS: &[MigrationSpec] = &[
    MigrationSpec {
        version: 1,
        name: "0001_initial",
        sql: INITIAL_SQL,
        checksum: INITIAL_CHECKSUM,
    },
    MigrationSpec {
        version: 2,
        name: "0002_idempotency_versions_and_migration_history",
        sql: VERSION_TWO_SQL,
        checksum: VERSION_TWO_CHECKSUM,
    },
    MigrationSpec {
        version: 3,
        name: "0003_event_journal_outbox",
        sql: VERSION_THREE_SQL,
        checksum: VERSION_THREE_CHECKSUM,
    },
    MigrationSpec {
        version: 4,
        name: "0004_core_epoch",
        sql: VERSION_FOUR_SQL,
        checksum: VERSION_FOUR_CHECKSUM,
    },
    MigrationSpec {
        version: 5,
        name: "0005_task_state",
        sql: VERSION_FIVE_SQL,
        checksum: VERSION_FIVE_CHECKSUM,
    },
    MigrationSpec {
        version: 6,
        name: "0006_agent_runs",
        sql: VERSION_SIX_SQL,
        checksum: VERSION_SIX_CHECKSUM,
    },
    MigrationSpec {
        version: 7,
        name: "0007_agent_run_recovery",
        sql: VERSION_SEVEN_SQL,
        checksum: VERSION_SEVEN_CHECKSUM,
    },
    MigrationSpec {
        version: 8,
        name: "0008_agent_results",
        sql: VERSION_EIGHT_SQL,
        checksum: VERSION_EIGHT_CHECKSUM,
    },
    MigrationSpec {
        version: 9,
        name: "0009_task_description",
        sql: VERSION_NINE_SQL,
        checksum: VERSION_NINE_CHECKSUM,
    },
    MigrationSpec {
        version: 10,
        name: "0010_conversations_and_artifacts",
        sql: VERSION_TEN_SQL,
        checksum: VERSION_TEN_CHECKSUM,
    },
    MigrationSpec {
        version: 11,
        name: "0011_artifact_cleanup_queue",
        sql: VERSION_ELEVEN_SQL,
        checksum: VERSION_ELEVEN_CHECKSUM,
    },
];

/// Apply the migration chain if the database is behind.
///
/// A database version newer than [`CURRENT_SCHEMA_VERSION`] fails closed and is
/// never modified. Migration SQL, migration-history rows and the `user_version`
/// update execute in one immediate transaction, so a failure leaves the previous
/// version intact.
pub fn migrate(connection: &mut Connection) -> Result<MigrationReport> {
    validate_embedded_checksums()?;
    let from_version = schema_version(connection)?;
    if from_version > CURRENT_SCHEMA_VERSION {
        return Err(PersistenceError::UnsupportedSchemaVersion {
            found: from_version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }

    if from_version == CURRENT_SCHEMA_VERSION {
        validate_history(connection)?;
        return Ok(MigrationReport {
            from_version,
            to_version: from_version,
            applied: false,
            checksum: MIGRATIONS[CURRENT_SCHEMA_VERSION as usize - 1].checksum,
        });
    }

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(PersistenceError::from)?;
    for migration in MIGRATIONS
        .iter()
        .filter(|migration| migration.version > from_version)
    {
        transaction.execute_batch(migration.sql).map_err(|error| {
            PersistenceError::MigrationFailed {
                version: migration.version,
                message: error.to_string(),
            }
        })?;
    }
    insert_history(&transaction, from_version, CURRENT_SCHEMA_VERSION)?;
    transaction
        .pragma_update(None, "user_version", i64::from(CURRENT_SCHEMA_VERSION))
        .map_err(|error| PersistenceError::MigrationFailed {
            version: CURRENT_SCHEMA_VERSION,
            message: error.to_string(),
        })?;
    transaction
        .commit()
        .map_err(|error| PersistenceError::MigrationFailed {
            version: CURRENT_SCHEMA_VERSION,
            message: error.to_string(),
        })?;

    validate_history(connection)?;
    Ok(MigrationReport {
        from_version,
        to_version: CURRENT_SCHEMA_VERSION,
        applied: true,
        checksum: MIGRATIONS[CURRENT_SCHEMA_VERSION as usize - 1].checksum,
    })
}

/// Read `PRAGMA user_version`.
pub fn schema_version(connection: &Connection) -> Result<u32> {
    let raw: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    u32::try_from(raw).map_err(|_| PersistenceError::UnsupportedSchemaVersion {
        found: u32::MAX,
        supported: CURRENT_SCHEMA_VERSION,
    })
}

/// Validate the durable migration history against the current schema version.
pub fn validate_history(connection: &Connection) -> Result<()> {
    let version = schema_version(connection)?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(PersistenceError::UnsupportedSchemaVersion {
            found: version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    let history_exists: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
        [],
        |row| row.get(0),
    )?;
    if history_exists != 1 {
        return Err(PersistenceError::SchemaMismatch(
            "schema_migrations table is missing".to_owned(),
        ));
    }

    let mut statement = connection.prepare(
        "SELECT version, name, checksum, checksum_version, applied_at_ms
         FROM schema_migrations ORDER BY version",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut expected_version = 1_u32;
    for row in rows {
        let (stored_version, name, checksum, checksum_version, applied_at_ms) = row?;
        let stored_version = u32::try_from(stored_version).map_err(|_| {
            PersistenceError::SchemaMismatch("invalid migration version".to_owned())
        })?;
        if stored_version > version {
            return Err(PersistenceError::SchemaMismatch(format!(
                "migration history contains future version {stored_version}"
            )));
        }
        if stored_version != expected_version {
            return Err(PersistenceError::SchemaMismatch(format!(
                "migration history gap: expected version {expected_version}, found {stored_version}"
            )));
        }
        let expected = MIGRATIONS.get(stored_version as usize - 1).ok_or_else(|| {
            PersistenceError::SchemaMismatch(format!(
                "no embedded migration for history version {stored_version}"
            ))
        })?;
        if name != expected.name
            || checksum != expected.checksum.to_string()
            || checksum_version != i64::from(CHECKSUM_VERSION)
            || applied_at_ms < 0
        {
            return Err(PersistenceError::SchemaMismatch(format!(
                "migration history mismatch at version {stored_version}"
            )));
        }
        expected_version += 1;
    }
    let expected_next = version + 1;
    if expected_version != expected_next {
        return Err(PersistenceError::SchemaMismatch(format!(
            "migration history ends before user_version {version}"
        )));
    }
    Ok(())
}

fn insert_history(transaction: &Transaction<'_>, from: u32, to: u32) -> Result<()> {
    // Backfill history for a version-1 database as well as recording the new
    // migration. The whole operation is inside the caller's transaction.
    let _ = from;
    for migration in MIGRATIONS
        .iter()
        .filter(|migration| migration.version <= to)
    {
        transaction
            .execute(
                "INSERT INTO schema_migrations
                    (version, name, checksum, checksum_version, applied_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    i64::from(migration.version),
                    migration.name,
                    migration.checksum.to_string(),
                    i64::from(CHECKSUM_VERSION),
                    now_ms()
                ],
            )
            .map_err(|error| PersistenceError::MigrationFailed {
                version: migration.version,
                message: error.to_string(),
            })?;
    }
    Ok(())
}

fn validate_embedded_checksums() -> Result<()> {
    for migration in MIGRATIONS {
        let actual = migration_checksum(migration.sql);
        if actual != migration.checksum {
            return Err(PersistenceError::MigrationFailed {
                version: migration.version,
                message: "embedded migration SQL checksum changed".to_owned(),
            });
        }
    }
    Ok(())
}

fn now_ms() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

fn migration_checksum(sql: &str) -> u64 {
    // FNV-1a is an audit identifier, not a cryptographic security primitive.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sql.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// P1-2E-B2-2-R1: build a database at exactly `target` version.
///
/// Test-only. It applies the repository's own migration SQL, in order, using the
/// same constants and the same `schema_migrations` / `user_version` bookkeeping
/// the real runner uses, then stops. That lets a test create a genuine v6
/// database and hand it to the real [`migrate`] to observe the v6 -> v7 upgrade.
///
/// Nothing here is a production code path, and `CURRENT_SCHEMA_VERSION` is never
/// touched: the resulting database is simply older than the current build.
#[cfg(test)]
pub(super) fn migrate_to_version(connection: &mut rusqlite::Connection, target: u32) -> Result<()> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(PersistenceError::from)?;
    for migration in MIGRATIONS
        .iter()
        .filter(|migration| migration.version <= target)
    {
        transaction
            .execute_batch(migration.sql)
            .map_err(|error| PersistenceError::MigrationFailed {
                version: migration.version,
                message: error.to_string(),
            })?;
    }
    // No history rows are written here: the real runner backfills history for
    // every version up to the target when it migrates, so a v6 database with an
    // empty `schema_migrations` is exactly the shape an upgraded-from-v1 file
    // has, and `migrate()` fills it in.
    transaction
        .pragma_update(None, "user_version", i64::from(target))
        .map_err(|error| PersistenceError::MigrationFailed {
            version: target,
            message: error.to_string(),
        })?;
    transaction.commit().map_err(PersistenceError::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use rusqlite::Connection;
    use rusqlite::TransactionBehavior;

    use super::{migrate, schema_version, validate_history, INITIAL_SQL, VERSION_TWO_SQL};
    use crate::core_loop::persistence::error::PersistenceError;
    use crate::core_loop::persistence::schema::CURRENT_SCHEMA_VERSION;

    static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

    fn temp_database(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "aether-p1.3.5-migration-{label}-{nanos}-{suffix}.sqlite"
        ))
    }

    fn table_exists(connection: &Connection, name: &str) -> bool {
        connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [name],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count == 1)
            .unwrap_or(false)
    }

    fn history_count(connection: &Connection) -> i64 {
        connection
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap_or(-1)
    }

    #[test]
    fn fresh_and_repeated_migration_are_idempotent() {
        let path = temp_database("fresh");
        let mut connection = Connection::open(&path).expect("open temp db");
        let first = migrate(&mut connection).expect("first migration");
        assert!(first.applied);
        assert_eq!(first.from_version, 0);
        assert_eq!(first.to_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(
            schema_version(&connection).expect("version"),
            CURRENT_SCHEMA_VERSION
        );
        assert!(table_exists(&connection, "system_meta"));
        assert!(table_exists(&connection, "schema_migrations"));
        assert_eq!(
            history_count(&connection),
            i64::from(CURRENT_SCHEMA_VERSION)
        );
        validate_history(&connection).expect("history");

        let second = migrate(&mut connection).expect("repeat migration");
        assert!(!second.applied);
        assert_eq!(second.from_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(second.to_version, CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn version_one_upgrades_to_version_three_with_history() {
        let path = temp_database("upgrade-v1");
        let mut connection = Connection::open(&path).expect("open temp db");
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        transaction.execute_batch(INITIAL_SQL).expect("initial SQL");
        transaction
            .pragma_update(None, "user_version", 1_i64)
            .expect("version one");
        transaction.commit().expect("commit version one");
        assert_eq!(schema_version(&connection).expect("version"), 1);

        let report = migrate(&mut connection).expect("upgrade");
        assert!(report.applied);
        assert_eq!(report.from_version, 1);
        assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(
            schema_version(&connection).expect("version"),
            CURRENT_SCHEMA_VERSION
        );
        assert_eq!(
            history_count(&connection),
            i64::from(CURRENT_SCHEMA_VERSION)
        );
        validate_history(&connection).expect("history");
    }

    #[test]
    fn version_two_upgrades_to_version_three_with_history() {
        let path = temp_database("upgrade-v2");
        let mut connection = Connection::open(&path).expect("open temp db");
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        transaction.execute_batch(INITIAL_SQL).expect("initial SQL");
        transaction
            .execute_batch(VERSION_TWO_SQL)
            .expect("version two SQL");
        transaction
            .pragma_update(None, "user_version", 2_i64)
            .expect("version two");
        transaction.commit().expect("commit version two");
        assert_eq!(schema_version(&connection).expect("version"), 2);

        let report = migrate(&mut connection).expect("upgrade");
        assert!(report.applied);
        assert_eq!(report.from_version, 2);
        assert_eq!(report.to_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(
            schema_version(&connection).expect("version"),
            CURRENT_SCHEMA_VERSION
        );
        assert!(table_exists(&connection, "event_journal"));
        assert!(table_exists(&connection, "event_outbox"));
        assert_eq!(
            history_count(&connection),
            i64::from(CURRENT_SCHEMA_VERSION)
        );
        validate_history(&connection).expect("history");
    }

    #[test]
    fn future_schema_version_fails_closed() {
        let path = temp_database("future");
        let mut connection = Connection::open(&path).expect("open temp db");
        connection
            .pragma_update(None, "user_version", 99_i64)
            .expect("set future version");
        let error = migrate(&mut connection).expect_err("future version must fail");
        assert!(matches!(
            error,
            PersistenceError::UnsupportedSchemaVersion {
                found: 99,
                supported: CURRENT_SCHEMA_VERSION
            }
        ));
        assert_eq!(schema_version(&connection).expect("version"), 99);
    }

    #[test]
    fn history_tampering_fails_closed() {
        let path = temp_database("tamper");
        let mut connection = Connection::open(&path).expect("open temp db");
        migrate(&mut connection).expect("migrate");
        connection
            .execute(
                "UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 1",
                [],
            )
            .expect("tamper");
        let error = migrate(&mut connection).expect_err("tampered history must fail");
        assert!(matches!(error, PersistenceError::SchemaMismatch(_)));
    }

    #[test]
    fn failed_migration_transaction_rolls_back_version_and_history() {
        let path = temp_database("rollback");
        let mut connection = Connection::open(&path).expect("open temp db");
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        transaction
            .execute_batch("CREATE TABLE partial_migration (id INTEGER);")
            .expect("partial schema");
        transaction
            .execute_batch("THIS IS NOT VALID SQL;")
            .expect_err("invalid SQL must fail");
        drop(transaction);
        assert_eq!(schema_version(&connection).expect("version"), 0);
        assert!(!table_exists(&connection, "partial_migration"));
        assert!(!table_exists(&connection, "system_meta"));
    }
}
