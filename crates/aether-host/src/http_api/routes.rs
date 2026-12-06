//! CP2-B2 HTTP routing.
//!
//! Every business handler calls exactly one [`CoreTaskApi`] method. There is no
//! task state here, no second filter engine and no direct persistence access.

use serde_json::{json, Map, Value};
use tiny_http::{Header, Method};

use aether_core::host_api::{
    task_snapshot_from_view, CommandOutcome, CoreApiError, TaskCommandErrorView, TaskCreateRequest,
    TaskEventDetail, TaskListQuery, TaskListView, TaskStatusView, TaskTransitionRequest, TaskView,
};
use aether_protocol::TaskSnapshot;

use super::security::{RotationError, ALLOWED_ORIGIN};
use super::HttpContext;

/// API version reported by `/api/v1/health`.
pub const API_VERSION: u32 = 1;

/* -------------------------------------------------------------------------- */
/*  Outcomes                                                                  */
/* -------------------------------------------------------------------------- */

/// A fully-formed HTTP response.
#[derive(Debug)]
pub struct HttpOutcome {
    pub status: u16,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
}

impl HttpOutcome {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            headers: vec![
                Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                    .expect("static header"),
            ],
            body: value.to_string().into_bytes(),
        }
    }
}

/// Convert an auth-route response into an HTTP outcome.
///
/// AETHER-LOCAL-IDENTITY-2A. The auth module builds its own body because it has
/// a status code and JSON that no other route shares (401/409/429/503 with a
/// machine-readable `error`), so it returns a small struct and this maps it.
fn to_outcome(response: super::auth_routes::AuthResponse) -> HttpOutcome {
    HttpOutcome::json(response.status, response.body)
}

/// Parse a request body that must be a JSON object.
///
/// Auth bodies are objects of named string fields; anything else is refused
/// before a route sees it.
fn parse_json_object(body: &[u8]) -> Result<Value, ErrorKind> {
    let value: Value = serde_json::from_slice(body).map_err(|_| ErrorKind::InvalidJson)?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(ErrorKind::InvalidBody)
    }
}

/// Typed error kinds produced by the transport or derived from a Core result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    UriTooLong,
    HeaderTooLarge,
    ForbiddenHost,
    ForbiddenOrigin,
    Unauthorized,
    PayloadTooLarge,
    InvalidBody,
    InvalidJson,
    MissingField,
    /// P1-2E-B2-4B: the request was understood but cannot be applied.
    Unprocessable,
    MethodNotAllowed,
    NotFound,
    Overloaded,
    ShuttingDown,
    RateLimited,
    Internal,
    /// A Core error, already classified for transport.
    Core(CoreApiError),
    /// A Core command rejection, already classified for transport.
    Rejection(TaskCommandErrorView),
}

impl ErrorKind {
    /// HTTP status for this kind.
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::UriTooLong => 414,
            Self::HeaderTooLarge => 431,
            Self::ForbiddenHost | Self::ForbiddenOrigin => 403,
            Self::Unauthorized => 401,
            Self::PayloadTooLarge => 413,
            Self::InvalidBody | Self::InvalidJson | Self::MissingField => 400,
            Self::Unprocessable => 422,
            Self::MethodNotAllowed => 405,
            Self::NotFound => 404,
            Self::Overloaded | Self::RateLimited => 429,
            Self::ShuttingDown => 503,
            Self::Internal => 500,
            Self::Core(error) => core_status(error),
            Self::Rejection(_) => 409,
        }
    }

    /// Stable machine-readable code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UriTooLong => "URI_TOO_LONG",
            Self::HeaderTooLarge => "HEADER_TOO_LARGE",
            Self::ForbiddenHost => "FORBIDDEN_HOST",
            Self::ForbiddenOrigin => "FORBIDDEN_ORIGIN",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            Self::InvalidBody => "INVALID_BODY",
            Self::InvalidJson => "INVALID_JSON",
            Self::MissingField => "MISSING_FIELD",
            Self::Unprocessable => "UNPROCESSABLE",
            Self::MethodNotAllowed => "METHOD_NOT_ALLOWED",
            Self::NotFound => "NOT_FOUND",
            Self::Overloaded => "OVERLOADED",
            Self::ShuttingDown => "SHUTTING_DOWN",
            Self::RateLimited => "RATE_LIMITED",
            Self::Internal => "INTERNAL",
            Self::Core(error) => core_code(error),
            Self::Rejection(rejection) => rejection_code(rejection),
        }
    }

    /// Whether the caller may safely retry the same request.
    #[must_use]
    pub fn retryable(&self) -> bool {
        match self {
            Self::Overloaded | Self::RateLimited => true,
            Self::Core(CoreApiError::RuntimeUnavailable(_)) => true,
            Self::Core(CoreApiError::AdmissionRejected { retryable, .. }) => *retryable,
            // Fail-closed: an unknown commit outcome must never be retried.
            Self::Core(CoreApiError::CommitOutcomeUnknown) => false,
            _ => false,
        }
    }
}

/* -------------------------------------------------------------------------- */
/*  P1-5: conversation, message and artifact helpers                          */
/* -------------------------------------------------------------------------- */

/// Serialize a conversation view.
fn conversation_json(view: &aether_core::host_api::ConversationView) -> Value {
    json!({
        "conversation_id": view.conversation_id,
        "title": view.title,
        "created_at_ms": view.created_at_ms,
        "updated_at_ms": view.updated_at_ms,
    })
}

/// P1-8-4: the response to a conversation delete.
///
/// `deleted: false` is the replay-safe "there was nothing there" answer: a delete
/// of an absent conversation is a request whose goal already holds, so it is not a
/// 404. The counters describe what the cascade removed and what it queued for the
/// cleanup worker, and `request_id` echoes the caller's so a retry can be tied to
/// the response it is replaying.
fn conversation_delete_response(
    report: &aether_core::ConversationDeleteReport,
) -> HttpOutcome {
    let deleted = !report.deleted_task_ids.is_empty()
        || report.deleted_runs > 0
        || report.deleted_results > 0
        || report.deleted_recoveries > 0
        || report.deleted_messages > 0
        || report.deleted_artifacts > 0
        || report.queued_cleanups > 0;
    HttpOutcome::json(
        200,
        json!({
            "outcome": "deleted",
            "deleted": deleted,
            "conversation_id": report.conversation_id,
            "request_id": report.request_id,
            "deleted_task_ids": report.deleted_task_ids,
            "deleted_runs": report.deleted_runs,
            "deleted_results": report.deleted_results,
            "deleted_recoveries": report.deleted_recoveries,
            "deleted_messages": report.deleted_messages,
            "deleted_artifacts": report.deleted_artifacts,
            "queued_cleanups": report.queued_cleanups,
        }),
    )
}

/// Serialize a message view.
fn message_json(view: &aether_core::host_api::MessageView) -> Value {
    json!({
        "message_id": view.message_id,
        "conversation_id": view.conversation_id,
        "role": view.role,
        "content": view.content,
        "agent_run_id": view.agent_run_id,
        "created_at_ms": view.created_at_ms,
    })
}

/// Serialize an artifact view.
///
/// Deliberately omits `storage_key`: the key is the one server-side fact that
/// keeps payload names unguessable, so it never crosses to a client. The
/// download URL is derived from the artifact id instead.
fn artifact_json(view: &aether_core::host_api::ArtifactView) -> Value {
    json!({
        "artifact_id": view.artifact_id,
        "agent_run_id": view.agent_run_id,
        "originating_message_id": view.originating_message_id,
        "filename": view.filename,
        "media_type": view.media_type,
        "size_bytes": view.size_bytes,
        "digest": view.digest,
        "created_at_ms": view.created_at_ms,
    })
}

