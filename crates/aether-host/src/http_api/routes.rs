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

fn core_status(error: &CoreApiError) -> u16 {
    match error {
        CoreApiError::InvalidRequest(_) => 400,
        CoreApiError::TaskNotFound { .. } | CoreApiError::AgentRunNotFound { .. } => 404,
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
) -> Result<HttpOutcome, ErrorKind> {
    if method == &Method::Options {
        return Ok(preflight(path));
    }

    let verb = method.as_str();

    if verb == "GET" && path == "/api/v1/health" {
        return Ok(health_response());
    }

    if verb == "POST" && path == "/api/v1/bootstrap" {
        // P1-2E-B2-8.1-R1: admission, rotation and idle renewal form ONE
        // critical section, held by the bootstrap limiter's guard.
        //
        // Linearization point: the moment `rotate` installs the new token while
        // this guard is held. Two concurrent bootstraps therefore serialise --
        // each installs its own token, and only the last one verifies
        // afterwards. Note that the ORDER OF RESPONSE ARRIVAL says nothing about
        // the rotation order: a client must not infer which token is live from
        // who answered first. The server state is the authority.
        let Ok(mut limiter) = context.bootstrap.lock() else {
            return Err(ErrorKind::Internal);
        };
        if !limiter.allow(std::time::Instant::now()) {
            return Err(ErrorKind::RateLimited);
        }
        // Rotate BEFORE renewing: on entropy or lock failure this returns an
        // error with the idle window and the token both untouched, so a failed
        // bootstrap can never extend a session or resurrect an old credential.
        let fresh = match context.token.rotate() {
            Ok(token) => token,
            Err(RotationError::NoEntropy | RotationError::Poisoned) => {
                return Err(ErrorKind::Internal)
            }
        };
        context.session.renew(std::time::Instant::now());
        // Only the NEW token is returned. There is no fallback path.
        return Ok(bootstrap_response(fresh.reveal_to_bootstrap().to_owned()));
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
                || !path.trim_end_matches('/').split('/').nth(3).is_none()));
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
                "Authorization, Content-Type",
            )
            .expect("static header"),
            Header::from_bytes("Access-Control-Max-Age", "600").expect("static header"),
        ],
        body: Vec::new(),
    }
}
