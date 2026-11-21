//! Pure Aether OS domain types.
//!
//! This crate deliberately has no UI, platform, filesystem or network
//! dependencies. It is the innermost layer of the System Core.

pub mod error;
pub mod ids;
pub mod provenance;
pub mod status;
pub mod timestamp;

pub use error::DomainError;
pub use ids::{AgentId, AppId, EventId, RequestId, RunId, TaskId};
pub use provenance::{ProvenanceKind, RuntimeProvenance};
pub use status::{AgentStatus, AppStatus, TaskStatus};
pub use timestamp::{UnixMillis, MAX_SAFE_MILLIS};