/// Run one conversation command and return the conversation it produced.
fn execute_conversation(
    context: &HttpContext,
    command: aether_core::ConversationCommand,
) -> Result<aether_core::host_api::ConversationView, ErrorKind> {
    match context.api.submit_conversation_command(command) {
        Ok(aether_core::ConversationCommandSuccess::Conversation(view)) => {
            Ok(aether_core::host_api::ConversationView::from(view))
        }
        Ok(other) => Err(ErrorKind::Core(aether_core::host_api::CoreApiError::ReadFailed(
            format!("unexpected conversation command result: {other:?}"),
        ))),
        Err(error) => Err(ErrorKind::Core(error)),
    }
}

/// Run one conversation command and return the message it produced.
fn execute_message(
    context: &HttpContext,
    command: aether_core::ConversationCommand,
) -> Result<aether_core::host_api::MessageView, ErrorKind> {
    match context.api.submit_conversation_command(command) {
        Ok(aether_core::ConversationCommandSuccess::Message(view)) => {
            Ok(aether_core::host_api::MessageView::from(view))
        }
        Ok(other) => Err(ErrorKind::Core(aether_core::host_api::CoreApiError::ReadFailed(
            format!("unexpected conversation command result: {other:?}"),
        ))),
        Err(error) => Err(ErrorKind::Core(error)),
    }
}

/// Build the download response for one verified artifact.
///
/// The filename is sanitized again here even though the schema and the Core both
/// refuse unsafe names: this is the last place before it becomes a header value,
/// and a header containing a newline would be a response-splitting bug.
/// Decode standard base64 (RFC 4648 §4) into bytes.
///
/// Deliberately local rather than a dependency: this is the only place the Host
/// accepts opaque bytes from a client, so keeping the decoder here means the
/// accepted alphabet and padding rules are visible next to the call site that
/// enforces the size bound. Whitespace is rejected rather than skipped -- a body
/// that needs cleaning up is a body this surface should not be guessing about.
fn base64_decode(input: &str) -> Result<Vec<u8>, ()> {
    fn value(byte: u8) -> Result<u8, ()> {
        match byte {
            b'A'..=b'Z' => Ok(byte - b'A'),
            b'a'..=b'z' => Ok(byte - b'a' + 26),
            b'0'..=b'9' => Ok(byte - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(()),
        }
    }

    let bytes = input.as_bytes();
    if bytes.len() % 4 != 0 {
        return Err(());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let pad = match (chunk[2], chunk[3]) {
            (b'=', b'=') => 2,
            (_, b'=') => 1,
            _ => 0,
        };
        let a = u32::from(value(chunk[0])?);
        let b = u32::from(value(chunk[1])?);
        let c = if pad == 2 { 0 } else { u32::from(value(chunk[2])?) };
        let d = if pad >= 1 { 0 } else { u32::from(value(chunk[3])?) };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((triple >> 16) as u8);
        if pad < 2 {
            out.push((triple >> 8) as u8);
        }
        if pad < 1 {
            out.push(triple as u8);
        }
    }
    Ok(out)
}

fn artifact_download_outcome(
    download: &aether_core::host_api::ArtifactDownload,
) -> HttpOutcome {
    let filename = if aether_core::api_is_safe_filename(&download.view.filename) {
        download.view.filename.clone()
    } else {
        format!("artifact-{}", download.view.artifact_id)
    };
    // RFC 6266: an ASCII `filename` plus a UTF-8 `filename*` so a CJK name
    // survives, and the fallback stays readable for a client that ignores it.
    let ascii = filename
        .chars()
        .map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' { c } else { '_' })
        .collect::<String>();
    let encoded = filename
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect::<String>();
    HttpOutcome {
        status: 200,
        headers: vec![
            Header::from_bytes("Content-Type", download.view.media_type.as_str())
                .expect("media type is stored ASCII"),
            Header::from_bytes(
                "Content-Disposition",
                format!(
                    "attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
                ),
            )
            .expect("disposition is ASCII"),
            Header::from_bytes("Content-Length", download.bytes.len().to_string())
                .expect("length is ASCII"),
            Header::from_bytes("X-Content-Type-Options", "nosniff").expect("static header"),
        ],
        body: download.bytes.clone(),
    }
}

fn core_status(error: &CoreApiError) -> u16 {
    match error {
        CoreApiError::InvalidRequest(_) => 400,
        CoreApiError::TaskNotFound { .. }
        | CoreApiError::AgentRunNotFound { .. }
        | CoreApiError::ConversationNotFound { .. }
        | CoreApiError::ArtifactNotFound { .. } => 404,
        // P1-5: the artifact row is real but its bytes are gone or damaged.
        // 410 rather than 404: the caller asked for something that should exist,
        // and "gone" is the honest answer.
        CoreApiError::ArtifactUnavailable { .. } => 410,
        // P1-3A-3-B2: the run exists (or not) but offers no delivered result.
        CoreApiError::AgentResultNotFound { .. } => 404,
        // P1-2D-B: the id belongs to another Task - a conflict, not a bad request.
        CoreApiError::AgentRunOwnershipConflict { .. }
        // P1-2E-B2-4B: the worker holds the attempt, or the decision clashes
        // with one already recorded. Both are conflicts, not bad requests.
        | CoreApiError::AgentRunWorkerActive { .. }
        | CoreApiError::AgentRunAlreadyDecided { .. } => 409,
        // The status or the evidence does not allow this decision: the request
        // was understood, so 422 rather than 400.
        CoreApiError::AgentRunNotRecoverable { .. } => 422,
        // P1-2D-D: business conflicts on a well-formed request are 409, not 400.
        CoreApiError::AgentRunRevisionConflict { .. }
        | CoreApiError::AgentRunNotSubmittable { .. } => 409,
        CoreApiError::RuntimeUnavailable(_) => 503,
        CoreApiError::AdmissionRejected { .. } => 429,
        CoreApiError::PersistenceFailure(_) | CoreApiError::ReadFailed(_) => 500,
        CoreApiError::CommitOutcomeUnknown => 504,
        CoreApiError::NotProcessed => 503,
    }
}

fn core_code(error: &CoreApiError) -> &'static str {
    match error {
        CoreApiError::InvalidRequest(_) => "INVALID_REQUEST",
        CoreApiError::TaskNotFound { .. } => "TASK_NOT_FOUND",
        CoreApiError::AgentRunNotFound { .. } => "AGENT_RUN_NOT_FOUND",
        CoreApiError::ConversationNotFound { .. } => "CONVERSATION_NOT_FOUND",
        CoreApiError::ArtifactNotFound { .. } => "ARTIFACT_NOT_FOUND",
        CoreApiError::ArtifactUnavailable { .. } => "ARTIFACT_UNAVAILABLE",
        CoreApiError::AgentResultNotFound { .. } => "AGENT_RESULT_NOT_FOUND",
        CoreApiError::AgentRunOwnershipConflict { .. } => "AGENT_RUN_OWNERSHIP_CONFLICT",
        CoreApiError::AgentRunWorkerActive { .. } => "AGENT_RUN_WORKER_ACTIVE",
        CoreApiError::AgentRunNotRecoverable { .. } => "AGENT_RUN_NOT_RECOVERABLE",
        CoreApiError::AgentRunAlreadyDecided { .. } => "AGENT_RUN_ALREADY_DECIDED",
        CoreApiError::AgentRunRevisionConflict { .. } => "AGENT_RUN_REVISION_CONFLICT",
        CoreApiError::AgentRunNotSubmittable { .. } => "AGENT_RUN_NOT_SUBMITTABLE",
        CoreApiError::RuntimeUnavailable(_) => "RUNTIME_UNAVAILABLE",
        CoreApiError::AdmissionRejected { .. } => "ADMISSION_REJECTED",
        CoreApiError::PersistenceFailure(_) => "PERSISTENCE_FAILURE",
        CoreApiError::CommitOutcomeUnknown => "COMMIT_OUTCOME_UNKNOWN",
        CoreApiError::NotProcessed => "NOT_PROCESSED",
        CoreApiError::ReadFailed(_) => "READ_FAILED",
    }
}

