//! Aether OS cross-process protocol.
//!
//! This crate defines only serializable DTOs and schema-generation support.
//! It contains no transport, no IPC server and no runtime implementation.

pub mod dto;
pub mod version;

pub use aether_domain::{EventId, RequestId, UnixMillis};
pub use dto::{
    AgentSnapshot, AppManifest, CapabilityDecision, CapabilityDecisionKind, CapabilityRequest,
    CommandRequest, CommandResponse, CoreError, CoreErrorCode, HelloRequest, HelloResponse,
    PingRequest, PingResponse, RunEvent, SnapshotRequest, SnapshotResponse, TaskSnapshot,
};
pub use version::{CORE_VERSION, METHOD_GET_SNAPSHOT, METHOD_HELLO, METHOD_PING, PROTOCOL_VERSION};
