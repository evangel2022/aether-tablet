//! P1-2C: AgentRun HTTP API integration tests.
//!
//! Every test starts a real `PersistentCore`, a real `CoreRuntime` (with the
//! production execution worker) and a real loopback HTTP listener, then drives
//! it over TCP. No handler is called directly, and no test touches the Store.

#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_core::persistent_core::{start_application_runtime, PersistentCore};
use aether_host::http_host::{start_http_host_with_identity, RunningHttpHost};
use aether_platform_windows::WindowsPlatform;

const ORIGIN: &str = "http://127.0.0.1:4173";

/* -------------------------------------------------------------------------- */
/*  Harness                                                                   */
/* -------------------------------------------------------------------------- */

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
        let path = std::env::temp_dir().join(format!("aether-p12c-{label}-{nanos}.sqlite"));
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
        SocketAddr::from((
            [127, 0, 0, 1],
            self.host.as_ref().expect("host running").port(),
        ))
    }

    fn authority(&self) -> String {
        format!("127.0.0.1:{}", self.host.as_ref().expect("host").port())
    }

    /// One raw HTTP/1.1 exchange. Returns (status, body).
    fn request(
        &self,
        method: &str,
        path: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\nAuthorization: Bearer {}\r\n\
             X-Aether-Session: {}\r\n",
            self.authority(),
            self.token,
            self.session
        );
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).expect("write");
        let text = read_response(&mut stream);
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
        let text = read_response(&mut stream);
        let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
        let value: serde_json::Value = serde_json::from_str(body).expect("bootstrap json");
        value["session_token"]
            .as_str()
            .expect("session token")
            .to_owned()
    }

    /// Create a Task through the real HTTP API and return its id.
    fn create_task(&self, task_id: &str) -> u16 {
        let body = format!(
            r#"{{"request_id":"req-{task_id}","idempotency_key":"k-{task_id}","task_id":"{task_id}","run_id":"run-1","agent_id":"agent-1","title":"{task_id}"}}"#
        );
        self.request("POST", "/api/v1/tasks", &body, &[]).0
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.host = None;
        let _ = std::fs::remove_file(&self.db);
    }
}

/// Read one HTTP/1.1 response without waiting for the server to close.
///
/// `Host: Connection: close` is requested, but a keep-alive server may still hold
/// the socket, so the body length is honoured explicitly.
fn read_response(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(text) = complete_response(&buffer) {
                    return text;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buffer).to_string()
}

/// Return the decoded response once the full body has arrived.
fn complete_response(buffer: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(buffer).to_string();
    let Some(split) = text.find("\r\n\r\n") else {
        return None;
    };
    let head = &text[..split];
    let body = &text[split + 4..];
    let length = head
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            lower
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    if body.len() >= length {
        Some(text)
    } else {
        None
    }
}
fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or(serde_json::Value::Null)
}

/* -------------------------------------------------------------------------- */
/*  Route tests                                                               */
/* -------------------------------------------------------------------------- */

#[test]
fn create_and_read_agent_run() {
    let harness = Harness::start("create-read");
    assert_eq!(harness.create_task("task-1"), 201);

    let body = r#"{"agent_run_id":"run-1"}"#;
    let (status, response) =
        harness.request("POST", "/api/v1/tasks/task-1/agent-runs", body, &[]);
    assert_eq!(status, 201, "create must succeed: {response}");
    let created = json(&response);
    assert_eq!(created["agent_run_id"], "run-1");
    assert_eq!(created["task_id"], "task-1");
    assert_eq!(created["status"], "created");
    assert_eq!(created["revision"], 1);
    assert_eq!(created["cancel_requested"], false);

    let (status, response) = harness.request("GET", "/api/v1/agent-runs/run-1", "", &[]);
    assert_eq!(status, 200, "read must succeed: {response}");
    let read = json(&response);
    assert_eq!(read["agent_run_id"], "run-1");
    assert_eq!(read["status"], "created");
}