fn rejection_code(rejection: &TaskCommandErrorView) -> &'static str {
    match rejection {
        TaskCommandErrorView::InvalidRequest(_) => "INVALID_REQUEST",
        TaskCommandErrorView::InvalidTransition { .. } => "INVALID_TRANSITION",
        TaskCommandErrorView::TaskNotFound { .. } => "TASK_NOT_FOUND",
        TaskCommandErrorView::RevisionConflict { .. } => "REVISION_CONFLICT",
        TaskCommandErrorView::IdempotencyConflict { .. } => "IDEMPOTENCY_CONFLICT",
    }
}

/// Build the uniform error body.
///
/// Internal Rust messages, file paths and SQLite details are never echoed.
#[must_use]
pub fn error_response(kind: &ErrorKind) -> HttpOutcome {
    let mut body = json!({
        "error": {
            "code": kind.code(),
            "message": kind.code().replace('_', " ").to_ascii_lowercase(),
            "retryable": kind.retryable(),
        }
    });
    if let ErrorKind::Rejection(rejection) = kind {
        body["error"]["detail"] = rejection_detail(rejection);
    }
    HttpOutcome::json(kind.status(), body)
}

fn rejection_detail(rejection: &TaskCommandErrorView) -> Value {
    match rejection {
        TaskCommandErrorView::InvalidRequest(_) => Value::Null,
        TaskCommandErrorView::InvalidTransition { task_id, from, to } => json!({
            "task_id": task_id,
            "from": from.as_wire(),
            "to": to.as_wire(),
        }),
        TaskCommandErrorView::TaskNotFound { task_id } => json!({ "task_id": task_id }),
        TaskCommandErrorView::RevisionConflict {
            task_id,
            expected,
            actual,
        } => json!({ "task_id": task_id, "expected": expected, "actual": actual }),
        TaskCommandErrorView::IdempotencyConflict { key } => json!({ "idempotency_key": key }),
    }
}

/// Health payload.
#[must_use]
pub fn health_response() -> HttpOutcome {
    HttpOutcome::json(
        200,
        json!({ "status": "ready", "api_version": API_VERSION }),
    )
}

fn bootstrap_response(token: String) -> HttpOutcome {
    HttpOutcome::json(
        200,
        json!({
            "session_token": token,
            "token_type": "Bearer",
            "api_version": API_VERSION,
            "origin": ALLOWED_ORIGIN,
        }),
    )
}

/* -------------------------------------------------------------------------- */
/*  Serialisation                                                             */
/* -------------------------------------------------------------------------- */

/// Serialize a Task using the single authoritative wire contract.
///
/// The body is produced by serializing `aether_protocol::TaskSnapshot` itself,
/// so the HTTP payload cannot drift from the protocol, the JSON Schema or the
/// generated TypeScript types. `status_wire` is deliberately NOT emitted: the
/// wire carries exactly one status field, and a Task whose persisted status is
/// unrecognised is rejected rather than published with a null status.
fn task_json(task: &TaskSnapshot) -> Value {
    serde_json::to_value(task).unwrap_or_else(|error| {
        // A TaskSnapshot is a plain serde struct; serialization cannot fail for
        // any value that was successfully constructed.
        unreachable!("TaskSnapshot must serialize: {error}")
    })
}

/// Map the application view to the authoritative contract, or a Core error.
fn snapshot_of(task: &TaskView) -> Result<TaskSnapshot, ErrorKind> {
    task_snapshot_from_view(task).map_err(ErrorKind::Core)
}

fn list_json(page: &TaskListView) -> Result<Value, ErrorKind> {
    let items = page
        .items
        .iter()
        .map(snapshot_of)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "system_revision": page.system_revision,
        "items": items.iter().map(task_json).collect::<Vec<_>>(),
        "has_more": page.has_more,
        "next_cursor": page.next_cursor,
        "total": page.total,
    }))
}

fn event_detail_json(detail: &TaskEventDetail) -> Value {
    match detail {
        TaskEventDetail::Created { revision } => {
            json!({ "kind": "created", "revision": revision })
        }
        TaskEventDetail::Transitioned { from, to, revision } => json!({
            "kind": "transitioned",
            "from": from,
            "to": to,
            "revision": revision,
        }),
        TaskEventDetail::ExecutionRequested {
            revision,
            run_id,
            agent_id,
        } => json!({
            "kind": "execution_requested",
            "revision": revision,
            "run_id": run_id,
            "agent_id": agent_id,
        }),
        TaskEventDetail::ExecutionCompleted {
            to,
            revision,
            reason,
        } => json!({
            "kind": "execution_completed",
            "to": to,
            "revision": revision,
            "reason": reason,
        }),
        TaskEventDetail::Unsupported {
            event_type,
            schema_version,
            payload_json,
        } => json!({
            "kind": "unsupported",
            "event_type": event_type,
            "schema_version": schema_version,
            "raw_payload": payload_json,
        }),
    }
}

fn command_outcome_response(outcome: CommandOutcome, created: bool) -> Result<HttpOutcome, ErrorKind> {
    Ok(match outcome {
        CommandOutcome::Committed { task, replayed } => HttpOutcome::json(
            if created { 201 } else { 200 },
            json!({
                "outcome": "committed",
                "final_result_known": true,
                "replayed": replayed,
                "task": task_json(&snapshot_of(&task)?),
            }),
        ),
        // Never retried automatically by this adapter.
        CommandOutcome::AcceptedPending => HttpOutcome::json(
            202,
            json!({
                "outcome": "accepted_pending",
                "final_result_known": false,
                "retry_allowed_with_new_identity": false,
                "guidance": "resubmit with the same scope, idempotency_key and request_id",
            }),
        ),
        CommandOutcome::Rejected(rejection) => error_response(&ErrorKind::Rejection(rejection)),
    })
}

/* -------------------------------------------------------------------------- */
/*  Request parsing                                                           */
/* -------------------------------------------------------------------------- */

fn parse_json_body(body: &[u8]) -> Result<Map<String, Value>, ErrorKind> {
    if body.is_empty() {
        return Err(ErrorKind::InvalidBody);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| ErrorKind::InvalidJson)?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(ErrorKind::InvalidJson),
    }
}

fn required_str(map: &Map<String, Value>, field: &str) -> Result<String, ErrorKind> {
    match map.get(field) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.clone()),
        _ => Err(ErrorKind::MissingField),
    }
}

/// Read an optional string field.
///
/// Absent and `null` both mean "not supplied"; anything else that is not a
/// string is rejected rather than coerced, so a client sending `{"description":
/// 42}` is told its body is wrong instead of silently losing the value.
fn optional_str(map: &Map<String, Value>, field: &str) -> Result<Option<String>, ErrorKind> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ErrorKind::InvalidBody),
    }
}

fn required_u64(map: &Map<String, Value>, field: &str) -> Result<u64, ErrorKind> {
    match map.get(field) {
        Some(Value::Number(number)) => number.as_u64().ok_or(ErrorKind::MissingField),
        _ => Err(ErrorKind::MissingField),
    }
}

fn parse_create_body(body: &[u8]) -> Result<TaskCreateRequest, ErrorKind> {
    let map = parse_json_body(body)?;
    Ok(TaskCreateRequest {
        task_id: required_str(&map, "task_id")?,
        run_id: required_str(&map, "run_id")?,
        agent_id: required_str(&map, "agent_id")?,
        title: required_str(&map, "title")?,
        // P1-3A-12: optional by contract. An older client that does not send it
        // is a Task described by its title alone, not an error -- the same shape
        // the Core stores for rows created before schema v9.
        description: optional_str(&map, "description")?.unwrap_or_default(),
        idempotency_key: required_str(&map, "idempotency_key")?,
        request_id: required_str(&map, "request_id")?,
    })
}

