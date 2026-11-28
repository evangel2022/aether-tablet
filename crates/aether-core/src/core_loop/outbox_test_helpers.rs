//! P1-1B-R test-only helpers for constructing Outbox states that production
//! code cannot reach on demand.
//!
//! Declared from `core_loop::mod` under `#[cfg(test)]`, so nothing here is
//! compiled into a production build. No helper alters the database protocol:
//! they only place rows into states a crash could produce, so recovery can be
//! exercised deterministically.

use rusqlite::params;

use super::persistence::{PersistenceError, Store};

/// Place an Outbox row into an arbitrary delivery state.
///
/// Used to reproduce crash residue (`pending`, `leased`, `retry_scheduled`,
/// `delivery_started`) without having to crash a real dispatch. Deliberately
/// bypasses the production state machine.
pub(crate) fn force_outbox_state(
    store: &mut Store,
    outbox_id: i64,
    status: &str,
    owner: Option<&str>,
    generation: u64,
    lease_expires_at_ms: Option<u64>,
) -> Result<(), PersistenceError> {
    store.with_immediate_transaction_for_test(|transaction| {
        let changed = transaction.execute(
            "UPDATE event_outbox
             SET delivery_status = ?1,
                 lease_owner = ?2,
                 lease_generation = ?3,
                 lease_expires_at_ms = ?4,
                 delivered_at_ms = CASE WHEN ?1 = 'delivered' THEN COALESCE(delivered_at_ms, 1) ELSE NULL END
             WHERE outbox_id = ?5",
            params![
                status,
                owner,
                generation as i64,
                lease_expires_at_ms.map(|value| value as i64),
                outbox_id,
            ],
        )?;
        if changed != 1 {
            return Err(PersistenceError::InvalidArgument(format!(
                "no outbox row with id {outbox_id}"
            )));
        }
        Ok(())
    })
}

/// Read one Outbox row's raw delivery columns, without the typed mapping, so
/// tests assert on exactly what is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawOutboxRow {
    pub delivery_status: String,
    pub lease_owner: Option<String>,
    pub lease_generation: u64,
    pub lease_expires_at_ms: Option<u64>,
    pub last_error_code: Option<String>,
}

pub(crate) fn read_raw_outbox_row(
    store: &Store,
    outbox_id: i64,
) -> Result<Option<RawOutboxRow>, PersistenceError> {
    store.query_raw_outbox_row_for_test(outbox_id)
}

/// Count journal events of one type attached to a specific aggregate id.
pub(crate) fn count_journal_events_for(
    store: &Store,
    event_type: &str,
    aggregate_id: &str,
) -> Result<i64, PersistenceError> {
    store.scalar_for_test(
        "SELECT COUNT(*) FROM event_journal WHERE event_type = ?1 AND aggregate_id = ?2",
        params![event_type, aggregate_id],
    )
}

/// Count Outbox rows. Recovery must never change this number.
pub(crate) fn count_outbox_rows(store: &Store) -> Result<i64, PersistenceError> {
    store.scalar_for_test("SELECT COUNT(*) FROM event_outbox", params![])
}

/// Count journal events whose aggregate type is `recovery`.
pub(crate) fn count_recovery_events(store: &Store) -> Result<i64, PersistenceError> {
    store.scalar_for_test(
        "SELECT COUNT(*) FROM event_journal WHERE aggregate_type = 'recovery'",
        params![],
    )
}
