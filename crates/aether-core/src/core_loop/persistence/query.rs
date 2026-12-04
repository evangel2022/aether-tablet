//! P2.4 Task query and Core Snapshot reads.
//!
//! Every public entry point here runs inside a single SQLite read transaction
//! (BEGIN DEFERRED on the Store's own connection), so the system revision, the
//! Task rows, their aggregate revisions and the counts all describe one
//! consistent database view. No second connection is opened and the transaction
//! never outlives the call.

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior};

use super::error::{PersistenceError, Result};
use super::schema::{TaskPage, TaskPageQuery, TaskQueryItem, TaskStatusFilter};
use super::sqlite::{to_u64, Store};
use crate::core_loop::task_command::TASK_AGGREGATE_TYPE;

/// Maximum number of Task rows a single page may return.
pub(crate) const MAX_TASK_PAGE_SIZE: u32 = 200;
/// Default page size when the caller does not specify one.
pub(crate) const DEFAULT_TASK_PAGE_SIZE: u32 = 50;

/// Resolve the effective page size for a query.
pub(crate) fn effective_page_size(requested: Option<u32>) -> Result<u32> {
    match requested {
        None => Ok(DEFAULT_TASK_PAGE_SIZE),
        Some(0) => Err(PersistenceError::InvalidArgument(
            "page_size must be >= 1".to_owned(),
        )),
        Some(size) if size > MAX_TASK_PAGE_SIZE => Err(PersistenceError::InvalidArgument(format!(
            "page_size must be <= {MAX_TASK_PAGE_SIZE}"
        ))),
        Some(size) => Ok(size),
    }
}

/// Cursor: the `(created_at_ms, task_id)` tuple of the last returned row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageCursor {
    pub created_at_ms: u64,
    pub task_id: String,
}

/// Encode a cursor into its wire form `"<created_at_ms>:<task_id>"`.
pub(crate) fn encode_cursor(created_at_ms: u64, task_id: &str) -> String {
    format!("{created_at_ms}:{task_id}")
}

/// Decode and validate a cursor. Rejects malformed input fail-closed.
pub(crate) fn decode_cursor(raw: &str) -> Result<PageCursor> {
    let (millis, task_id) = raw
        .split_once(':')
        .ok_or_else(|| PersistenceError::InvalidArgument("malformed cursor".to_owned()))?;
    if task_id.trim().is_empty() {
        return Err(PersistenceError::InvalidArgument(
            "malformed cursor: empty task id".to_owned(),
        ));
    }
    let created_at_ms = millis
        .parse::<u64>()
        .map_err(|_| PersistenceError::InvalidArgument("malformed cursor: timestamp".to_owned()))?;
    Ok(PageCursor {
        created_at_ms,
        task_id: task_id.to_owned(),
    })
}

fn status_wire(filter: TaskStatusFilter) -> &'static str {
    match filter {
        TaskStatusFilter::Queued => "queued",
        TaskStatusFilter::Running => "running",
        TaskStatusFilter::Review => "review",
        TaskStatusFilter::Completed => "completed",
        TaskStatusFilter::Cancelled => "cancelled",
        TaskStatusFilter::Failed => "failed",
    }
}

fn read_task_row(transaction: &Transaction<'_>, task_id: &str) -> Result<Option<TaskQueryItem>> {
    let row = transaction
        .query_row(
            "SELECT task_id, run_id, agent_id, title, description, status, provenance_json,
                    created_at_ms, updated_at_ms
             FROM task_state WHERE task_id = ?1",
            [task_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                ))
            },
        )
        .optional()?;
    let Some(id) = row else { return Ok(None) };
    let revision = read_aggregate_revision(transaction, &id.0)?;
    Ok(Some(TaskQueryItem {
        task_id: id.0,
        run_id: id.1,
        agent_id: id.2,
        title: id.3,
        description: id.4,
        status: id.5,
        provenance_json: id.6,
        created_at_ms: to_u64(id.7)?,
        updated_at_ms: to_u64(id.8)?,
        revision,
    }))
}