fn parse_transition_body(body: &[u8]) -> Result<(u64, String, String), ErrorKind> {
    let map = parse_json_body(body)?;
    Ok((
        required_u64(&map, "expected_revision")?,
        required_str(&map, "idempotency_key")?,
        required_str(&map, "request_id")?,
    ))
}

fn query_param(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key == name {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_status(value: &str) -> Result<Option<TaskStatusView>, ErrorKind> {
    if value.is_empty() {
        return Ok(None);
    }
    TaskStatusView::from_wire(value)
        .map(Some)
        .ok_or(ErrorKind::InvalidBody)
}

/* -------------------------------------------------------------------------- */
/*  Dispatch                                                                  */
/* -------------------------------------------------------------------------- */

/// Route one authenticated request to the Core API.
///
/// `operator_label` is the LOCAL SELF-DESCRIPTION the caller supplied in
/// `X-Operator-Name`, already cleaned by [`security::LocalOperator`]. It is not
/// a credential and is only used when a human decision needs an audit label.
pub fn dispatch(
    context: &HttpContext,
    method: &Method,
    path: &str,
    url: &str,
    body: &[u8],
    operator_label: Option<&str>,
    session_header: Option<&str>,
) -> Result<HttpOutcome, ErrorKind> {
    if method == &Method::Options {
        return Ok(preflight(path));
    }

    let verb = method.as_str();

    if verb == "GET" && path == "/api/v1/health" {
        return Ok(health_response());
    }

    /* --- AETHER-LOCAL-IDENTITY-2A: the literal pre-login surface ---------- */
    //
    // These four are the only routes reachable without a bearer token, because
    // the login page cannot be drawn without them. Everything below still goes
    // through the token gate that the caller (`http_api::mod`) applies.
    if verb == "GET" && path == "/api/v1/auth/state" {
        return Ok(to_outcome(super::auth_routes::state(context, session_header)));
    }
    if verb == "POST" && path == "/api/v1/auth/initialize" {
        let value = parse_json_object(body)?;
        return Ok(to_outcome(super::auth_routes::initialize(context, &value)));
    }
    if verb == "POST" && path == "/api/v1/auth/login" {
        let value = parse_json_object(body)?;
        return Ok(to_outcome(super::auth_routes::login(context, &value)));
    }
    if verb == "GET" && path == "/api/v1/auth/session" {
        return Ok(to_outcome(super::auth_routes::session(
            context,
            session_header,
        )));
    }
    if verb == "POST" && path == "/api/v1/auth/logout" {
        return Ok(to_outcome(super::auth_routes::logout(context, session_header)));
    }
    // AETHER-LOCAL-IDENTITY-2C: administrator-confirmed reset. Both are public
    // routes -- a person who forgot the password cannot authenticate first -- and
    // both are protected by the challenge plus the shell's elevation check.
    if verb == "POST" && path == "/api/v1/auth/reset/begin" {
        return Ok(to_outcome(super::auth_routes::reset_begin(context)));
    }
    if verb == "POST" && path == "/api/v1/auth/reset/complete" {
        let value = parse_json_object(body)?;
        return Ok(to_outcome(super::auth_routes::reset_complete(context, &value)));
    }
    if verb == "POST" && path == "/api/v1/auth/password" {
        let value = parse_json_object(body)?;
        return Ok(to_outcome(super::auth_routes::change_password(context, &value)));
    }

    if verb == "POST" && path == "/api/v1/bootstrap" {
        // AETHER-LOCAL-IDENTITY-2A-R1: a bearer token is only issued to a caller
        // that presents THIS request's session credential.
        //
        // The earlier form asked `is_authenticated()` -- "has anybody signed in
        // in this process" -- which is a global fact, not a property of the
        // request. A second local process could then bootstrap while the user
        // was signed in, and receive a token for a session it never held. The
        // check is now per request: the caller must present the live session id
        // in `X-Aether-Session`, and it must match the one this Host issued.
        //
        // Ordering: this runs before the bootstrap lock, so a caller without a
        // credential never serialises against a legitimate one.
        let presented = session_header.unwrap_or("");
        if context
            .local_sessions
            .verify_peek(presented, std::time::Instant::now())
            .is_err()
        {
            return Ok(HttpOutcome {
                status: 401,
                headers: vec![
                    Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                        .expect("static header"),
                ],
                body: serde_json::json!({
                    "error": "NOT_SIGNED_IN",
                    "message": "sign in before bootstrapping the API session",
                })
                .to_string()
                .into_bytes(),
            });
        }
        // P1-2E-B2-8.1-R1: admission, rotation and idle renewal form ONE
        // critical section, held by the bootstrap rotation lock.
        //
        // Linearization point: the moment `rotate` installs the new token while
        // this guard is held. Two concurrent bootstraps therefore serialise --
        // each installs its own token, and only the last one verifies
        // afterwards. Note that the ORDER OF RESPONSE ARRIVAL says nothing about
        // the rotation order: a client must not infer which token is live from
        // who answered first. The server state is the authority.
        // The lock serialises rotation; it no longer counts requests. This is a
        // single-user desktop process on loopback, so a rate limit only ever
        // punished the legitimate user reloading the window.
        let Ok(_rotation) = context.bootstrap.lock() else {
            return Err(ErrorKind::Internal);
        };
        // Hand out the token that is already live instead of rotating it.
        //
        // This process mints one token per lifetime and every page load asks for
        // it. Rotating here made a plain reload invalidate the token a second
        // window -- or the operator's own script -- was holding, which surfaced
        // as `UNAUTHORIZED` for a session nobody had attacked. The token is still
        // 256 bits from the OS CSPRNG, still compared in constant time, still
        // dead when the process exits; only the per-request rotation is gone.
        let current = match context.token.reveal_current() {
            Ok(token) => token,
            // `reveal_current` never generates, so entropy cannot fail here; both
            // arms are kept so a future change to the helper cannot silently
            // turn a failure into a successful bootstrap.
            Err(RotationError::NoEntropy | RotationError::Poisoned) => {
                return Err(ErrorKind::Internal)
            }
        };
        context.session.renew(std::time::Instant::now());
        // Only the NEW token is returned. There is no fallback path.
        return Ok(bootstrap_response(current.reveal_to_bootstrap().to_owned()));
    }

    if verb == "POST" && path == "/api/v1/tasks" {
        let request = parse_create_body(body)?;
        let outcome = context.api.create_task(request).map_err(ErrorKind::Core)?;
        return command_outcome_response(outcome, true);
    }

    if verb == "GET" && path == "/api/v1/tasks" {
        let status = parse_status(&query_param(url, "status").unwrap_or_default())?;
        let limit = match query_param(url, "limit") {
            Some(raw) => Some(raw.parse::<u32>().map_err(|_| ErrorKind::InvalidBody)?),
            None => None,
        };
        let cursor = query_param(url, "cursor");
        let page = context
            .api
            .list_tasks(TaskListQuery {
                status,
                limit,
                cursor,
            })
            .map_err(ErrorKind::Core)?;
        return Ok(HttpOutcome::json(200, list_json(&page)?));
    }

    if let Some(rest) = path.strip_prefix("/api/v1/tasks/") {
        if let Some(raw_id) = rest.strip_suffix("/agent-runs") {
            let task_id = decode_task_id(raw_id)?;
            match verb {
                "POST" => {
                    let request = parse_agent_run_create_body(body, &task_id)?;
                    let run = context
                        .api
                        .create_agent_run(request)
                        .map_err(ErrorKind::Core)?;
                    return Ok(HttpOutcome::json(201, agent_run_json(&run)));
                }
                "GET" => {
                    let limit = query_param(url, "limit")
                        .map(|raw| raw.parse::<u32>().map_err(|_| ErrorKind::InvalidBody))
                        .transpose()?;
                    let list = context
                        .api
                        .list_agent_runs_for_task(&task_id, limit)
                        .map_err(ErrorKind::Core)?;
                    return Ok(HttpOutcome::json(200, agent_run_list_json(&list)));
                }
                _ => return Err(ErrorKind::MethodNotAllowed),
            }
        }
    }
    if let Some(rest) = path.strip_prefix("/api/v1/tasks/") {
        // /{id}/events
        if let Some(raw_id) = rest.strip_suffix("/events") {
            if verb != "GET" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let task_id = decode_task_id(raw_id)?;
            let limit = match query_param(url, "limit") {
                Some(raw) => Some(raw.parse::<u32>().map_err(|_| ErrorKind::InvalidBody)?),
                None => None,
            };
            let page = context
                .api
                .get_task_events(&task_id, limit)
                .map_err(ErrorKind::Core)?;
            let events: Vec<Value> = page
                .events
                .iter()
                .map(|event| {
                    json!({
                        "event_id": event.event_id,
                        "event_type": event.event_type,
                        "aggregate_sequence": event.aggregate_sequence,
                        "global_sequence": event.global_sequence,
                        "created_at_ms": event.created_at_ms,
                        "detail": event_detail_json(&event.detail),
                    })
                })
                .collect();
            return Ok(HttpOutcome::json(
                200,
                json!({ "task_id": page.task_id, "events": events }),
            ));
        }

        // /{id}/start | /{id}/cancel
        for (suffix, request) in [
            ("/start", TaskTransitionRequest::Start),
            ("/cancel", TaskTransitionRequest::Cancel),
        ] {
            if let Some(raw_id) = rest.strip_suffix(suffix) {
                if verb != "POST" {
                    return Err(ErrorKind::MethodNotAllowed);
                }
                let task_id = decode_task_id(raw_id)?;
                let (revision, key, request_id) = parse_transition_body(body)?;
                let outcome = context
                    .api
                    .transition_task(&task_id, revision, request, &key, &request_id)
                    .map_err(ErrorKind::Core)?;
                return command_outcome_response(outcome, false);
            }
        }

        // /{id}
        if rest.contains('/') {
            return Err(ErrorKind::NotFound);
        }

        // P1-8-4: DELETE /api/v1/tasks/{id}
        //
        // The body carries the same three fields every mutating Task route takes,
        // because a delete is a revision-fenced command like the rest: the caller
        // names the revision it believes the Task is at, its idempotency key and
        // its request id. The handler does nothing but call the Core, which owns
        // the worker-slot check and the cascade -- a Host that queried anything
        // first would be a second opinion about whether the delete is safe.
        if verb == "DELETE" {
            let task_id = decode_task_id(rest)?;
            let (revision, key, request_id) = parse_transition_body(body)?;
            let outcome = context
                .api
                .delete_task(&task_id, revision, &key, &request_id)
                .map_err(ErrorKind::Core)?;
            return command_outcome_response(outcome, false);
        }

        if verb != "GET" {
            return Err(ErrorKind::MethodNotAllowed);
        }
        let task_id = decode_task_id(rest)?;
        let task = context.api.get_task(&task_id).map_err(ErrorKind::Core)?;
        return Ok(HttpOutcome::json(200, task_json(&snapshot_of(&task)?)));
    }


    // -----------------------------------------------------------------------
    // P1-2C: AgentRun routes
    // -----------------------------------------------------------------------
    //
    // These handlers only call `CoreTaskApi`. They never touch the Store, never
    // create a worker and never advance a lifecycle themselves: creation submits
    // one Core command, reads submit one Core query, and scheduling/execution
    // stay with the Runtime Loop.
    // POST /api/v1/agent-runs/{id}/recovery
    //
    // P1-2E-B2-4B: record one human decision about an unsettled run. The handler
    // validates the request shape only; every decision rule, the worker check,
    // the revision fence and the audit live in the Core.
    //
    // `operator` is deliberately NOT accepted from the body: the host
    // authenticates a session, not a person, and the Core fills the value in.
    if let Some(raw_id) = path.strip_prefix("/api/v1/agent-runs/") {
        if let Some(id_segment) = raw_id.strip_suffix("/recovery") {
            if verb != "POST" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let agent_run_id = decode_agent_run_id(id_segment)?;
            let request = parse_recovery_body(body)?;
            let run = context
                .api
                .decide_agent_run_recovery_as(
                    &agent_run_id,
                    request.decision.as_str(),
                    request.expected_revision,
                    &request.reason,
                    request.evidence_json.as_deref(),
                    operator_label,
                )
                .map_err(ErrorKind::Core)?;
            return Ok(HttpOutcome::json(200, agent_run_json(&run)));
        }
        // GET /api/v1/agent-runs/{id}/recovery-history
        //
        // P1-2E-B2-7: the recorded recovery decisions of one run, newest first.
        // Read-only: this handler submits one Core query and writes nothing, so
        // it can never create an audit row or advance a run.
        if let Some(id_segment) = raw_id.strip_suffix("/recovery-history") {
            if verb != "GET" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let agent_run_id = decode_agent_run_id(id_segment)?;
            let history = context
                .api
                .agent_run_recovery_history(&agent_run_id)
                .map_err(ErrorKind::Core)?;
            let Some(history) = history else {
                return Err(ErrorKind::Core(
                    aether_core::host_api::CoreApiError::AgentRunNotFound {
                        agent_run_id: agent_run_id.clone(),
                    },
                ));
            };
            return Ok(HttpOutcome::json(200, recovery_history_json(&history)));
        }
    }


    // POST /api/v1/agent-runs/{id}/submit
    //
    // P1-2D-B: the only way a run enters execution. The handler validates the
    // request shape and delegates every lifecycle decision to the Core; it never
    // names a target status, a timestamp or a provenance value.
    if let Some(raw_id) = path.strip_prefix("/api/v1/agent-runs/") {
        if let Some(id_segment) = raw_id.strip_suffix("/submit") {
            if verb != "POST" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let agent_run_id = decode_agent_run_id(id_segment)?;
            let expected_revision = parse_submit_body(body)?;
            let run = context
                .api
                .submit_agent_run_for_execution(&agent_run_id, expected_revision)
                .map_err(ErrorKind::Core)?;
            return Ok(HttpOutcome::json(200, agent_run_json(&run)));
        }
    }

    // POST /api/v1/agent-runs/{id}/cancel
    //
    /* ---------------------------------------------------------------- */
    /*  P1-5: conversations, messages and artifacts                      */
    /* ---------------------------------------------------------------- */

    // POST /api/v1/agent-runs/{id}/attach
    //
    // Binds a run to the conversation and the exact message that asked for it.
    // The association is a column pair set at this moment; nothing downstream
    // infers it from a timestamp or the text of a prompt. The Core command owns
    // the rules (a run may not be re-homed, a message must belong to the
    // conversation), so this handler only parses and forwards.
    if let Some(raw_id) = path.strip_prefix("/api/v1/agent-runs/") {
        if let Some(id_segment) = raw_id.strip_suffix("/attach") {
            if verb != "POST" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let agent_run_id = decode_agent_run_id(id_segment)?;
            let map = parse_json_body(body)?;
            let conversation_id = required_str(&map, "conversation_id")?;
            let originating_message_id = optional_str(&map, "originating_message_id")?;
            match context.api.submit_conversation_command(
                aether_core::ConversationCommand::AttachRun {
                    agent_run_id: agent_run_id.clone(),
                    conversation_id: conversation_id.clone(),
                    originating_message_id: originating_message_id.clone(),
                },
            ) {
                Ok(_) => {
                    return Ok(HttpOutcome::json(
                        200,
                        json!({
                            "agent_run_id": agent_run_id,
                            "conversation_id": conversation_id,
                            "originating_message_id": originating_message_id,
                        }),
                    ))
                }
                Err(error) => return Err(ErrorKind::Core(error)),
            }
        }
    }

    // POST /api/v1/conversations/{id}/deliver
    //
    // Commits one delivery: the assistant message plus its files. Idempotent at
    // the storage layer -- `messages_one_delivery_per_run` makes a second call
    // for the same run return the rows that already exist instead of writing a
    // second answer. The bytes never travel back: `storage_key` is server-side
    // only and the response carries artifact metadata, addressed by id.
    // GET /api/v1/conversations/{id}/artifacts
    //
    // Every file delivered into one conversation, each naming the message it came
    // with. Read-only: this is what lets a chat re-open with its files still under
    // the requests that produced them. The conversation is resolved first so an
    // unknown id is a 404 rather than an empty list -- "this chat has no files"
    // and "this chat does not exist" must not look the same to a client.
    if let Some(rest) = path.strip_prefix("/api/v1/conversations/") {
        if let Some(id_segment) = rest.strip_suffix("/artifacts") {
            if verb != "GET" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let conversation_id = decode_agent_run_id(id_segment)?;
            let _ = context
                .api
                .get_conversation(&conversation_id)
                .map_err(ErrorKind::Core)?;
            let items = context
                .api
                .list_artifacts(&conversation_id)
                .map_err(ErrorKind::Core)?;
            return Ok(HttpOutcome::json(
                200,
                json!({
                    "conversation_id": conversation_id,
                    "items": items.iter().map(artifact_json).collect::<Vec<_>>(),
                }),
            ));
        }
    }

    if let Some(rest) = path.strip_prefix("/api/v1/conversations/") {
        if let Some(id_segment) = rest.strip_suffix("/deliver") {
            if verb != "POST" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let conversation_id = decode_agent_run_id(id_segment)?;
            let map = parse_json_body(body)?;
            let agent_run_id = required_str(&map, "agent_run_id")?;
            let message_id = required_str(&map, "message_id")?;
            let content = optional_str(&map, "content")?.unwrap_or_default();

            // Artifact payloads arrive base64-encoded: the body is JSON, so raw
            // bytes would have to be escaped. Decoding here is the only place a
            // client-supplied byte string enters the delivery path, and it is
            // bounded before the Core sees it.
            let mut artifacts = Vec::new();
            if let Some(items) = map.get("artifacts") {
                let Some(array) = items.as_array() else {
                    return Err(ErrorKind::InvalidBody);
                };
                for item in array {
                    let Some(record) = item.as_object() else {
                        return Err(ErrorKind::InvalidBody);
                    };
                    let filename = required_str(record, "filename")?;
                    let media_type = required_str(record, "media_type")?;
                    let encoded = required_str(record, "content_base64")?;
                    let Ok(bytes) = base64_decode(&encoded) else {
                        return Err(ErrorKind::InvalidBody);
                    };
                    artifacts.push(aether_core::ArtifactPayload {
                        filename,
                        media_type,
                        bytes,
                    });
                }
            }

            match context.api.submit_conversation_command(
                aether_core::ConversationCommand::Deliver {
                    draft: Box::new(aether_core::DeliveryDraft {
                        message_id,
                        conversation_id,
                        agent_run_id,
                        content,
                        artifacts,
                    }),
                },
            ) {
                Ok(aether_core::ConversationCommandSuccess::Delivered(outcome)) => {
                    return Ok(HttpOutcome::json(
                        200,
                        json!({
                            "message": message_json(&aether_core::host_api::MessageView::from(
                                outcome.message().clone(),
                            )),
                            "artifacts": outcome
                                .artifacts()
                                .iter()
                                .map(|artifact| artifact_json(&aether_core::host_api::ArtifactView::from(artifact)))
                                .collect::<Vec<_>>(),
                            "already_delivered": !outcome.was_inserted(),
                        }),
                    ))
                }
                Ok(other) => {
                    return Err(ErrorKind::Core(aether_core::host_api::CoreApiError::ReadFailed(
                        format!("unexpected delivery result: {other:?}"),
                    )))
                }
                Err(error) => return Err(ErrorKind::Core(error)),
            }
        }
    }

    // GET /api/v1/conversations
    if verb == "GET" && path == "/api/v1/conversations" {
        // `limit` is optional; an unparsable value simply means "use the default"
        // rather than an error, because a bad query string is not worth failing a
        // listing the user can still read.
        let limit = url
            .split_once('?')
            .and_then(|(_, query)| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("limit="))
            })
            .and_then(|raw| raw.parse::<u32>().ok());
        let items = context.api.list_conversations(limit).map_err(ErrorKind::Core)?;
        return Ok(HttpOutcome::json(
            200,
            json!({
                "items": items.iter().map(conversation_json).collect::<Vec<_>>(),
            }),
        ));
    }

    // POST /api/v1/conversations
    //
    // The title is optional: a conversation exists from the moment a user types,
    // which is before anything could summarise it.
    if verb == "POST" && path == "/api/v1/conversations" {
        let map = parse_json_body(body)?;
        let conversation_id = required_str(&map, "conversation_id")?;
        let title = map
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let created = execute_conversation(
            context,
            aether_core::ConversationCommand::CreateConversation {
                conversation_id,
                title,
            },
        )?;
        return Ok(HttpOutcome::json(201, conversation_json(&created)));
    }

    // GET /api/v1/conversations/{id} and /messages
    if let Some(rest) = path.strip_prefix("/api/v1/conversations/") {
        if let Some(id_segment) = rest.strip_suffix("/messages") {
            if verb == "GET" {
                let conversation_id = decode_agent_run_id(id_segment)?;
                // Tell "no such conversation" from "no messages" first: the message
                // query itself cannot distinguish them.
                let _ = context
                    .api
                    .get_conversation(&conversation_id)
                    .map_err(ErrorKind::Core)?;
                let items = context
                    .api
                    .list_messages(&conversation_id)
                    .map_err(ErrorKind::Core)?;
                return Ok(HttpOutcome::json(
                    200,
                    json!({
                        "conversation_id": conversation_id,
                        "items": items.iter().map(message_json).collect::<Vec<_>>(),
                    }),
                ));
            }
            if verb == "POST" {
                let conversation_id = decode_agent_run_id(id_segment)?;
                let map = parse_json_body(body)?;
                let message_id = required_str(&map, "message_id")?;
                let content = required_str(&map, "content")?;
                let created = execute_message(
                    context,
                    aether_core::ConversationCommand::AppendUserMessage {
                        message_id,
                        conversation_id,
                        content,
                    },
                )?;
                return Ok(HttpOutcome::json(201, message_json(&created)));
            }
            return Err(ErrorKind::MethodNotAllowed);
        }
        if verb == "GET" {
            let conversation_id = decode_agent_run_id(rest)?;
            let conversation = context
                .api
                .get_conversation(&conversation_id)
                .map_err(ErrorKind::Core)?;
            return Ok(HttpOutcome::json(200, conversation_json(&conversation)));
        }
        // P1-8-4: DELETE /api/v1/conversations/{id}
        //
        // Conversations carry no revision, so the body names only the idempotency
        // key and the request id. Everything that decides whether the delete is
        // safe -- which Tasks this chat owns, whether any of them is still
        // schedulable, whether a worker slot is held -- runs inside the one Core
        // command. Splitting it into several reads here would open a window in
        // which the scheduler could start an attempt.
        if verb == "DELETE" {
            let conversation_id = decode_agent_run_id(rest)?;
            let map = parse_json_body(body)?;
            let key = required_str(&map, "idempotency_key")?;
            let request_id = required_str(&map, "request_id")?;
            let report = context
                .api
                .delete_conversation(&conversation_id, &key, &request_id)
                .map_err(ErrorKind::Core)?;
            return Ok(conversation_delete_response(&report));
        }
        return Err(ErrorKind::MethodNotAllowed);
    }

    // GET /api/v1/artifacts/{id} and /download
    if let Some(rest) = path.strip_prefix("/api/v1/artifacts/") {
        if verb != "GET" {
            return Err(ErrorKind::MethodNotAllowed);
        }
        if let Some(id_segment) = rest.strip_suffix("/download") {
            let artifact_id = decode_agent_run_id(id_segment)?;
            let download = context
                .api
                .read_artifact_bytes(&artifact_id)
                .map_err(ErrorKind::Core)?;
            return Ok(artifact_download_outcome(&download));
        }
        let artifact_id = decode_agent_run_id(rest)?;
        let artifact = context
            .api
            .get_artifact(&artifact_id)
            .map_err(ErrorKind::Core)?;
        return Ok(HttpOutcome::json(200, artifact_json(&artifact)));
    }

    // P1-3A-7B-R2: record a cooperative cancellation request for one run.
    //
    // The handler decides nothing about status: it forwards the caller's revision
    // expectation to the Core, which records the intent on the row. The Runtime
    // observes that intent and signals the in-flight executor. Moving the run to
    // `cancelled` is the attempt's own terminal outcome, committed by the Runtime
    // — this route never writes a status.
    //
    // Declared before the plain detail route for the same reason `/result` is:
    // that route would otherwise treat `/cancel` as part of the id.
    if let Some(raw_id) = path.strip_prefix("/api/v1/agent-runs/") {
        if let Some(id_segment) = raw_id.strip_suffix("/cancel") {
            if verb != "POST" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let agent_run_id = decode_agent_run_id(id_segment)?;
            let expected_revision = parse_submit_body(body)?;
            let run = context
                .api
                .request_agent_run_cancellation(&agent_run_id, expected_revision)
                .map_err(ErrorKind::Core)?;
            return Ok(HttpOutcome::json(200, agent_run_json(&run)));
        }
    }

    // GET /api/v1/agent-runs/{id}/result
    //
    // P1-3A-3-B2: the delivered AgentResult of one run. Declared BEFORE the
    // plain detail route below, which would otherwise swallow `/result` as part
    // of the id and answer 404 AGENT_RUN_NOT_FOUND for a perfectly valid id.
    if let Some(raw_id) = path.strip_prefix("/api/v1/agent-runs/") {
        if let Some(id_segment) = raw_id.strip_suffix("/result") {
            if verb != "GET" {
                return Err(ErrorKind::MethodNotAllowed);
            }
            let agent_run_id = decode_agent_run_id(id_segment)?;
            // A run that is missing entirely and a run with nothing delivered
            // are different facts; only the latter is this endpoint's "no
            // result". The Core call distinguishes them, so a typo in the id
            // still reports AGENT_RUN_NOT_FOUND.
            let result = context
                .api
                .agent_run_result(&agent_run_id)
                .map_err(ErrorKind::Core)?;
            let Some(result) = result else {
                return Err(ErrorKind::Core(
                    aether_core::host_api::CoreApiError::AgentResultNotFound { agent_run_id },
                ));
            };
            return Ok(HttpOutcome::json(200, agent_result_json(&result)));
        }
    }

    // GET /api/v1/agent-runs/{id}
    if let Some(raw_id) = path.strip_prefix("/api/v1/agent-runs/") {
        if verb != "GET" {
            return Err(ErrorKind::MethodNotAllowed);
        }
        let agent_run_id = decode_agent_run_id(raw_id)?;
        let run = context
            .api
            .get_agent_run(&agent_run_id)
            .map_err(ErrorKind::Core)?;
        return Ok(HttpOutcome::json(200, agent_run_json(&run)));
    }

    // GET /api/v1/agent-runs?status=<status>
    if path == "/api/v1/agent-runs" {
        if verb != "GET" {
            return Err(ErrorKind::MethodNotAllowed);
        }
        let limit = query_param(url, "limit")
            .map(|raw| raw.parse::<u32>().map_err(|_| ErrorKind::InvalidBody))
            .transpose()?;
        let raw_status = query_param(url, "status");
        let list = match raw_status.as_deref() {
            Some(raw) => {
                let status = aether_agent::AgentRunStatus::parse(raw)
                    .ok_or(ErrorKind::InvalidBody)?;
                context
                    .api
                    .list_agent_runs_by_status(status, limit)
                    .map_err(ErrorKind::Core)?
            }
            None => {
                return Err(ErrorKind::InvalidBody);
            }
        };
        return Ok(HttpOutcome::json(200, agent_run_list_json(&list)));
    }

    // /api/v1/tasks/{id}/agent-runs  (POST = create, GET = list)
    Err(ErrorKind::NotFound)
}

