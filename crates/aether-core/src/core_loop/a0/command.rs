//! Data-only A0 command and transition types.

use aether_domain::RequestId;
use serde_json::{json, Value};

use super::executor::A0Error;
use super::identity::TestPrincipal;
use crate::core_loop::persistence::{CommandRequest, EventDraft, IdempotentCommand, MutationPlan};

pub(super) const COMMAND_IDENTITY: &str = "aether.a0.command/v1";
pub(super) const EVENT_TYPE: &str = "a0.command.recorded";
pub(super) const EVENT_SCHEMA_VERSION: u32 = 1;
pub(super) const OUTBOX_DESTINATION: &str = "a0.simulated";
pub(super) const AGGREGATE_TYPE: &str = "a0.command_session";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CommandId(String);

impl CommandId {
    pub(super) fn new(value: impl Into<String>) -> Result<Self, A0Error> {
        let value = value.into().trim().to_owned();
        if value.is_empty() {
            return Err(A0Error::InvalidCommand(
                "command_id must not be empty".to_owned(),
            ));
        }
        Ok(Self(value))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CommandSessionId(String);

impl CommandSessionId {
    pub(super) fn new(value: impl Into<String>) -> Result<Self, A0Error> {
        let value = value.into().trim().to_owned();
        if value.is_empty() {
            return Err(A0Error::InvalidCommand(
                "command_session_id must not be empty".to_owned(),
            ));
        }
        Ok(Self(value))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommandLifecycle {
    Received,
    Validated,
    Queued,
    Processing,
    Planned,
    Committing,
    Committed,
    Rejected,
    FailedBeforeCommit,
    CommitOutcomeUnknown,
    Quarantined,
}

#[derive(Debug, Clone)]
pub(super) struct CommandContext {
    pub principal_scope: String,
    pub provenance_json: String,
}

/// A logical A0 command. It is data only; no side-effect callable is carried.
#[derive(Debug, Clone)]
pub(super) struct CoreCommand {
    pub command_id: CommandId,
    pub request_id: RequestId,
    pub session_id: CommandSessionId,
    pub expected_revision: Option<u64>,
    pub payload: Value,
    pub context: CommandContext,
}

impl CoreCommand {
    pub(super) fn new(
        command_id: impl Into<String>,
        request_id: RequestId,
        session_id: impl Into<String>,
        expected_revision: Option<u64>,
        payload: Value,
        principal: &TestPrincipal,
    ) -> Result<Self, A0Error> {
        if payload.is_null() {
            return Err(A0Error::InvalidCommand(
                "payload must not be null".to_owned(),
            ));
        }
        Ok(Self {
            command_id: CommandId::new(command_id)?,
            request_id,
            session_id: CommandSessionId::new(session_id)?,
            expected_revision,
            payload,
            context: CommandContext {
                principal_scope: principal.scope(),
                provenance_json: principal.provenance_json()?,
            },
        })
    }
}

/// Data-only transition output. Converting to a MutationPlan is a pure
/// operation; Persistence interprets only finite Mutation variants.
#[derive(Debug, Clone)]
pub(super) struct TransitionPlan {
    pub expected_system_revision: u64,
    pub expected_aggregate_revision: u64,
    pub aggregate_id: String,
    pub response_json: String,
    pub command: CommandRequest,
    pub event: EventDraft,
}

impl TransitionPlan {
    pub(super) fn build(
        command: &CoreCommand,
        current_system_revision: u64,
        current_aggregate_revision: u64,
        now_ms: u64,
    ) -> Result<Self, A0Error> {
        let expected_system_revision = command.expected_revision.unwrap_or(current_system_revision);
        let response = json!({
            "accepted": true,
            "command_id": command.command_id.as_str(),
            "session_id": command.session_id.as_str(),
            "revision": expected_system_revision.saturating_add(1),
        });
        let response_json = serde_json::to_string(&response)
            .map_err(|error| A0Error::InvalidCommand(format!("response JSON: {error}")))?;
        let command_payload = json!({
            "command_id": command.command_id.as_str(),
            "session_id": command.session_id.as_str(),
            "expected_revision": command.expected_revision,
            "principal_scope": command.context.principal_scope,
            "payload": command.payload,
        });
        let event_payload = json!({
            "command_id": command.command_id.as_str(),
            "request_id": command.request_id.as_str(),
            "session_id": command.session_id.as_str(),
            "principal_scope": command.context.principal_scope,
            "payload": command.payload,
        });
        let event_payload_json = serde_json::to_string(&event_payload)
            .map_err(|error| A0Error::InvalidCommand(format!("event JSON: {error}")))?;
        let request = CommandRequest {
            scope: command.context.principal_scope.clone(),
            idempotency_key: command.command_id.as_str().to_owned(),
            command_identity: COMMAND_IDENTITY.to_owned(),
            payload: command_payload,
        };
        let event = EventDraft::new(
            AGGREGATE_TYPE,
            command.session_id.as_str(),
            EVENT_TYPE,
            EVENT_SCHEMA_VERSION,
            event_payload_json,
            command.context.provenance_json.clone(),
            now_ms,
        )
        .with_correlation(command.request_id.as_str())
        .with_causation(command.command_id.as_str())
        .with_outbox(OUTBOX_DESTINATION);
        Ok(Self {
            expected_system_revision,
            expected_aggregate_revision: current_aggregate_revision,
            aggregate_id: command.session_id.as_str().to_owned(),
            response_json,
            command: request,
            event,
        })
    }

    pub(super) fn to_idempotent_command(&self, now_ms: u64) -> IdempotentCommand {
        IdempotentCommand {
            request: self.command.clone(),
            response_json: self.response_json.clone(),
            plan: self.to_mutation_plan(now_ms),
        }
    }

    pub(super) fn to_mutation_plan(&self, now_ms: u64) -> MutationPlan {
        MutationPlan::new()
            .bump_system_revision(self.expected_system_revision, now_ms)
            .bump_aggregate_revision(
                AGGREGATE_TYPE,
                &self.aggregate_id,
                self.expected_aggregate_revision,
                now_ms,
            )
            .append_event(self.event.clone())
    }
}
