//! CP2-B2 HTTP routing.
//!
//! Every business handler calls exactly one [`CoreTaskApi`] method. There is no
//! task state here, no second filter engine and no direct persistence access.

use serde_json::{json, Map, Value};
use tiny_http::{Header, Method};

use aether_core::host_api::{
    CommandOutcome, CoreApiError, TaskCommandErrorView, TaskCreateRequest, TaskEventDetail,
    TaskListQuery, TaskListView, TaskStatusView, TaskTransitionRequest, TaskView,
};

use super::security::ALLOWED_ORIGIN;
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
        CoreApiError::TaskNotFound { .. } => 404,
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

fn task_json(task: &TaskView) -> Value {
    json!({
        "task_id": task.task_id,
        "run_id": task.run_id,
        "agent_id": task.agent_id,
        "title": task.title,
        "status": task.status.map(|status| status.as_wire()),
        "status_wire": task.status_wire,
        "created_at_ms": task.created_at_ms,
        "updated_at_ms": task.updated_at_ms,
        "revision": task.revision,
    })
}

fn list_json(page: &TaskListView) -> Value {
    json!({
        "system_revision": page.system_revision,
        "items": page.items.iter().map(task_json).collect::<Vec<_>>(),
        "has_more": page.has_more,
        "next_cursor": page.next_cursor,
        "total": page.total,
    })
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

fn command_outcome_response(outcome: CommandOutcome, created: bool) -> HttpOutcome {
    match outcome {
        CommandOutcome::Committed { task, replayed } => HttpOutcome::json(
            if created { 201 } else { 200 },
            json!({
                "outcome": "committed",
                "final_result_known": true,
                "replayed": replayed,
                "task": task_json(&task),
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
    }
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
pub fn dispatch(
    context: &HttpContext,
    method: &Method,
    path: &str,
    url: &str,
    body: &[u8],
) -> Result<HttpOutcome, ErrorKind> {
    if method == &Method::Options {
        return Ok(preflight(path));
    }

    let verb = method.as_str();

    if verb == "GET" && path == "/api/v1/health" {
        return Ok(health_response());
    }

    if verb == "POST" && path == "/api/v1/bootstrap" {
        let Ok(mut limiter) = context.bootstrap.lock() else {
            return Err(ErrorKind::Internal);
        };
        if !limiter.allow(std::time::Instant::now()) {
            return Err(ErrorKind::RateLimited);
        }
        let token = context.token.reveal_to_bootstrap().to_owned();
        return Ok(bootstrap_response(token));
    }

    if verb == "POST" && path == "/api/v1/tasks" {
        let request = parse_create_body(body)?;
        let outcome = context.api.create_task(request).map_err(ErrorKind::Core)?;
        return Ok(command_outcome_response(outcome, true));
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
        return Ok(HttpOutcome::json(200, list_json(&page)));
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
                return Ok(command_outcome_response(outcome, false));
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
        return Ok(HttpOutcome::json(200, task_json(&task)));
    }

    Err(ErrorKind::NotFound)
}

fn decode_task_id(raw: &str) -> Result<String, ErrorKind> {
    let decoded = percent_decode(raw.trim_matches('/'));
    if decoded.is_empty() || decoded.contains('/') {
        return Err(ErrorKind::NotFound);
    }
    Ok(decoded)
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
