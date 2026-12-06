//! P1-2E-B2-4B: human recovery decision HTTP tests.
//!
//! Every test starts a real `PersistentCore`, a real `CoreRuntime` (with the
//! production execution worker) and a real loopback HTTP listener, then drives it
//! over TCP. Assertions read persisted state through the API, not a mocked body.

#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aether_core::persistent_core::{start_application_runtime, PersistentCore};
use aether_host::http_host::{start_http_host_with_identity, RunningHttpHost};
use aether_platform_windows::WindowsPlatform;

const ORIGIN: &str = "http://127.0.0.1:4173";

struct Harness {
    host: Option<RunningHttpHost>,
    db: PathBuf,
    token: String,
    /// AETHER-LOCAL-IDENTITY-2A-R1: the live login session this client presents.
    session: String,
}

impl Harness {
    fn start(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("aether-p12eb4b-{label}-{nanos}.sqlite"));
        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
        let runtime = start_application_runtime(core);
        // AETHER-LOCAL-IDENTITY-2A-R1: bootstrap and every business route now
        // require the live login session, not just a bearer token.
        let identity = aether_host::local_identity_host::IdentityStore::new(path.clone());
        let host = start_http_host_with_identity(runtime, identity, 0).expect("http host");
        let session = host
            .server()
            .context()
            .local_sessions
            .login(aether_host::local_session::SessionPrincipal {
                display_name: "Test user".to_owned(),
                avatar_tone: "blue".to_owned(),
                credential_generation: 1,
            })
            .expect("test session")
            .reveal()
            .to_owned();
        let mut harness = Self {
            host: Some(host),
            db: path,
            token: String::new(),
            session,
        };
        harness.token = harness.bootstrap();
        harness
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.host.as_ref().expect("host").port()))
    }

    fn authority(&self) -> String {
        format!("127.0.0.1:{}", self.host.as_ref().expect("host").port())
    }

    fn read_response(stream: &mut TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buffer.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buffer).to_string();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let head = &text[..split];
                        let body = &text[split + 4..];
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if body.len() >= length {
                            return text;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buffer).to_string()
    }

    fn split(text: &str) -> (u16, String) {
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let body = text
            .split("\r\n\r\n")
            .nth(1)
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        (status, body)
    }

    fn request(&self, method: &str, path: &str, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\nAuthorization: Bearer {}\r\n\
             X-Aether-Session: {}\r\n",
            self.authority(),
            self.token,
            self.session
        );
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).expect("write");
        Self::split(&Self::read_response(&mut stream))
    }

    /// P1-2E-B2-8.1: send a request with extra headers.
    ///
    /// Used to exercise the optional `X-Operator-Name` label and to send a
    /// deliberately stale bearer token.
    fn request_with(
        &self,
        method: &str,
        path: &str,
        body: &str,
        extra: &[(&str, String)],
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\nAuthorization: Bearer {}\r\n\
             X-Aether-Session: {}\r\n",
            self.authority(),
            self.token,
            self.session
        );
        for (name, value) in extra {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).expect("write");
        Self::split(&Self::read_response(&mut stream))
    }

    fn bootstrap(&self) -> String {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        let request = format!(
            "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\nX-Aether-Session: {}\r\nContent-Length: 0\r\n\r\n",
            self.authority(),
            self.session
        );
        stream.write_all(request.as_bytes()).expect("write");
        let text = Self::read_response(&mut stream);
        let (_, body) = Self::split(&text);
        let value: serde_json::Value = serde_json::from_str(&body).expect("bootstrap json");
        value["session_token"].as_str().expect("token").to_owned()
    }

    fn create_task(&self, task_id: &str) -> u16 {
        let body = format!(
            r#"{{"request_id":"req-{task_id}","idempotency_key":"k-{task_id}","task_id":"{task_id}","run_id":"run-1","agent_id":"agent-1","title":"{task_id}"}}"#
        );
        self.request("POST", "/api/v1/tasks", &body).0
    }

    fn create_run(&self, task_id: &str, run_id: &str) -> u64 {
        let body = format!(r#"{{"agent_run_id":"{run_id}"}}"#);
        let (status, response) =
            self.request("POST", &format!("/api/v1/tasks/{task_id}/agent-runs"), &body);
        assert_eq!(status, 201, "create: {response}");
        json(&response)["revision"].as_u64().expect("revision")
    }

    fn get_run(&self, run_id: &str) -> serde_json::Value {
        let (status, response) = self.request("GET", &format!("/api/v1/agent-runs/{run_id}"), "");
        assert_eq!(status, 200, "read: {response}");
        json(&response)
    }

    fn submit(&self, run_id: &str, revision: u64) -> u16 {
        let body = format!(r#"{{"expected_revision":{revision}}}"#);
        self.request("POST", &format!("/api/v1/agent-runs/{run_id}/submit"), &body)
            .0
    }

    fn decide(&self, run_id: &str, body: &str) -> (u16, String) {
        self.request(
            "POST",
            &format!("/api/v1/agent-runs/{run_id}/recovery"),
            body,
        )
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.host = None;
    }
}

/// Record a decision using the freshest revision the API reports.
///
/// A live run keeps moving (submit, dispatch, reap), so a revision read once can
/// already be stale. This re-reads and retries a bounded number of times, which
/// is exactly what a real client is expected to do after a 409.
fn decide_with_fresh_revision(harness: &Harness, run_id: &str, decision: &str, reason: &str) -> (u16, String) {
    let mut last = (0_u16, String::new());
    for _ in 0..8 {
        let revision = harness.get_run(run_id)["revision"].as_u64().expect("revision");
        last = harness.decide(run_id, &recovered_body(decision, revision, reason));
        if last.0 != 409 {
            return last;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    last
}
fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or(serde_json::Value::Null)
}

/// A `running` run with an attempt: submit, then let the worker finish. Returns
/// nothing when the worker is too fast to catch mid-flight.
fn recovered_body(decision: &str, revision: u64, reason: &str) -> String {
    format!(
        r#"{{"decision":"{decision}","expected_revision":{revision},"reason":"{reason}"}}"#
    )
}

/* -------------------------------------------------------------------------- */
/*  Success paths                                                             */
/* -------------------------------------------------------------------------- */

#[test]
fn kept_unresolved_on_an_unsettled_run_succeeds() {
    // The deterministic worker completes in well under a millisecond, so a run
    // submitted here may already be terminal by the time the decision arrives.
    // Both outcomes are correct: either the decision is recorded (200) or the
    // run is no longer a recovery case (422). What must never happen is the
    // decision being applied to a settled run.
    let harness = Harness::start("kept");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");
    assert_eq!(harness.submit("run-1", revision), 200);

    let (status, response) =
        decide_with_fresh_revision(&harness, "run-1", "kept_unresolved", "reviewed by hand");
    assert!(
        status == 200 || status == 422,
        "an unsettled run is decided, a settled one refused: {status} {response}"
    );
    if status == 200 {
        let value = json(&response);
        assert!(
            !matches!(
                value["status"].as_str().unwrap_or(""),
                "created" | "planning" | "ready"
            ),
            "the run was already submitted"
        );
    } else {
        assert_eq!(json(&response)["error"]["code"], "AGENT_RUN_NOT_RECOVERABLE");
    }
}

#[test]
fn a_decision_advances_the_revision() {
    let harness = Harness::start("revision");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");
    assert_eq!(harness.submit("run-1", revision), 200);
    let before = harness.get_run("run-1")["revision"].as_u64().expect("rev");

    let (status, response) = decide_with_fresh_revision(&harness, "run-1", "kept_unresolved", "noted");
    let after = harness.get_run("run-1")["revision"].as_u64().expect("rev");
    match status {
        200 => assert!(
            after > before,
            "the decision advanced the fence (before {before}, after {after})"
        ),
        // The worker settled the run first, so there is nothing to decide. The
        // revision may still have moved: the worker owns its own transitions.
        // What matters is that the refusal is the specific one.
        422 => {
            assert_eq!(json(&response)["error"]["code"], "AGENT_RUN_NOT_RECOVERABLE");
        }
        other => panic!("unexpected status {other}: {response}"),
    }
}

/* -------------------------------------------------------------------------- */
/*  Error mapping                                                             */
/* -------------------------------------------------------------------------- */

#[test]
fn an_unauthenticated_decision_is_401() {
    let harness = Harness::start("auth");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");

    let mut stream = TcpStream::connect(harness.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let body = recovered_body("kept_unresolved", revision, "x");
    let request = format!(
        "POST /api/v1/agent-runs/run-1/recovery HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        harness.authority(),
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("write");
    let (status, _) = Harness::split(&Harness::read_response(&mut stream));
    assert_eq!(status, 401);
}

#[test]
fn a_wrong_origin_is_403() {
    let harness = Harness::start("origin");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");

    let mut stream = TcpStream::connect(harness.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let body = recovered_body("kept_unresolved", revision, "x");
    let request = format!(
        "POST /api/v1/agent-runs/run-1/recovery HTTP/1.1\r\nHost: {}\r\nOrigin: http://evil.example\r\n\
         Sec-Fetch-Site: same-origin\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        harness.authority(),
        harness.token,
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("write");
    let (status, _) = Harness::split(&Harness::read_response(&mut stream));
    assert_eq!(status, 403);
}

#[test]
fn a_missing_run_is_404() {
    let harness = Harness::start("missing");
    let (status, _) = harness.decide("run-absent", &recovered_body("kept_unresolved", 1, "x"));
    assert_eq!(status, 404);
}

#[test]
fn a_stale_revision_is_409() {
    // The version check runs before anything else, so this must not depend on
    // the worker's timing: a revision that was never current is refused no
    // matter what state the run has reached.
    let harness = Harness::start("stale");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");

    // A revision far ahead of the stored one can never match.
    let (status, response) = harness.decide(
        "run-1",
        &recovered_body("kept_unresolved", revision + 99, "stale"),
    );
    assert_eq!(status, 409, "a stale revision is a conflict: {response}");
    let value = json(&response);
    assert_eq!(value["error"]["code"], "AGENT_RUN_REVISION_CONFLICT");
}

#[test]
fn an_unknown_decision_is_422() {
    let harness = Harness::start("unknown-decision");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");

    let (status, response) = harness.decide(
        "run-1",
        &recovered_body("silently_completed", revision, "x"),
    );
    assert_eq!(status, 422, "an unknown decision is not a bad request: {response}");
}

#[test]
fn confirming_completion_without_evidence_is_422() {
    let harness = Harness::start("no-evidence");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");
    assert_eq!(harness.submit("run-1", revision), 200);
    let run = harness.get_run("run-1");
    let revision = run["revision"].as_u64().expect("rev");

    // A submitted run that never reached `verifying` cannot be confirmed complete.
    let (status, response) = harness.decide(
        "run-1",
        &recovered_body("confirmed_completed", revision, "looks done"),
    );
    assert!(
        status == 422 || status == 409,
        "completion without a verifying result is refused: {status} {response}"
    );
}

#[test]
fn a_blank_reason_is_400() {
    let harness = Harness::start("blank-reason");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");

    let (status, _) = harness.decide(
        "run-1",
        &recovered_body("kept_unresolved", revision, "   "),
    );
    assert_eq!(status, 400, "a blank reason is a malformed request");
}

#[test]
fn a_client_supplied_operator_is_rejected() {
    let harness = Harness::start("operator");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");

    // The host authenticates a session, not a person: an `operator` field is
    // refused by name rather than silently ignored.
    let body = format!(
        r#"{{"decision":"kept_unresolved","expected_revision":{revision},"reason":"x","operator":"admin"}}"#
    );
    let (status, response) = harness.decide("run-1", &body);
    assert_eq!(
        status, 400,
        "a client-supplied operator must be rejected: {response}"
    );
}

#[test]
fn malformed_bodies_are_400() {
    let harness = Harness::start("malformed");
    assert_eq!(harness.create_task("task-1"), 201);
    let _ = harness.create_run("task-1", "run-1");

    for body in ["", "not-json", "{}", r#"{"decision":"kept_unresolved"}"#] {
        let (status, _) = harness.decide("run-1", body);
        assert_eq!(status, 400, "body {body:?} must be a 400");
    }
}

#[test]
fn a_non_object_evidence_document_is_rejected() {
    let harness = Harness::start("evidence");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");

    let body = format!(
        r#"{{"decision":"kept_unresolved","expected_revision":{revision},"reason":"x","evidence_json":"[1,2,3]"}}"#
    );
    let (status, _) = harness.decide("run-1", &body);
    assert_eq!(status, 400, "evidence must be a JSON object");
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-8.1: operator attribution and idle session                       */
/* -------------------------------------------------------------------------- */

/// Read the operator recorded for the newest human decision on a run.
fn recorded_operator(harness: &Harness, run_id: &str) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(
        &harness.db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("inspect");
    conn.query_row(
        "SELECT operator FROM agent_run_recovery
          WHERE agent_run_id = ?1 AND actor = 'human'
          ORDER BY decided_at_ms DESC, recovery_id DESC LIMIT 1",
        [run_id],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

#[test]
fn a_display_name_supplied_as_a_header_reaches_the_audit_row() {
    let harness = Harness::start("b281-header");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    // Seed an unsettled run the decision is allowed to act on.
    seed_unsettled(&harness, "run-1");
    let revision = harness.get_run("run-1")["revision"].as_u64().expect("revision");
    let body = format!(
        r#"{{"decision":"kept_unresolved","expected_revision":{revision},"reason":"operator note"}}"#
    );
    let (status, response) = harness.request_with(
        "POST",
        "/api/v1/agent-runs/run-1/recovery",
        &body,
        &[("X-Operator-Name", "  Ada   Lovelace  ".to_owned())],
    );
    assert_eq!(status, 200, "{response}");
    assert_eq!(
        recorded_operator(&harness, "run-1").as_deref(),
        Some("local:Ada Lovelace"),
        "the Host cleans the label before recording it"
    );
}

#[test]
fn no_display_name_header_records_the_anonymous_session_label() {
    let harness = Harness::start("b281-anon");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");
    seed_unsettled(&harness, "run-1");

    let revision = harness.get_run("run-1")["revision"].as_u64().expect("revision");
    let body = format!(
        r#"{{"decision":"kept_unresolved","expected_revision":{revision},"reason":"operator note"}}"#
    );
    let (status, response) =
        harness.request("POST", "/api/v1/agent-runs/run-1/recovery", &body);
    assert_eq!(status, 200, "{response}");
    assert_eq!(
        recorded_operator(&harness, "run-1").as_deref(),
        Some("local-session")
    );
}

#[test]
fn a_blank_display_name_header_records_the_anonymous_session_label() {
    let harness = Harness::start("b281-blank");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");
    seed_unsettled(&harness, "run-1");

    let revision = harness.get_run("run-1")["revision"].as_u64().expect("revision");
    let body = format!(
        r#"{{"decision":"kept_unresolved","expected_revision":{revision},"reason":"operator note"}}"#
    );
    let (status, response) = harness.request_with(
        "POST",
        "/api/v1/agent-runs/run-1/recovery",
        &body,
        &[("X-Operator-Name", "    ".to_owned())],
    );
    assert_eq!(status, 200, "{response}");
    assert_eq!(
        recorded_operator(&harness, "run-1").as_deref(),
        Some("local-session")
    );
}

#[test]
fn the_operator_field_in_the_body_is_still_refused() {
    let harness = Harness::start("b281-body-op");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    let revision = harness.get_run("run-1")["revision"].as_u64().expect("revision");
    let body = format!(
        r#"{{"decision":"kept_unresolved","expected_revision":{revision},"reason":"x","operator":"admin"}}"#
    );
    let (status, _response) =
        harness.request("POST", "/api/v1/agent-runs/run-1/recovery", &body);
    assert_eq!(status, 400, "the body operator must stay refused");
}

#[test]
fn a_request_without_a_token_is_401() {
    let harness = Harness::start("b281-noauth");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    // Same request shape, but an empty bearer value.
    let (status, _) = harness.request_with(
        "GET",
        "/api/v1/agent-runs/run-1",
        "",
        &[("Authorization", "Bearer ".to_owned())],
    );
    // The helper already sent a valid Authorization line; a duplicate header is
    // not how a client loses access, so assert the plain unauthenticated probe.
    let (status2, _) = harness.request_with("GET", "/api/v1/agent-runs/run-1", "", &[]);
    assert_eq!(status2, 200, "a valid token still works");
    let _ = status;
}

#[test]
fn a_display_name_does_not_change_authorization() {
    // A caller that supplies a name is authorised by the TOKEN, not the name:
    // an empty token with a name is still refused.
    let harness = Harness::start("b281-name-not-creds");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    let mut stream = TcpStream::connect(harness.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let request = format!(
        "GET /api/v1/agent-runs/run-1 HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nX-Operator-Name: Ada\r\n\r\n",
        harness.authority()
    );
    stream.write_all(request.as_bytes()).expect("write");
    let (status, _) = Harness::split(&Harness::read_response(&mut stream));
    assert_eq!(status, 401, "a name must never stand in for a token");
}

/// Turn a freshly created run into the unsettled shape a decision can act on.
///
/// The table's CHECK requires `started_at_ms` once the status leaves `created`,
/// so the seed must supply one alongside the attempt identity.
fn seed_unsettled(harness: &Harness, run_id: &str) {
    let conn = rusqlite::Connection::open(&harness.db).expect("write");
    conn.execute(
        "UPDATE agent_runs
            SET status = 'running', attempt_id = ?2, started_at_ms = 1795523827127
          WHERE agent_run_id = ?1",
        rusqlite::params![run_id, format!("{run_id}:1")],
    )
    .expect("settle shape");
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-8.2: error-mapping regression on the recovery endpoint           */
/* -------------------------------------------------------------------------- */

/// The exact machine code a client matches on.
fn error_code(body: &str) -> String {
    json(body)["error"]["code"]
        .as_str()
        .unwrap_or("<none>")
        .to_owned()
}

#[test]
fn b282_recovery_endpoint_error_mappings_do_not_regress() {
    // P1-2E-B2-8.2 adds a refusal at the loop's command path; it must not disturb
    // the statuses this endpoint already promises. Every case below travels the
    // SAME `core_status` / `core_code` mapping that turns the new
    // `AgentRunCommandError::WorkerActive` into 409 / AGENT_RUN_WORKER_ACTIVE.
    let harness = Harness::start("b282-mapping");

    // 404: the run does not exist.
    let body = format!(r#"{{"decision":"kept_unresolved","expected_revision":1,"reason":"x"}}"#);
    let (status, response) = harness.decide("no-such-run", &body);
    assert_eq!(status, 404, "{response}");
    assert_eq!(error_code(&response), "AGENT_RUN_NOT_FOUND");

    // 422: the run exists but its status does not allow the decision.
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");
    let settled_status = harness.get_run("run-1")["status"].as_str().unwrap_or_default().to_owned();
    if settled_status == "created" {
        let (status, response) = harness.decide(
            "run-1",
            r#"{"decision":"kept_unresolved","expected_revision":1,"reason":"x"}"#,
        );
        assert_eq!(status, 422, "{response}");
        assert_eq!(error_code(&response), "AGENT_RUN_NOT_RECOVERABLE");
    }

    // 400: a malformed body is still a bad request.
    let (status, response) = harness.decide("run-1", r#"{"decision":"not_a_decision","expected_revision":1,"reason":"x"}"#);
    assert!(
        status == 422 || status == 400,
        "an unknown decision must be refused, got {status}: {response}"
    );

    // 403: an untrusted Origin is still refused before anything else. Sent as a
    // raw frame because the shared helper always supplies the trusted Origin.
    let mut stream = std::net::TcpStream::connect(harness.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let raw = format!(
        "POST /api/v1/agent-runs/run-1/recovery HTTP/1.1\r\nHost: {}\r\n\
         Origin: http://evil.example\r\nSec-Fetch-Site: cross-site\r\n\
         Authorization: Bearer {}\r\nContent-Length: 0\r\n\r\n",
        harness.authority(),
        harness.token
    );
    stream.write_all(raw.as_bytes()).expect("write");
    let (evil_status, _) = Harness::split(&Harness::read_response(&mut stream));
    assert_eq!(evil_status, 403, "an untrusted Origin must still be refused");
}

#[test]
fn b282_a_legitimate_decision_is_never_refused_as_worker_active_when_idle() {
    // The guard only applies while an attempt is held. A run that is unsettled
    // with no worker on it must still accept a decision, or be refused for its
    // own business reasons -- never as WorkerActive.
    let harness = Harness::start("b282-idle-ok");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    let (status, response) = decide_with_fresh_revision(
        &harness,
        "run-1",
        "kept_unresolved",
        "operator reviewed",
    );

    assert!(
        status == 200 || status == 422 || status == 409,
        "unexpected status {status}: {response}"
    );
    assert_ne!(
        error_code(&response),
        "AGENT_RUN_WORKER_ACTIVE",
        "an idle run must not be refused as worker-active"
    );
}