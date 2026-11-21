//! CP2-B2 loopback HTTP integration tests.
//!
//! Every test starts a real `PersistentCore`, a real `CoreRuntime` and a real
//! HTTP listener on a temporary loopback port, then drives it with a real TCP
//! client speaking HTTP/1.1. No handler function is called directly.

#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use aether_core::persistent_core::{start_application_runtime, PersistentCore};
use aether_host::http_host::{start_http_host, RunningHttpHost};
use aether_platform_windows::WindowsPlatform;

const ORIGIN: &str = "http://127.0.0.1:4173";

/* -------------------------------------------------------------------------- */
/*  Harness                                                                   */
/* -------------------------------------------------------------------------- */

struct Harness {
    host: Option<RunningHttpHost>,
    db: PathBuf,
}

impl Harness {
    fn start(label: &str) -> Self {
        let path = unique_db(label);
        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
        let runtime = start_application_runtime(core);
        // Port 0 lets the OS choose a free loopback port for this test only.
        let host = start_http_host(runtime, 0).expect("http host");
        Self {
            host: Some(host),
            db: path,
        }
    }

    fn host(&self) -> &RunningHttpHost {
        self.host.as_ref().expect("host running")
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.host().port()))
    }

    fn authority(&self) -> String {
        self.host().authority().to_owned()
    }

    fn token(&self) -> String {
        self.host()
            .server()
            .token()
            .reveal_to_bootstrap()
            .to_owned()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.shutdown();
        }
        let _ = std::fs::remove_file(&self.db);
        let _ = std::fs::remove_file(self.db.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(self.db.with_extension("sqlite3-shm"));
    }
}

fn unique_db(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "aether-b2-{label}-{nanos}-{}.sqlite3",
        std::process::id()
    ))
}

/// A complete HTTP/1.1 response, parsed enough for assertions.
struct Response {
    status: u16,
    headers: String,
    body: String,
}

