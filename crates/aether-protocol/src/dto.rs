//! Wire DTOs shared by the Rust Core and the TypeScript Shell.
//!
//! Every type in this module is JSON-serializable and JSON-Schema-derivable.
//! No function pointers, React types, DOM types, maps/sets or runtime objects
//! may appear here; the generated TypeScript file is the cross-language
//! contract.
//!
//! Numeric wire policy:
//! - `u32` fields use JSON integers in `[0, 4294967295]`.
//! - `u64` timestamps use [`UnixMillis`] and are limited to the JavaScript
//!   safe-integer range (`Number.MAX_SAFE_INTEGER`).

use aether_domain::{
    AgentId, AgentStatus, AppId, EventId, RequestId, RunId, RuntimeProvenance, TaskId, TaskStatus,
    UnixMillis,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HelloRequest {
    pub request_id: RequestId,
    #[schemars(range(max = 4_294_967_295u32))]
    pub protocol_version: u32,
    pub client_name: String,
    pub client_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HelloResponse {
    pub request_id: RequestId,
    pub accepted: bool,
    #[schemars(range(max = 4_294_967_295u32))]
    pub protocol_version: u32,
    pub core_version: String,
    pub capabilities: Vec<String>,
    /// Unix epoch milliseconds.
    pub server_time_ms: UnixMillis,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<CoreError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PingRequest {
    pub request_id: RequestId,
    /// Unix epoch milliseconds.
    pub sent_at_ms: UnixMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PingResponse {
    pub request_id: RequestId,
    /// Unix epoch milliseconds.
    pub received_at_ms: UnixMillis,
    pub core_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotRequest {
    pub request_id: RequestId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandRequest {
    pub request_id: RequestId,
    pub prompt: String,
    pub locale: String,
    /// Unix epoch milliseconds.
    pub submitted_at_ms: UnixMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CommandResponse {
    pub request_id: RequestId,
    pub run_id: RunId,
    pub accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<CoreError>,
}

/// Explicit discriminated union for execution events.
///
/// Serialized form is internally tagged with `type`, for example:
/// `{"type":"started","event_id":"evt-1","run_id":"run-1",...}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunEvent {
    Started {
        event_id: EventId,
        run_id: RunId,
        /// Unix epoch milliseconds.
        at_ms: UnixMillis,
        provenance: RuntimeProvenance,
    },
    Stage {
        event_id: EventId,
        run_id: RunId,
        /// Unix epoch milliseconds.
        at_ms: UnixMillis,
        stage_id: String,
        provenance: RuntimeProvenance,
    },
    Completed {
        event_id: EventId,
        run_id: RunId,
        /// Unix epoch milliseconds.
        at_ms: UnixMillis,
        provenance: RuntimeProvenance,
    },
    Cancelled {
        event_id: EventId,
        run_id: RunId,
        /// Unix epoch milliseconds.
        at_ms: UnixMillis,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        provenance: RuntimeProvenance,
    },
    Failed {
        event_id: EventId,
        run_id: RunId,
        /// Unix epoch milliseconds.
        at_ms: UnixMillis,
        error: CoreError,
        provenance: RuntimeProvenance,
    },
}

/// The single authoritative Task wire contract.
///
/// Every Task crossing a process or language boundary — the `getSnapshot`
/// response, the loopback HTTP API and the generated TypeScript types — is
/// this type. There is no second Task schema.
///
/// Field semantics (frozen by P0-2; see `docs/protocol.md`):
/// - `status` is the *only* status field on the wire. It is required and its
///   value set is exactly `TaskStatus`. A Task whose persisted status is not a
///   known value cannot be represented; producers must fail rather than emit a
///   null or a raw string, so that every reader sees a closed enum.
/// - `revision` is the authoritative aggregate revision used for optimistic
///   concurrency. It is part of a Task's identity on the wire: a snapshot
///   without it cannot be used to issue a revision-checked command. It is a
///   JSON integer in `0..=u32::MAX`, which keeps it an exact JavaScript number.
/// - `provenance` is a product invariant, not an optional audit detail:
///   every Task must state whether it came from the deterministic simulator or
///   a real model. It is required on the wire and is never `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskSnapshot {
    pub task_id: TaskId,
    pub run_id: RunId,
    pub agent_id: AgentId,
    pub title: String,
    /// The user's free-text description of the Task (P1-3A-12).
    ///
    /// Required on the wire and never `null`, for the same reason `title` is:
    /// a Task always has a description value, it is simply empty when the user
    /// wrote none. Emitting `null` for that case would force every reader to
    /// handle two spellings of "nothing here".
    ///
    /// Rows created before schema v9 read back as `""` -- the honest value,
    /// since what the user typed was never stored. Producers must never
    /// synthesise text to fill it.
    pub description: String,
    pub status: TaskStatus,
    pub provenance: RuntimeProvenance,
    /// Authoritative aggregate revision for optimistic concurrency.
    ///
    /// Declared `u32` so the wire value is always an exact JavaScript number.
    pub revision: u32,
    /// Unix epoch milliseconds.
    pub created_at_ms: UnixMillis,
    /// Unix epoch milliseconds.
    pub updated_at_ms: UnixMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentSnapshot {
    pub agent_id: AgentId,
    pub name: String,
    pub role: String,
    pub status: AgentStatus,
    pub capability_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppManifest {
    pub app_id: AppId,
    pub name: String,
    /// The Shell resolves this stable id to a presentation icon.
    pub icon_id: String,
    #[schemars(range(max = 4_294_967_295u32))]
    pub window_width: u32,
    #[schemars(range(max = 4_294_967_295u32))]
    pub window_height: u32,
    #[schemars(range(max = 4_294_967_295u32))]
    pub window_min_width: u32,
    #[schemars(range(max = 4_294_967_295u32))]
    pub window_min_height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CapabilityRequest {
    pub request_id: RequestId,
    /// `shell`, `agent:<id>` or `app:<id>`.
    pub principal: String,
    pub capability_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityDecisionKind {
    Granted,
    Denied,
    PromptRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CapabilityDecision {
    pub request_id: RequestId,
    pub decision: CapabilityDecisionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Unix epoch milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<UnixMillis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoreErrorCode {
    InvalidRequest,
    UnsupportedProtocolVersion,
    CapabilityDenied,
    NotFound,
    NotImplemented,
    Timeout,
    Cancelled,
    InvalidProvenance,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CoreError {
    pub code: CoreErrorCode,
    pub message: String,
    pub retryable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotResponse {
    pub request_id: RequestId,
    #[schemars(range(max = 4_294_967_295u32))]
    pub protocol_version: u32,
    pub core_version: String,
    /// Unix epoch milliseconds.
    pub generated_at_ms: UnixMillis,
    pub agents: Vec<AgentSnapshot>,
    pub apps: Vec<AppManifest>,
    pub tasks: Vec<TaskSnapshot>,
}
