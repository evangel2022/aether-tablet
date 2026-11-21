//! P2.4 read-only Core query surface.
//!
//! These are the only query entry points the runtime and host may use. They
//! execute on the caller's thread against the Core's single Store connection and
//! never mutate business state.

use std::fmt;

use crate::core_loop::{TaskEventPage, TaskPage, TaskPageQuery, TaskQueryItem};

/// Read-only runtime query request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryRequest {
    /// Fetch one Task by id.
    Task { task_id: String },
    /// Fetch one page of Tasks.
    Tasks { query: TaskPageQuery },
    /// Fetch a consistent Core Snapshot.
    Snapshot { page_size: Option<u32> },
    /// Fetch the persisted event history of one Task.
    TaskEvents { task_id: String, limit: Option<u32> },
}

/// Typed result of a read-only runtime query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryResponse {
    Task(TaskQueryItem),
    Tasks(TaskPage),
    Snapshot(TaskPage),
    TaskEvents(TaskEventPage),
}
use crate::persistent_core::PersistentCore;

/// Typed failure of a read-only Core query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryError {
    /// The Core is shutting down or quarantined and refuses queries.
    NotAvailable(String),
    /// The Task does not exist.
    TaskNotFound { task_id: String },
    /// Query parameters were rejected (page size, cursor, status, id).
    InvalidQuery(String),
    /// The read failed at the persistence boundary.
    Persistence(String),
}

impl fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAvailable(reason) => write!(formatter, "query unavailable: {reason}"),
            Self::TaskNotFound { task_id } => write!(formatter, "task not found: {task_id}"),
            Self::InvalidQuery(message) => write!(formatter, "invalid query: {message}"),
            Self::Persistence(message) => write!(formatter, "query persistence failure: {message}"),
        }
    }
}

impl std::error::Error for QueryError {}

fn map_error(error: crate::core_loop::PersistenceError) -> QueryError {
    use crate::core_loop::PersistenceError as P;
    match &error {
        P::InvalidArgument(message) => QueryError::InvalidQuery(message.clone()),
        other => QueryError::Persistence(other.to_string()),
    }
}

impl PersistentCore {
    fn query_store(&mut self) -> Result<&mut crate::core_loop::Store, QueryError> {
        self.gate
            .check_business()
            .map_err(|error| QueryError::NotAvailable(error.to_string()))?;
        self.store
            .as_mut()
            .ok_or_else(|| QueryError::NotAvailable("store is closed".to_owned()))
    }

    /// Read one Task plus its authoritative aggregate revision.
    pub fn query_task(&mut self, task_id: &str) -> Result<TaskQueryItem, QueryError> {
        let store = self.query_store()?;
        let item = store
            .query_task(task_id)
            .map_err(map_error)?
            .ok_or_else(|| QueryError::TaskNotFound {
                task_id: task_id.to_owned(),
            })?;
        Ok(item)
    }

    /// Read one page of Tasks in stable `(created_at_ms, task_id)` order.
    pub fn query_tasks(&mut self, query: &TaskPageQuery) -> Result<TaskPage, QueryError> {
        let store = self.query_store()?;
        store.query_tasks(query).map_err(map_error)
    }

    /// Read a consistent Core Snapshot (system revision + first bounded page +
    /// total count) from a single read transaction.
    /// Read one Task's persisted event history.
    ///
    /// A missing Task and an empty history are distinguished: the former is
    /// `TaskNotFound`, the latter returns an empty event list. Reads the
    /// authoritative Event Journal through one read transaction.
    pub fn query_task_events(
        &mut self,
        task_id: &str,
        limit: Option<u32>,
    ) -> Result<TaskEventPage, QueryError> {
        let store = self.query_store()?;
        // Establish Task existence first so "no events" is distinguishable.
        store
            .query_task(task_id)
            .map_err(map_error)?
            .ok_or_else(|| QueryError::TaskNotFound {
                task_id: task_id.to_owned(),
            })?;
        let events = store.query_task_events(task_id, limit).map_err(map_error)?;
        Ok(TaskEventPage {
            task_id: task_id.to_owned(),
            events,
        })
    }

    pub fn query_snapshot(&mut self, page_size: Option<u32>) -> Result<TaskPage, QueryError> {
        let store = self.query_store()?;
        store.query_snapshot(page_size).map_err(map_error)
    }
}