fn decode_task_id(raw: &str) -> Result<String, ErrorKind> {
    let decoded = percent_decode(raw.trim_matches('/'));
    if decoded.is_empty() || decoded.contains('/') {
        return Err(ErrorKind::NotFound);
    }
    Ok(decoded)
}

/// P1-2C: decode an AgentRun id from a path segment.
/// P1-2D-B: parse the submit body.
///
/// Only `expected_revision` is accepted. A client cannot name a target status,
/// a timestamp or a provenance value: those are Core decisions.
fn parse_submit_body(body: &[u8]) -> Result<u64, ErrorKind> {
    if body.is_empty() {
        return Err(ErrorKind::InvalidBody);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| ErrorKind::InvalidJson)?;
    let map = value.as_object().ok_or(ErrorKind::InvalidBody)?;
    let revision = map
        .get("expected_revision")
        .and_then(Value::as_u64)
        .ok_or(ErrorKind::MissingField)?;
    // Reject anything the caller is not entitled to decide.
    for forbidden in ["target_status", "status", "now_ms", "provenance_json"] {
        if map.contains_key(forbidden) {
            return Err(ErrorKind::InvalidBody);
        }
    }
    Ok(revision)
}

/// P1-2E-B2-4B: a parsed human recovery request.
struct RecoveryRequest {
    decision: aether_core::host_api::RecoveryDecisionView,
    expected_revision: u64,
    reason: String,
    evidence_json: Option<String>,
}

