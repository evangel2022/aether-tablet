//! CP2-B1 Task event history reads.
//!
//! Read-only, Task-scoped journal queries over the authoritative Event Journal.
//! Every call runs inside one SQLite read transaction on the Store's own
//! connection; nothing is appended, nothing is inferred from current Task state
//! and no second connection is opened.

use rusqlite::Transaction;

use super::error::{PersistenceError, Result};
use super::schema::EventRecord;
use super::sqlite::Store;
use crate::core_loop::task_command::TASK_AGGREGATE_TYPE;

/// Maximum number of events one page may return.
pub(crate) const MAX_TASK_EVENT_PAGE_SIZE: u32 = 500;
/// Default page size for a Task event history read.
pub(crate) const DEFAULT_TASK_EVENT_PAGE_SIZE: u32 = 200;

fn effective_event_page_size(requested: Option<u32>) -> Result<u32> {
    match requested {
        None => Ok(DEFAULT_TASK_EVENT_PAGE_SIZE),
        Some(0) => Err(PersistenceError::InvalidArgument(
            "limit must be >= 1".to_owned(),
        )),
        Some(size) if size > MAX_TASK_EVENT_PAGE_SIZE => Err(PersistenceError::InvalidArgument(
            format!("limit must be <= {MAX_TASK_EVENT_PAGE_SIZE}"),
        )),
        Some(size) => Ok(size),
    }
}

fn decode_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRecord> {
    Ok(EventRecord {
        event_id: row.get(0)?,
        aggregate_type: row.get(1)?,
        aggregate_id: row.get(2)?,
        aggregate_sequence: row.get::<_, i64>(3)? as u64,
        global_sequence: row.get::<_, i64>(4)? as u64,
        event_type: row.get(5)?,
        schema_version: row.get::<_, i64>(6)? as u32,
        payload_json: row.get(7)?,
        provenance_json: row.get(8)?,
        correlation_id: row.get(9)?,
        causation_id: row.get(10)?,
        created_at_ms: row.get::<_, i64>(11)? as u64,
    })
}

const EVENT_COLUMNS: &str = "event_id, aggregate_type, aggregate_id, aggregate_sequence,
        global_sequence, event_type, schema_version, payload_json,
        provenance_json, correlation_id, causation_id, created_at_ms";

/// Read every journal event belonging to one Task, ordered by committed
/// `global_sequence` (the commit order).
///
/// Returns an empty vector when the Task exists but has no events. The caller
/// must separately establish Task existence to distinguish "no events" from
/// "no Task".
pub(crate) fn read_task_events(
    transaction: &Transaction<'_>,
    task_id: &str,
    limit: Option<u32>,
) -> Result<Vec<EventRecord>> {
    if task_id.trim().is_empty() {
        return Err(PersistenceError::InvalidArgument(
            "task_id must not be empty".to_owned(),
        ));
    }
    let limit = effective_event_page_size(limit)?;
    let sql = format!(
        "SELECT {EVENT_COLUMNS}
         FROM event_journal
         WHERE aggregate_type = ?1 AND aggregate_id = ?2
         ORDER BY global_sequence ASC
         LIMIT ?3"
    );
    let mut statement = transaction.prepare(&sql)?;
    let rows = statement.query_map(
        rusqlite::params![TASK_AGGREGATE_TYPE, task_id, i64::from(limit)],
        decode_event,
    )?;
    let mut events = Vec::new();
    for row in rows {
        events.push(row?);
    }
    Ok(events)
}

/// Read every journal event belonging to one Task above a committed
/// `global_sequence` watermark, ordered by `global_sequence`.
///
/// Used for incremental reads; ordering and Task scoping match
/// [`read_task_events`].
/// Read Task events above a committed `global_sequence` watermark.
///
/// Ordering and Task scoping match [`read_task_events`]. Used for incremental
/// reads and exercised by the event-query tests.
#[allow(dead_code)]
pub(crate) fn read_task_events_after(
    transaction: &Transaction<'_>,
    task_id: &str,
    after_sequence: u64,
    limit: Option<u32>,
) -> Result<Vec<EventRecord>> {
    if task_id.trim().is_empty() {
        return Err(PersistenceError::InvalidArgument(
            "task_id must not be empty".to_owned(),
        ));
    }
    let limit = effective_event_page_size(limit)?;
    let after = i64::try_from(after_sequence).map_err(|_| PersistenceError::NumericOverflow)?;
    let sql = format!(
        "SELECT {EVENT_COLUMNS}
         FROM event_journal
         WHERE aggregate_type = ?1 AND aggregate_id = ?2 AND global_sequence > ?3
         ORDER BY global_sequence ASC
         LIMIT ?4"
    );
    let mut statement = transaction.prepare(&sql)?;
    let rows = statement.query_map(
        rusqlite::params![TASK_AGGREGATE_TYPE, task_id, after, i64::from(limit)],
        decode_event,
    )?;
    let mut events = Vec::new();
    for row in rows {
        events.push(row?);
    }
    Ok(events)
}

impl Store {
    /// Read the committed Task event history for one Task.
    ///
    /// Read-only: runs in a single deferred read transaction that is always
    /// rolled back.
    pub fn query_task_events(
        &mut self,
        task_id: &str,
        limit: Option<u32>,
    ) -> Result<Vec<EventRecord>> {
        self.with_read_transaction(|transaction| read_task_events(transaction, task_id, limit))
    }
}