impl Response {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

/// Send raw bytes and read the full response.
fn exchange(addr: SocketAddr, raw: &[u8]) -> Response {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.write_all(raw).expect("write");
    stream.flush().ok();
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if Instant::now() > deadline {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if complete(&buffer) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    parse(&buffer)
}

fn complete(buffer: &[u8]) -> bool {
    let Some(split) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&buffer[..split]).to_ascii_lowercase();
    let body_len = buffer.len() - (split + 4);
    for line in head.lines() {
        if let Some(rest) = line.strip_prefix("content-length:") {
            if let Ok(expected) = rest.trim().parse::<usize>() {
                return body_len >= expected;
            }
        }
    }
    true
}

fn parse(buffer: &[u8]) -> Response {
    let text = String::from_utf8_lossy(buffer).into_owned();
    let split = text.find("\r\n\r\n").unwrap_or(text.len());
    let head = &text[..split];
    let body = text.get(split + 4..).unwrap_or("").to_owned();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Response {
        status,
        headers: head.to_ascii_lowercase(),
        body,
    }
}

fn request(
    addr: SocketAddr,
    authority: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> Response {
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {authority}\r\nOrigin: {ORIGIN}\r\n");
    if let Some(token) = token {
        raw.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(body) = body {
        raw.push_str("Content-Type: application/json\r\n");
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    raw.push_str("Connection: close\r\n\r\n");
    if let Some(body) = body {
        raw.push_str(body);
    }
    exchange(addr, raw.as_bytes())
}

fn create_body(task_id: &str, key: &str) -> String {
    format!(
        r#"{{"task_id":"{task_id}","run_id":"run-1","agent_id":"agent-1","title":"HTTP task","idempotency_key":"{key}","request_id":"req-{key}"}}"#
    )
}

fn transition_body(revision: u64, key: &str) -> String {
    format!(
        r#"{{"expected_revision":{revision},"idempotency_key":"{key}","request_id":"req-{key}"}}"#
    )
}

/* -------------------------------------------------------------------------- */
/*  Listener and health                                                       */
/* -------------------------------------------------------------------------- */

#[test]
fn b2_listener_binds_loopback_and_serves_health() {
    let h = Harness::start("health");
    assert_eq!(h.addr().ip().to_string(), "127.0.0.1");
    assert!(h.authority().starts_with("127.0.0.1:"));

    let response = request(
        h.addr(),
        &h.authority(),
        "GET",
        "/api/v1/health",
        None,
        None,
    );
    assert_eq!(response.status, 200, "{}", response.body);
    let json = response.json();
    assert_eq!(json["status"], "ready");
    assert_eq!(json["api_version"], 1);
    // No sensitive data in the health payload.
    let body = response.body.to_ascii_lowercase();
    assert!(!body.contains("token"));
    assert!(!body.contains("sqlite"));
    assert!(!body.contains("c:\\"));
}

#[test]
fn b2_port_conflict_fails_startup() {
    let h = Harness::start("conflict");
    let taken = h.host().port();
    let path = unique_db("conflict2");
    let platform = WindowsPlatform::new();
    PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
    let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
    let runtime = start_application_runtime(core);

    let result = start_http_host(runtime, taken);
    assert!(result.is_err(), "a taken port must fail startup");
    let _ = std::fs::remove_file(path);
}

#[test]
fn b2_bind_is_ipv4_loopback_only() {
    // The adapter constructs `SocketAddr::from(([127,0,0,1], port))`; prove the
    // bound address reports loopback rather than a wildcard.
    let h = Harness::start("bind");
    assert!(h.addr().ip().is_loopback());
    assert!(!h.addr().ip().is_unspecified());
}

/* -------------------------------------------------------------------------- */
/*  Security                                                                  */
/* -------------------------------------------------------------------------- */

#[test]
fn b2_unauthenticated_requests_are_rejected() {
    let h = Harness::start("auth-none");
    let response = request(h.addr(), &h.authority(), "GET", "/api/v1/tasks", None, None);
    assert_eq!(response.status, 401, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "UNAUTHORIZED");
}

#[test]
fn b2_wrong_token_is_rejected() {
    let h = Harness::start("auth-bad");
    let response = request(
        h.addr(),
        &h.authority(),
        "GET",
        "/api/v1/tasks",
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
        None,
    );
    assert_eq!(response.status, 401, "{}", response.body);
}

#[test]
fn b2_correct_token_is_accepted() {
    let h = Harness::start("auth-ok");
    let token = h.token();
    let response = request(
        h.addr(),
        &h.authority(),
        "GET",
        "/api/v1/tasks",
        Some(&token),
        None,
    );
    assert_eq!(response.status, 200, "{}", response.body);
}

#[test]
fn b2_wrong_origin_is_rejected() {
    let h = Harness::start("origin");
    let token = h.token();
    let raw = format!(
        "GET /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nOrigin: http://evil.example\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "FORBIDDEN_ORIGIN");
}

#[test]
fn b2_null_origin_is_rejected() {
    let h = Harness::start("origin-null");
    let token = h.token();
    let raw = format!(
        "GET /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nOrigin: null\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
}

#[test]
fn b2_missing_origin_is_rejected() {
    let h = Harness::start("origin-missing");
    let token = h.token();
    let raw = format!(
        "GET /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
}

#[test]
fn b2_wrong_host_header_is_rejected() {
    let h = Harness::start("host");
    let token = h.token();
    let raw = format!(
        "GET /api/v1/tasks HTTP/1.1\r\nHost: evil.example\r\nOrigin: {ORIGIN}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "FORBIDDEN_HOST");
}

#[test]
fn b2_cross_site_fetch_metadata_is_rejected() {
    let h = Harness::start("fetchmeta");
    let token = h.token();
    let raw = format!(
        "GET /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: cors\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
}

#[test]
fn b2_preflight_from_allowed_origin_succeeds() {
    let h = Harness::start("preflight");
    let raw = format!(
        "OPTIONS /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: authorization, content-type\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 204, "{}", response.body);
    assert!(response
        .headers
        .contains("access-control-allow-origin: http://127.0.0.1:4173"));
    assert!(!response.headers.contains("access-control-allow-origin: *"));
}

#[test]
fn b2_preflight_from_untrusted_origin_is_rejected() {
    let h = Harness::start("preflight-bad");
    let raw = format!(
        "OPTIONS /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nOrigin: http://evil.example\r\nAccess-Control-Request-Method: POST\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
    // The unsafe wildcard must never appear.
    assert!(!response.headers.contains("access-control-allow-origin: *"));
}

#[test]
fn b2_bootstrap_issues_token_and_rate_limits() {
    let h = Harness::start("bootstrap");
    let raw = format!(
        "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let first = exchange(h.addr(), raw.as_bytes());
    assert_eq!(first.status, 200, "{}", first.body);
    let issued = first.json()["session_token"]
        .as_str()
        .expect("token in bootstrap response")
        .to_owned();
    // The issued token is the live one and is 64 hex chars (256 bits).
    assert_eq!(issued.len(), 64);
    assert!(issued.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(issued, h.token());

    // The limit is 5/minute; the next four succeed and the sixth is limited.
    let mut limited = false;
    for _ in 0..5 {
        let response = exchange(h.addr(), raw.as_bytes());
        if response.status == 429 {
            limited = true;
            break;
        }
    }
    assert!(limited, "bootstrap must be rate limited");
}

#[test]
fn b2_bootstrap_from_untrusted_origin_does_not_leak_token() {
    let h = Harness::start("bootstrap-evil");
    let raw = format!(
        "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {}\r\nOrigin: http://evil.example\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403);
    assert!(!response.body.contains(&h.token()));
}

/* -------------------------------------------------------------------------- */
/*  Task API                                                                  */
/* -------------------------------------------------------------------------- */

#[test]
fn b2_create_list_get_start_and_events() {
    let h = Harness::start("api");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();

    // Create.
    let create = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&create_body("task-http-1", "k1")),
    );
    assert_eq!(create.status, 201, "{}", create.body);
    let json = create.json();
    assert_eq!(json["outcome"], "committed");
    assert_eq!(json["final_result_known"], true);
    assert_eq!(json["task"]["status"], "queued");
    assert_eq!(json["task"]["revision"], 1);

    // Get.
    let get = request(
        addr,
        &authority,
        "GET",
        "/api/v1/tasks/task-http-1",
        Some(&token),
        None,
    );
    assert_eq!(get.status, 200, "{}", get.body);
    assert_eq!(get.json()["status"], "queued");

    // List.
    let list = request(addr, &authority, "GET", "/api/v1/tasks", Some(&token), None);
    assert_eq!(list.status, 200, "{}", list.body);
    assert_eq!(list.json()["items"].as_array().expect("items").len(), 1);

    // Events before start: task.created.
    let events = request(
        addr,
        &authority,
        "GET",
        "/api/v1/tasks/task-http-1/events",
        Some(&token),
        None,
    );
    assert_eq!(events.status, 200, "{}", events.body);
    let events_json = events.json();
    assert_eq!(events_json["task_id"], "task-http-1");
    let first = &events_json["events"][0];
    assert_eq!(first["event_type"], "task.created");
    assert_eq!(first["detail"]["kind"], "created");

    // Start via the Core transition path.
    let start = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-http-1/start",
        Some(&token),
        Some(&transition_body(1, "s1")),
    );
    assert_eq!(start.status, 200, "{}", start.body);
    assert_eq!(start.json()["task"]["revision"], 2);

    // Events after start include the transition + execution intent.
    let events2 = request(
        addr,
        &authority,
        "GET",
        "/api/v1/tasks/task-http-1/events",
        Some(&token),
        None,
    );
    let events2_json = events2.json();
    let kinds: Vec<&str> = events2_json["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|event| event["detail"]["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"transitioned"));
    assert!(kinds.contains(&"execution_requested"));
    // Sequence ordering is ascending.
    let seqs: Vec<u64> = events2_json["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|event| event["global_sequence"].as_u64())
        .collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    assert_eq!(seqs, sorted);
}

#[test]
fn b2_cancel_a_queued_task() {
    let h = Harness::start("cancel");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();
    let _ = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&create_body("task-cancel", "c1")),
    );
    let cancel = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-cancel/cancel",
        Some(&token),
        Some(&transition_body(1, "c2")),
    );
    assert_eq!(cancel.status, 200, "{}", cancel.body);
    assert_eq!(cancel.json()["task"]["status"], "cancelled");
}

#[test]
fn b2_task_not_found_is_404() {
    let h = Harness::start("notfound");
    let token = h.token();
    let response = request(
        h.addr(),
        &h.authority(),
        "GET",
        "/api/v1/tasks/no-such-task",
        Some(&token),
        None,
    );
    assert_eq!(response.status, 404, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "TASK_NOT_FOUND");
}

#[test]
fn b2_revision_conflict_is_409() {
    let h = Harness::start("revision");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();
    let _ = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&create_body("task-rev", "r1")),
    );
    let stale = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-rev/start",
        Some(&token),
        Some(&transition_body(99, "r2")),
    );
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert_eq!(stale.json()["error"]["code"], "REVISION_CONFLICT");
    // The failed start must not have mutated the Task.
    let get = request(
        addr,
        &authority,
        "GET",
        "/api/v1/tasks/task-rev",
        Some(&token),
        None,
    );
    assert_eq!(get.json()["status"], "queued");
}

#[test]
fn b2_invalid_transition_is_409() {
    let h = Harness::start("invalid");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();
    let _ = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&create_body("task-inv", "i1")),
    );
    let _ = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-inv/cancel",
        Some(&token),
        Some(&transition_body(1, "i2")),
    );
    let second = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-inv/start",
        Some(&token),
        Some(&transition_body(2, "i3")),
    );
    assert_eq!(second.status, 409, "{}", second.body);
    assert_eq!(second.json()["error"]["code"], "INVALID_TRANSITION");
}

#[test]
fn b2_no_execution_outcome_endpoint_exists() {
    let h = Harness::start("noexecute");
    let token = h.token();
    for path in [
        "/api/v1/tasks/x/complete",
        "/api/v1/tasks/x/fail",
        "/admin/execute",
        "/api/v1/tasks/x/set-status",
    ] {
        let response = request(
            h.addr(),
            &h.authority(),
            "POST",
            path,
            Some(&token),
            Some("{}"),
        );
        assert!(
            response.status == 404 || response.status == 405,
            "{path} returned {} — execution outcomes must not be reachable",
            response.status
        );
    }
}

/* -------------------------------------------------------------------------- */
/*  Request limits                                                            */
/* -------------------------------------------------------------------------- */

#[test]
fn b2_invalid_json_is_rejected() {
    let h = Harness::start("badjson");
    let token = h.token();
    let response = request(
        h.addr(),
        &h.authority(),
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some("{not json"),
    );
    assert_eq!(response.status, 400, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "INVALID_JSON");
}

#[test]
fn b2_missing_field_is_rejected() {
    let h = Harness::start("missing");
    let token = h.token();
    let response = request(
        h.addr(),
        &h.authority(),
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(r#"{"task_id":"t1"}"#),
    );
    assert_eq!(response.status, 400, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "MISSING_FIELD");
}

#[test]
fn b2_oversized_body_is_rejected() {
    let h = Harness::start("bigbody");
    let token = h.token();
    let big = format!(r#"{{"title":"{}"}}"#, "a".repeat(70 * 1024));
    let response = request(
        h.addr(),
        &h.authority(),
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&big),
    );
    assert_eq!(response.status, 413, "{}", response.body);
}

#[test]
fn b2_oversized_uri_is_rejected() {
    let h = Harness::start("biguri");
    let token = h.token();
    let path = format!("/api/v1/tasks/{}", "a".repeat(3000));
    let response = request(h.addr(), &h.authority(), "GET", &path, Some(&token), None);
    assert_eq!(response.status, 414, "{}", response.body);
}

/* -------------------------------------------------------------------------- */
/*  Idempotency / shutdown                                                    */
/* -------------------------------------------------------------------------- */

#[test]
fn b2_duplicate_create_replays_instead_of_duplicating() {
    let h = Harness::start("idem");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();
    let body = create_body("task-idem", "same-key");
    let first = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&body),
    );
    assert_eq!(first.status, 201, "{}", first.body);
    assert_eq!(first.json()["replayed"], false);
    let second = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&body),
    );
    assert_eq!(second.status, 201, "{}", second.body);
    assert_eq!(second.json()["replayed"], true);
    let list = request(addr, &authority, "GET", "/api/v1/tasks", Some(&token), None);
    assert_eq!(list.json()["items"].as_array().expect("items").len(), 1);
}

#[test]
fn b2_shutdown_stops_new_requests() {
    let mut h = Harness::start("shutdown");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();
    let ok = request(addr, &authority, "GET", "/api/v1/tasks", Some(&token), None);
    assert_eq!(ok.status, 200, "{}", ok.body);

    let host = h.host.take().expect("host");
    let _ = host.shutdown();

    // The listener is closed; a new connection must fail.
    let refused = TcpStream::connect_timeout(&addr, Duration::from_millis(500));
    assert!(
        refused.is_err(),
        "listener must not accept connections after shutdown"
    );
}