/// P1-2E-B2-4B: parse the recovery request body.
///
/// Only these four fields are accepted. `operator` is rejected outright rather
/// than ignored: a caller that sends one believes it is deciding who acted, and
/// silently dropping it would let that belief survive.
fn parse_recovery_body(body: &[u8]) -> Result<RecoveryRequest, ErrorKind> {
    use aether_core::host_api::{RecoveryDecisionView, MAX_RECOVERY_EVIDENCE_BYTES};

    if body.is_empty() {
        return Err(ErrorKind::InvalidBody);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| ErrorKind::InvalidJson)?;
    let map = value.as_object().ok_or(ErrorKind::InvalidBody)?;

    // The operator is the server's to decide. Refuse the field by name.
    if map.contains_key("operator") {
        return Err(ErrorKind::InvalidBody);
    }

    let decision_raw = required_str(map, "decision")?;
    let decision = RecoveryDecisionView::parse(&decision_raw).ok_or(ErrorKind::Unprocessable)?;

    let expected_revision = map
        .get("expected_revision")
        .and_then(Value::as_u64)
        .ok_or(ErrorKind::MissingField)?;

    let reason = required_str(map, "reason")?;
    if reason.trim().is_empty() {
        return Err(ErrorKind::InvalidBody);
    }

    let evidence_json = match map.get("evidence_json") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            if raw.len() > MAX_RECOVERY_EVIDENCE_BYTES {
                return Err(ErrorKind::PayloadTooLarge);
            }
            // The evidence must be a JSON object document.
            let parsed: Value =
                serde_json::from_str(raw).map_err(|_| ErrorKind::InvalidBody)?;
            if !parsed.is_object() {
                return Err(ErrorKind::InvalidBody);
            }
            Some(raw.clone())
        }
        Some(_) => return Err(ErrorKind::InvalidBody),
    };

    Ok(RecoveryRequest {
        decision,
        expected_revision,
        reason,
        evidence_json,
    })
}
fn decode_agent_run_id(raw: &str) -> Result<String, ErrorKind> {
    let decoded = percent_decode(raw.trim_matches('/'));
    if decoded.is_empty() || decoded.contains('/') {
        return Err(ErrorKind::NotFound);
    }
    Ok(decoded)
}