fn read_aggregate_revision(transaction: &Transaction<'_>, task_id: &str) -> Result<u64> {
    let revision: Option<i64> = transaction
        .query_row(
            "SELECT revision FROM aggregate_revisions
             WHERE aggregate_type = ?1 AND aggregate_id = ?2",
            (TASK_AGGREGATE_TYPE, task_id),
            |row| row.get(0),
        )
        .optional()?;
    revision.map_or(Ok(0), to_u64)
}

fn read_system_revision(transaction: &Transaction<'_>) -> Result<u64> {
    let revision: i64 =
        transaction.query_row("SELECT revision FROM system_meta WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    to_u64(revision)
}

fn read_task_count(transaction: &Transaction<'_>, filter: Option<TaskStatusFilter>) -> Result<u64> {
    let total: i64 = match filter {
        None => transaction.query_row("SELECT COUNT(*) FROM task_state", [], |row| row.get(0))?,
        Some(filter) => transaction.query_row(
            "SELECT COUNT(*) FROM task_state WHERE status = ?1",
            [status_wire(filter)],
            |row| row.get(0),
        )?,
    };
    to_u64(total)
}

fn read_page(
    transaction: &Transaction<'_>,
    query: &TaskPageQuery,
    page_size: u32,
    cursor: Option<&PageCursor>,
) -> Result<(Vec<TaskQueryItem>, bool)> {
    // Keyset pagination on the immutable ordering key (created_at_ms, task_id).
    // Fetch one extra row to decide whether another page exists.
    let limit = i64::from(page_size) + 1;
    let mut rows: Vec<TaskQueryItem> = Vec::with_capacity(page_size as usize);
    match (query.status, cursor) {
        (None, None) => {
            let mut statement = transaction.prepare(
                "SELECT task_id, run_id, agent_id, title, description, status, provenance_json,
                        created_at_ms, updated_at_ms
                 FROM task_state
                 ORDER BY created_at_ms ASC, task_id ASC
                 LIMIT ?1",
            )?;
            let mapped = statement.query_map([limit], map_task_row)?;
            for row in mapped {
                rows.push(row?);
            }
        }
        (None, Some(cursor)) => {
            let mut statement = transaction.prepare(
                "SELECT task_id, run_id, agent_id, title, description, status, provenance_json,
                        created_at_ms, updated_at_ms
                 FROM task_state
                 WHERE (created_at_ms > ?1) OR (created_at_ms = ?1 AND task_id > ?2)
                 ORDER BY created_at_ms ASC, task_id ASC
                 LIMIT ?3",
            )?;
            let mapped = statement.query_map(
                (
                    i64::try_from(cursor.created_at_ms).map_err(|_| {
                        PersistenceError::InvalidArgument(
                            "cursor timestamp out of range".to_owned(),
                        )
                    })?,
                    &cursor.task_id,
                    limit,
                ),
                map_task_row,
            )?;
            for row in mapped {
                rows.push(row?);
            }
        }
        (Some(status), None) => {
            let mut statement = transaction.prepare(
                "SELECT task_id, run_id, agent_id, title, description, status, provenance_json,
                        created_at_ms, updated_at_ms
                 FROM task_state
                 WHERE status = ?1
                 ORDER BY created_at_ms ASC, task_id ASC
                 LIMIT ?2",
            )?;
            let mapped = statement.query_map((status_wire(status), limit), map_task_row)?;
            for row in mapped {
                rows.push(row?);
            }
        }
        (Some(status), Some(cursor)) => {
            let mut statement = transaction.prepare(
                "SELECT task_id, run_id, agent_id, title, description, status, provenance_json,
                        created_at_ms, updated_at_ms
                 FROM task_state
                 WHERE status = ?1
                   AND ((created_at_ms > ?2) OR (created_at_ms = ?2 AND task_id > ?3))
                 ORDER BY created_at_ms ASC, task_id ASC
                 LIMIT ?4",
            )?;
            let mapped = statement.query_map(
                (
                    status_wire(status),
                    i64::try_from(cursor.created_at_ms).map_err(|_| {
                        PersistenceError::InvalidArgument(
                            "cursor timestamp out of range".to_owned(),
                        )
                    })?,
                    &cursor.task_id,
                    limit,
                ),
                map_task_row,
            )?;
            for row in mapped {
                rows.push(row?);
            }
        }
    }

    let has_more = rows.len() > page_size as usize;
    if has_more {
        rows.truncate(page_size as usize);
    }
    // Attach the authoritative aggregate revision read in the same transaction.
    for item in &mut rows {
        item.revision = read_aggregate_revision(transaction, &item.task_id)?;
    }
    Ok((rows, has_more))
}

fn map_task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskQueryItem> {
    Ok(TaskQueryItem {
        task_id: row.get(0)?,
        run_id: row.get(1)?,
        agent_id: row.get(2)?,
        title: row.get(3)?,
        description: row.get(4)?,
        status: row.get(5)?,
        provenance_json: row.get(6)?,
        created_at_ms: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
        updated_at_ms: u64::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
        revision: 0,
    })
}

impl Store {
    /// Run `operation` inside one SQLite read transaction.
    ///
    /// The transaction is short-lived (within this call), uses the Store's own
    /// connection and is rolled back at the end. This is per-call snapshot
    /// consistency, not a long-lived cross-request reader.
    pub fn with_read_transaction<T>(
        &mut self,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.ensure_readable()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let result = operation(&transaction);
        // Read-only: always roll back, never commit.
        transaction.rollback()?;
        result
    }

    /// Test-only: run `operation` inside one read transaction, rolled back at
    /// the end. Used to pause a snapshot while a test fixture connection commits.
    #[cfg(test)]
    pub fn with_read_transaction_for_test<T>(
        &mut self,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_read_transaction(operation)
    }

    /// Read one Task with its authoritative aggregate revision.
    pub fn query_task(&mut self, task_id: &str) -> Result<Option<TaskQueryItem>> {
        if task_id.trim().is_empty() {
            return Err(PersistenceError::InvalidArgument(
                "task_id must not be empty".to_owned(),
            ));
        }
        let task_id = task_id.to_owned();
        self.with_read_transaction(|transaction| read_task_row(transaction, &task_id))
    }

    /// Read one page of Tasks in the stable `(created_at_ms, task_id)` order.
    pub fn query_tasks(&mut self, query: &TaskPageQuery) -> Result<TaskPage> {
        let page_size = effective_page_size(query.page_size)?;
        let cursor = match query.cursor.as_deref() {
            None => None,
            Some(raw) => Some(decode_cursor(raw)?),
        };
        self.with_read_transaction(|transaction| {
            let system_revision = read_system_revision(transaction)?;
            let (items, has_more) = read_page(transaction, query, page_size, cursor.as_ref())?;
            let next_cursor = if has_more {
                items
                    .last()
                    .map(|item| encode_cursor(item.created_at_ms, &item.task_id))
            } else {
                None
            };
            Ok(TaskPage {
                system_revision,
                items,
                page_size,
                next_cursor,
                has_more,
                total: None,
            })
        })
    }

    /// Read a consistent Core Snapshot: system revision, the first bounded page
    /// of Tasks and the total count, all from one read transaction.
    pub fn query_snapshot(&mut self, page_size: Option<u32>) -> Result<TaskPage> {
        let page_size = effective_page_size(page_size)?;
        self.with_read_transaction(|transaction| {
            let system_revision = read_system_revision(transaction)?;
            let query = TaskPageQuery {
                status: None,
                page_size: Some(page_size),
                cursor: None,
            };
            let (items, has_more) = read_page(transaction, &query, page_size, None)?;
            let total = read_task_count(transaction, None)?;
            let next_cursor = if has_more {
                items
                    .last()
                    .map(|item| encode_cursor(item.created_at_ms, &item.task_id))
            } else {
                None
            };
            Ok(TaskPage {
                system_revision,
                items,
                page_size,
                next_cursor,
                has_more,
                total: Some(total),
            })
        })
    }
}