#[test]
fn list_agent_runs_for_task() {
    let harness = Harness::start("list");
    assert_eq!(harness.create_task("task-1"), 201);
    assert_eq!(
        harness
            .request(
                "POST",
                "/api/v1/tasks/task-1/agent-runs",
                r#"{"agent_run_id":"run-1"}"#,
                &[]
            )
            .0,
        201
    );

    let (status, response) = harness.request("GET", "/api/v1/tasks/task-1/agent-runs", "", &[]);
    assert_eq!(status, 200, "list must succeed: {response}");
    let list = json(&response);
    let items = list["items"].as_array().expect("items array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["agent_run_id"], "run-1");
}

#[test]
fn missing_agent_run_is_404() {
    let harness = Harness::start("missing-run");
    let (status, _) = harness.request("GET", "/api/v1/agent-runs/run-missing", "", &[]);
    assert_eq!(status, 404);
}

#[test]
fn agent_run_for_missing_task_is_404() {
    let harness = Harness::start("missing-task");
    let (status, _) = harness.request(
        "POST",
        "/api/v1/tasks/task-missing/agent-runs",
        r#"{"agent_run_id":"run-1"}"#,
        &[],
    );
    assert_eq!(status, 404);
}

#[test]
fn invalid_limit_is_rejected() {
    let harness = Harness::start("bad-limit");
    assert_eq!(harness.create_task("task-1"), 201);
    let (status, _) = harness.request(
        "GET",
        "/api/v1/tasks/task-1/agent-runs?limit=0",
        "",
        &[],
    );
    assert_eq!(status, 400, "limit=0 must be rejected");
    let (status, _) = harness.request(
        "GET",
        "/api/v1/tasks/task-1/agent-runs?limit=99999",
        "",
        &[],
    );
    assert_eq!(status, 400, "an oversized limit must be rejected");
}

#[test]
fn missing_agent_run_id_is_rejected() {
    let harness = Harness::start("bad-body");
    assert_eq!(harness.create_task("task-1"), 201);
    let (status, _) = harness.request("POST", "/api/v1/tasks/task-1/agent-runs", "{}", &[]);
    assert_eq!(status, 400, "a body without agent_run_id must be rejected");
}

#[test]
fn mismatched_body_task_id_is_rejected() {
    let harness = Harness::start("bad-task-id");
    assert_eq!(harness.create_task("task-1"), 201);
    let body = r#"{"agent_run_id":"run-1","task_id":"task-other"}"#;
    let (status, _) = harness.request("POST", "/api/v1/tasks/task-1/agent-runs", body, &[]);
    assert_eq!(
        status, 400,
        "the path Task is authoritative; a conflicting body task_id must be refused"
    );
}

/* -------------------------------------------------------------------------- */
/*  Security tests                                                            */
/* -------------------------------------------------------------------------- */

#[test]
fn unauthenticated_request_is_rejected() {
    let harness = Harness::start("no-auth");
    assert_eq!(harness.create_task("task-1"), 201);
    let mut stream = TcpStream::connect(harness.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let request = format!(
        "GET /api/v1/agent-runs/run-1 HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\n\r\n",
        harness.authority()
    );
    stream.write_all(request.as_bytes()).expect("write");
    let text = read_response(&mut stream);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    assert_eq!(status, 401, "AgentRun routes must require the bearer token");
}

#[test]
fn wrong_origin_is_rejected() {
    let harness = Harness::start("bad-origin");
    assert_eq!(harness.create_task("task-1"), 201);
    let mut stream = TcpStream::connect(harness.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let request = format!(
        "GET /api/v1/agent-runs/run-1 HTTP/1.1\r\nHost: {}\r\nOrigin: http://evil.example\r\n\
         Sec-Fetch-Site: same-origin\r\nAuthorization: Bearer {}\r\n\r\n",
        harness.authority(),
        harness.token
    );
    stream.write_all(request.as_bytes()).expect("write");
    let text = read_response(&mut stream);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    assert_eq!(status, 403, "an unmatched Origin must be refused");
}

#[test]
fn agent_run_routes_reject_wrong_method() {
    let harness = Harness::start("method");
    assert_eq!(harness.create_task("task-1"), 201);
    // DELETE on the detail route is not part of the API.
    let (status, _) = harness.request("DELETE", "/api/v1/agent-runs/run-1", "", &[]);
    assert_eq!(status, 405);
}

/* -------------------------------------------------------------------------- */
/*  Lifecycle integration                                                     */
/* -------------------------------------------------------------------------- */

#[test]
fn created_agent_run_stays_created_and_does_not_execute() {
    // Creation alone must never execute anything: the scheduler only picks
    // `ready` runs, and the HTTP layer has no power to advance the lifecycle.
    let harness = Harness::start("no-exec");
    assert_eq!(harness.create_task("task-1"), 201);
    let (status, _) = harness.request(
        "POST",
        "/api/v1/tasks/task-1/agent-runs",
        r#"{"agent_run_id":"run-1"}"#,
        &[],
    );
    assert_eq!(status, 201);

    // Poll for a while: the run must stay `created`.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let (status, response) = harness.request("GET", "/api/v1/agent-runs/run-1", "", &[]);
        assert_eq!(status, 200);
        assert_eq!(
            json(&response)["status"],
            "created",
            "a created run must not execute without an explicit transition"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn continuous_queries_do_not_block_creation() {
    let harness = Harness::start("query-traffic");
    assert_eq!(harness.create_task("task-1"), 201);
    for index in 0..5 {
        let body = format!(r#"{{"agent_run_id":"run-{index}"}}"#);
        // Each Task keeps one active run, so use a fresh Task per run.
        let task_id = format!("task-{index}");
        assert_eq!(harness.create_task(&task_id), 201);
        let (status, _) = harness.request(
            "POST",
            &format!("/api/v1/tasks/{task_id}/agent-runs"),
            &body,
            &[],
        );
        assert_eq!(status, 201, "creation {index} must succeed under query traffic");
        // Interleave reads, which is what a polling UI does.
        let _ = harness.request("GET", &format!("/api/v1/agent-runs/run-{index}"), "", &[]);
    }
}

#[test]
fn task_status_and_agent_run_status_are_separate_facts() {
    let harness = Harness::start("two-facts");
    assert_eq!(harness.create_task("task-1"), 201);
    let (status, _) = harness.request(
        "POST",
        "/api/v1/tasks/task-1/agent-runs",
        r#"{"agent_run_id":"run-1"}"#,
        &[],
    );
    assert_eq!(status, 201);

    let (status, run_body) = harness.request("GET", "/api/v1/agent-runs/run-1", "", &[]);
    assert_eq!(status, 200);
    let run = json(&run_body);

    let (status, task_body) = harness.request("GET", "/api/v1/tasks/task-1", "", &[]);
    assert_eq!(status, 200);
    let task = json(&task_body);

    // The run carries its own status and never a Task status.
    assert_eq!(run["status"], "created");
    assert!(run.get("task_status").is_none(), "the run view has one status only");
    // The Task status is whatever the Task machine says; the AgentRun did not move it.
    assert_ne!(task["status"], "created");
}