/// P1-2C: parse the AgentRun creation body.
fn parse_agent_run_create_body(
    body: &[u8],
    task_id: &str,
) -> Result<aether_core::host_api::AgentRunCreateRequest, ErrorKind> {
    if body.is_empty() {
        return Err(ErrorKind::InvalidBody);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| ErrorKind::InvalidJson)?;
    let map = value.as_object().ok_or(ErrorKind::InvalidBody)?;
    let agent_run_id = required_str(map, "agent_run_id")?;
    // The path is the authority for the Task: a body task_id may only agree with
    // it, never override it.
    if let Some(raw) = map.get("task_id").and_then(Value::as_str) {
        if raw != task_id {
            return Err(ErrorKind::InvalidBody);
        }
    }
    let metadata_json = match map.get("metadata_json").and_then(Value::as_str) {
        Some(raw) => raw.to_owned(),
        None => "{}".to_owned(),
    };
    Ok(aether_core::host_api::AgentRunCreateRequest {
        agent_run_id,
        task_id: task_id.to_owned(),
        metadata_json,
    })
}

/// P1-2C: one AgentRun as JSON.
///
/// Deliberately carries the run status only: the Task business status is a
/// different fact and is read from the Task endpoint.
fn agent_run_json(run: &aether_core::host_api::AgentRunView) -> Value {
    json!({
        "agent_run_id": run.agent_run_id,
        "task_id": run.task_id,
        "status": run.status.as_str(),
        "revision": run.revision,
        "cancel_requested": run.cancel_requested,
        "created_at_ms": run.created_at_ms,
        "updated_at_ms": run.updated_at_ms,
        "started_at_ms": run.started_at_ms,
        "finished_at_ms": run.finished_at_ms,
        "failure_code": run.failure_code,
        "metadata_json": run.metadata_json,
        // P1-2E-B2-6: the recovery projection. `recovery_state` is the marker
        // that tells a reader "this run is waiting for a person"; `attempt_id`
        // names the attempt the run currently holds. Both are always present
        // (null when unset) so a client never has to guess between absent and
        // empty.
        "recovery_state": run.recovery_state,
        "attempt_id": run.attempt_id,
    })
}

/// P1-3A-3-B2: one delivered AgentResult as JSON.
///
/// The content and its digest travel together so a client can recompute the
/// digest instead of trusting the server. `model_id` is `null` for deterministic
/// deliveries; the field is always present so a client never has to guess
/// between absent and empty.
fn agent_result_json(result: &aether_core::host_api::AgentResultView) -> Value {
    json!({
        "result_id": result.result_id,
        "agent_run_id": result.agent_run_id,
        "task_id": result.task_id,
        "attempt_id": result.attempt_id,
        "result_status": result.result_status,
        "content_kind": result.content_kind,
        "content": result.content,
        "digest": result.digest,
        "verification": result.verification,
        "executor_kind": result.executor_kind,
        "model_id": result.model_id,
        // P1-3A-7C: where the content came from, exactly as stored.
        //
        // Emitted as the raw JSON **string** the runtime persisted, matching the
        // convention every other opaque JSON column in this API follows
        // (`metadata_json`, `evidence_json`). The server does not parse, reshape
        // or re-serialise it: whatever the runtime wrote is what a client sees,
        // so a value can never be altered in transit. A client that wants the
        // fields parses it; one that does not is unaffected.
        "provenance_json": result.provenance_json,
        "created_at_ms": result.created_at_ms,
    })
}

/// P1-2C: one AgentRun list as JSON.
fn agent_run_list_json(list: &aether_core::host_api::AgentRunListView) -> Value {
    json!({
        "items": list.items.iter().map(agent_run_json).collect::<Vec<_>>(),
        "truncated": list.truncated,
    })
}

/// P1-2E-B2-7: one AgentRun's recovery decision history as JSON.
///
/// `evidence_json` is passed through verbatim as a STRING, never as parsed JSON
/// and never rendered as markup: its contents are recorded evidence, not
/// verified fact, and a client that needs to show them must decide that for
/// itself. `truncated` tells a client whether the list is complete.
fn recovery_history_json(
    history: &aether_core::host_api::RecoveryHistoryView,
) -> Value {
    json!({
        "agent_run_id": history.agent_run_id,
        "task_id": history.task_id,
        "truncated": history.truncated,
        "decisions": history
            .decisions
            .iter()
            .map(|decision| {
                json!({
                    "recovery_id": decision.recovery_id,
                    "attempt_id": decision.attempt_id,
                    "from_status": decision.from_status,
                    "to_status": decision.to_status,
                    "actor": decision.actor,
                    "decision": decision.decision,
                    "reason": decision.reason,
                    "evidence_json": decision.evidence_json,
                    "operator": decision.operator,
                    "from_revision": decision.from_revision,
                    "decided_at_ms": decision.decided_at_ms,
                })
            })
            .collect::<Vec<_>>(),
    })
}

fn preflight(path: &str) -> HttpOutcome {
    let known = path == "/api/v1/bootstrap"
        || path == "/api/v1/health"
        || path == "/api/v1/tasks"
        || (path.starts_with("/api/v1/tasks/")
            && (path.ends_with("/start")
                || path.ends_with("/cancel")
                || path.ends_with("/events")
                || !path.trim_end_matches('/').split('/').nth(3).is_none()))
        // P1-3A-7B-R2: the AgentRun surface, including the new cancel route.
        // Listed explicitly rather than by prefix so an unannounced sub-path
        // still fails the preflight closed.
        || (path.starts_with("/api/v1/agent-runs/")
            && (path.ends_with("/submit")
                || path.ends_with("/cancel")
                || path.ends_with("/result")
                || path.ends_with("/recovery")
                || path.ends_with("/recovery-history")
                || path.ends_with("/attach")
                || path.trim_end_matches('/').split('/').nth(4).is_none()))
        // P1-5: the conversation and artifact surfaces. Listed as explicit
        // sub-paths for the same reason as the AgentRun block: an unannounced
        // path must still fail the preflight closed.
        || path == "/api/v1/conversations"
        // `/api/v1/conversations/<id>` splits into 5 parts where the 5th is the
        // id; `/api/v1/conversations/<id>/messages` has 6 with the 7th empty.
        || (path.starts_with("/api/v1/conversations/")
            && (path.ends_with("/messages")
                || path.ends_with("/deliver")
                || path.ends_with("/artifacts")
                || path.trim_end_matches('/').split('/').count() == 5))
        || (path.starts_with("/api/v1/artifacts/")
            && (path.ends_with("/download")
                || path.trim_end_matches('/').split('/').count() == 5));
    if !known {
        return error_response(&ErrorKind::NotFound);
    }
    HttpOutcome {
        status: 204,
        headers: vec![
            Header::from_bytes("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
                .expect("static header"),
            Header::from_bytes(
                "Access-Control-Allow-Headers",
                // AETHER-LOCAL-IDENTITY-2B: `X-Aether-Session` is a custom header,
                // so the browser preflights it and drops it from the actual
                // request unless this list names it. That is why every business
                // request arrived at the Host with no session header at all.
                "Authorization, Content-Type, X-Aether-Session",
            )
            .expect("static header"),
            Header::from_bytes("Access-Control-Max-Age", "600").expect("static header"),
        ],
        body: Vec::new(),
    }
}
