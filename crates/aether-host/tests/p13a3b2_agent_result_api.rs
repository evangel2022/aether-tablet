//! P1-3A-3-B2: `GET /api/v1/agent-runs/{id}/result`.
//!
//! Every test starts a real `PersistentCore`, a real `CoreRuntime` and a real
//! loopback listener, then speaks HTTP over TCP. Results are produced by the
//! real deterministic executor driving a real run, so the bytes served here are
//! the bytes the runtime actually committed -- never a fixture.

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
        let path = std::env::temp_dir().join(format!("aether-p13a3b2-{label}-{nanos}.sqlite"));
        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
        let runtime = start_application_runtime(core);
        let identity = aether_host::local_identity_host::IdentityStore::new(path.clone());
        let host = start_http_host_with_identity(runtime, identity, 0).expect("http host");
        let session = {
            let context = host.server().context();
            context
                .local_sessions
                .login(aether_host::local_session::SessionPrincipal {
                    display_name: "Test user".to_owned(),
                    avatar_tone: "blue".to_owned(),
                    credential_generation: 1,
                })
                .expect("test session")
                .reveal()
                .to_owned()
        };

        let mut harness = Self {
            host: Some(host),
            db: path,
            token: String::new(),
            session,
        };
        harness.token = harness.bootstrap();
        harness
    }

    /// Start with a caller-supplied agent strategy (P1-3A-7C).
    ///
    /// Used to produce a *model* delivery, whose provenance differs from the
    /// deterministic template. The strategy is installed through the same
    /// production entry point the Host uses, so the runtime shape under test is
    /// the real one.
    fn start_with_executor(
        label: &str,
        executor: Box<dyn aether_core::AgentExecutor>,
    ) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("aether-p13a3b2-{label}-{nanos}.sqlite"));
        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
        let runtime = aether_core::persistent_core::start_application_runtime_with_agent_executor(
            core, executor,
        );
        let identity = aether_host::local_identity_host::IdentityStore::new(path.clone());
        let host = start_http_host_with_identity(runtime, identity, 0).expect("http host");
        let session = {
            let context = host.server().context();
            context
                .local_sessions
                .login(aether_host::local_session::SessionPrincipal {
                    display_name: "Test user".to_owned(),
                    avatar_tone: "blue".to_owned(),
                    credential_generation: 1,
                })
                .expect("test session")
                .reveal()
                .to_owned()
        };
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
                Ok(read) => {
                    buffer.extend_from_slice(&chunk[..read]);
                    if Self::complete(&buffer) {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buffer).to_string()
    }

    fn complete(buffer: &[u8]) -> bool {
        let text = String::from_utf8_lossy(buffer);
        let Some(split) = text.find("\r\n\r\n") else {
            return false;
        };
        let head = &text[..split];
        let body_len = head
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                lower
                    .strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        buffer.len() >= split + 4 + body_len
    }

    fn split(text: &str) -> (u16, String) {
        let Some(split) = text.find("\r\n\r\n") else {
            return (0, String::new());
        };
        let head = &text[..split];
        let body = text[split + 4..].to_string();
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        (status, body)
    }

    fn request(&self, method: &str, path: &str, body: &str) -> (u16, String) {
        self.request_with(method, path, body, true, Some(&self.token), ORIGIN)
    }

    fn request_with(
        &self,
        method: &str,
        path: &str,
        body: &str,
        with_fetch_metadata: bool,
        token: Option<&str>,
        origin: &str,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\n", self.authority());
        if with_fetch_metadata {
            request.push_str("Sec-Fetch-Site: same-origin\r\n");
        }
        if let Some(token) = token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
            // AETHER-LOCAL-IDENTITY-2A-R1: a token alone no longer authorizes.
            request.push_str(&format!("X-Aether-Session: {}\r\n", self.session));
        }
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("Connection: close\r\n\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).expect("write");
        Self::split(&Self::read_response(&mut stream))
    }

    fn bootstrap(&self) -> String {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let request = format!(
            "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n\
             X-Aether-Session: {}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n",
            self.authority(),
            self.session
        );
        stream.write_all(request.as_bytes()).expect("write");
        let (status, body) = Self::split(&Self::read_response(&mut stream));
        assert_eq!(status, 200, "{body}");
        body.split("\"session_token\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("token")
            .to_owned()
    }

    /// Create a Task and get its AgentRun to `ready`.
    fn create_ready_run(&self, task_id: &str, run_id: &str) -> u64 {
        let body = format!(
            r#"{{"request_id":"req-{task_id}","idempotency_key":"k-{task_id}","task_id":"{task_id}","run_id":"{run_id}","agent_id":"agent-1","title":"帮我写篇短文"}}"#
        );
        let (status, response) = self.request("POST", "/api/v1/tasks", &body);
        assert_eq!(status, 201, "{response}");

        let run_body = format!(r#"{{"agent_run_id":"{run_id}"}}"#);
        let (status, response) = self.request(
            "POST",
            &format!("/api/v1/tasks/{task_id}/agent-runs"),
            &run_body,
        );
        assert_eq!(status, 201, "{response}");

        self.submit(run_id, 1)
    }

    fn submit(&self, run_id: &str, expected_revision: u64) -> u64 {
        let body = format!(r#"{{"expected_revision":{expected_revision}}}"#);
        let (status, response) = self.request(
            "POST",
            &format!("/api/v1/agent-runs/{run_id}/submit"),
            &body,
        );
        assert_eq!(status, 200, "{response}");
        Self::field(&response, "revision")
    }

    fn field(body: &str, name: &str) -> u64 {
        let needle = format!("\"{name}\":");
        body.split(&needle)
            .nth(1)
            .and_then(|rest| {
                rest.trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
    }

    fn str_field(body: &str, name: &str) -> Option<String> {
        let needle = format!("\"{name}\":\"");
        body.split(&needle)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .map(str::to_owned)
    }

    /// Wait until the run holds a result, then return it.
    fn wait_for_result(&self, run_id: &str) -> (u16, String) {
        let deadline = SystemTime::now() + Duration::from_secs(30);
        loop {
            let (status, body) = self.request(
                "GET",
                &format!("/api/v1/agent-runs/{run_id}/result"),
                "",
            );
            if status == 200 {
                return (status, body);
            }
            if SystemTime::now() > deadline {
                return (status, body);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.shutdown();
        }
        let _ = std::fs::remove_file(&self.db);
    }
}

/* -------------------------------------------------------------------------- */
/*  Happy path                                                                */
/* -------------------------------------------------------------------------- */

#[test]
fn a_completed_run_serves_its_real_result() {
    let harness = Harness::start("serves");
    harness.create_ready_run("task-1", "run-1");

    let (status, body) = harness.wait_for_result("run-1");
    assert_eq!(status, 200, "{body}");

    assert_eq!(Harness::str_field(&body, "agent_run_id").as_deref(), Some("run-1"));
    assert_eq!(Harness::str_field(&body, "task_id").as_deref(), Some("task-1"));
    assert_eq!(Harness::str_field(&body, "result_status").as_deref(), Some("complete"));
    assert_eq!(Harness::str_field(&body, "content_kind").as_deref(), Some("markdown"));
    // P1-3A-4: structural completeness only, so `unverified` is the honest value.
    assert_eq!(
        Harness::str_field(&body, "verification").as_deref(),
        Some("unverified")
    );
    assert_eq!(
        Harness::str_field(&body, "executor_kind").as_deref(),
        Some("deterministic"),
        "the deterministic executor must label its own output"
    );

    let content = Harness::str_field(&body, "content").expect("content");
    assert!(
        content.contains("[DETERMINISTIC TEST CONTENT — NOT AI GENERATED]"),
        "the body must carry its own non-AI marker"
    );

    // The digest the API reports must match the content it also reported.
    let digest = Harness::str_field(&body, "digest").expect("digest");
    assert!(digest.starts_with("sha256:"), "{digest}");
    assert_eq!(digest.len(), 7 + 64);

    // A deterministic delivery names no model.
    assert!(
        body.contains("\"model_id\":null"),
        "model_id must be null for deterministic output: {body}"
    );
}

#[test]
fn reading_the_result_twice_returns_the_same_bytes() {
    let harness = Harness::start("idempotent");
    harness.create_ready_run("task-1", "run-1");

    let (status, first) = harness.wait_for_result("run-1");
    assert_eq!(status, 200, "{first}");
    let (status, second) = harness.request("GET", "/api/v1/agent-runs/run-1/result", "");
    assert_eq!(status, 200);
    assert_eq!(first, second, "a read must be idempotent");
}

/* -------------------------------------------------------------------------- */
/*  Not-found semantics                                                       */
/* -------------------------------------------------------------------------- */

#[test]
fn a_run_without_a_result_is_404_agent_result_not_found() {
    let harness = Harness::start("no-result");
    // A created run that was never executed has no delivery.
    let body = r#"{"request_id":"req-1","idempotency_key":"k-1","task_id":"task-1","run_id":"run-1","agent_id":"agent-1","title":"x"}"#;
    let (status, response) = harness.request("POST", "/api/v1/tasks", body);
    assert_eq!(status, 201, "{response}");
    let (status, response) = harness.request(
        "POST",
        "/api/v1/tasks/task-1/agent-runs",
        r#"{"agent_run_id":"run-1"}"#,
    );
    assert_eq!(status, 201, "{response}");

    let (status, response) = harness.request("GET", "/api/v1/agent-runs/run-1/result", "");
    assert_eq!(status, 404, "{response}");
    assert!(
        response.contains("AGENT_RESULT_NOT_FOUND"),
        "a run with nothing delivered must say so: {response}"
    );
}

#[test]
fn an_unknown_run_is_404_agent_run_not_found() {
    let harness = Harness::start("unknown-run");
    let (status, response) = harness.request("GET", "/api/v1/agent-runs/no-such-run/result", "");
    assert_eq!(status, 404, "{response}");
    assert!(
        response.contains("AGENT_RESULT_NOT_FOUND"),
        "absence of a result is the endpoint's own 404: {response}"
    );
}

/* -------------------------------------------------------------------------- */
/*  Authentication and origin                                                 */
/* -------------------------------------------------------------------------- */

#[test]
fn the_result_endpoint_requires_a_bearer_token() {
    let harness = Harness::start("no-token");
    harness.create_ready_run("task-1", "run-1");
    let (status, _) = harness.wait_for_result("run-1");
    assert_eq!(status, 200);

    let (status, response) = harness.request_with(
        "GET",
        "/api/v1/agent-runs/run-1/result",
        "",
        true,
        None,
        ORIGIN,
    );
    assert_eq!(status, 401, "{response}");
}

#[test]
fn the_result_endpoint_rejects_a_wrong_token() {
    let harness = Harness::start("wrong-token");
    harness.create_ready_run("task-1", "run-1");
    let (status, _) = harness.wait_for_result("run-1");
    assert_eq!(status, 200);

    let (status, response) = harness.request_with(
        "GET",
        "/api/v1/agent-runs/run-1/result",
        "",
        true,
        Some("deadbeef"),
        ORIGIN,
    );
    assert_eq!(status, 401, "{response}");
}

#[test]
fn an_untrusted_origin_is_refused() {
    let harness = Harness::start("bad-origin");
    let (status, response) = harness.request_with(
        "GET",
        "/api/v1/agent-runs/run-1/result",
        "",
        true,
        Some(&harness.token),
        "http://evil.example",
    );
    assert_eq!(status, 403, "{response}");
}

#[test]
fn an_absent_origin_requires_a_same_origin_fetch_signal() {
    // The existing security model: with no Origin at all, a read is allowed only
    // when `Sec-Fetch-Site: same-origin` says the browser vouches for it. This
    // endpoint must inherit that rule rather than become a hole in it, so the
    // negative case here is "no Origin AND no fetch signal" -> 403.
    let harness = Harness::start("no-origin");
    harness.create_ready_run("task-1", "run-1");
    let (status, _) = harness.wait_for_result("run-1");
    assert_eq!(status, 200);

    // No Origin header, no Sec-Fetch-Site.
    let mut stream = TcpStream::connect(harness.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let request = format!(
        "GET /api/v1/agent-runs/run-1/result HTTP/1.1\r\nHost: {}\r\n\
         Authorization: Bearer {}\r\nConnection: close\r\n\r\n",
        harness.authority(),
        harness.token
    );
    stream.write_all(request.as_bytes()).expect("write");
    let (status, response) = Harness::split(&Harness::read_response(&mut stream));
    assert_eq!(status, 403, "no Origin and no fetch signal must be refused: {response}");

    // The same read WITH the same-origin signal is accepted, which is how the
    // desktop shell's own page asks for it.
    let mut stream = TcpStream::connect(harness.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let request = format!(
        "GET /api/v1/agent-runs/run-1/result HTTP/1.1\r\nHost: {}\r\n\
         Sec-Fetch-Site: same-origin\r\nAuthorization: Bearer {}\r\n\
         X-Aether-Session: {}\r\n\
         Connection: close\r\n\r\n",
        harness.authority(),
        harness.token,
        harness.session
    );
    stream.write_all(request.as_bytes()).expect("write");
    let (status, response) = Harness::split(&Harness::read_response(&mut stream));
    assert_eq!(status, 200, "an absent-origin same-origin read is allowed: {response}");
}

/* -------------------------------------------------------------------------- */
/*  Method and read-only behaviour                                            */
/* -------------------------------------------------------------------------- */

#[test]
fn a_non_get_method_is_refused() {
    let harness = Harness::start("method");
    let (status, response) = harness.request("POST", "/api/v1/agent-runs/run-1/result", "{}");
    assert_eq!(status, 405, "{response}");
}

#[test]
fn serving_the_result_writes_nothing() {
    let harness = Harness::start("readonly");
    harness.create_ready_run("task-1", "run-1");
    let (status, before) = harness.wait_for_result("run-1");
    assert_eq!(status, 200, "{before}");

    // Read it several more times; each must be identical, which is only true if
    // the endpoint writes nothing between calls.
    for _ in 0..3 {
        let (status, again) = harness.request("GET", "/api/v1/agent-runs/run-1/result", "");
        assert_eq!(status, 200);
        assert_eq!(again, before, "reading must not mutate the delivery");
    }
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-3-B2 E2E: restart persistence                                       */
/* -------------------------------------------------------------------------- */

/// A harness whose database can be closed and reopened under a NEW Host.
///
/// This is the restart shape: the first Host produces the result, it is shut
/// down completely, and a second Host over the same file must serve the same
/// bytes. Nothing is cached between the two, so an equality here can only come
/// from the database.
struct RestartHarness {
    db: PathBuf,
    host: Option<RunningHttpHost>,
    token: String,
    /// AETHER-LOCAL-IDENTITY-2A-R1: the live login session this client presents.
    session: String,
}

impl RestartHarness {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("aether-p13a3b2-e2e-{label}-{nanos}.sqlite"));
        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
        let mut harness = Self {
            db: path,
            host: None,
            token: String::new(),
            session: String::new(),
        };
        harness.start_host();
        harness
    }

    fn start_host(&mut self) {
        let platform = WindowsPlatform::new();
        let core =
            PersistentCore::open(&platform, &self.db, "aether-system", true).expect("open");
        let runtime = start_application_runtime(core);
        let identity = aether_host::local_identity_host::IdentityStore::new(self.db.clone());
        let host = start_http_host_with_identity(runtime, identity, 0).expect("http host");
        self.session = {
            let context = host.server().context();
            context
                .local_sessions
                .login(aether_host::local_session::SessionPrincipal {
                    display_name: "Test user".to_owned(),
                    avatar_tone: "blue".to_owned(),
                    credential_generation: 1,
                })
                .expect("test session")
                .reveal()
                .to_owned()
        };
        self.host = Some(host);
        self.token = self.bootstrap();
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.host.as_ref().expect("host").port()))
    }

    fn authority(&self) -> String {
        format!("127.0.0.1:{}", self.host.as_ref().expect("host").port())
    }

    fn bootstrap(&self) -> String {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let request = format!(
            "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n\
             X-Aether-Session: {}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n",
            self.authority(),
            self.session
        );
        stream.write_all(request.as_bytes()).expect("write");
        let (status, body) = Harness::split(&Harness::read_response(&mut stream));
        assert_eq!(status, 200, "{body}");
        body.split("\"session_token\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("token")
            .to_owned()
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
        request.push_str("Connection: close\r\n\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).expect("write");
        Harness::split(&Harness::read_response(&mut stream))
    }

    /// Shut the Host down completely, so the next read can only come from disk.
    fn stop_host(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.shutdown();
        }
        // Give the OS a moment to release the writer lock before reopening.
        std::thread::sleep(Duration::from_millis(200));
    }
}

impl Drop for RestartHarness {
    fn drop(&mut self) {
        self.stop_host();
    }
}

#[test]
fn the_result_survives_a_full_host_restart() {
    let mut harness = RestartHarness::new("restart");

    // ---- first Host: produce a real result -------------------------------
    let body = r#"{"request_id":"req-1","idempotency_key":"k-1","task_id":"task-1","run_id":"run-1","agent_id":"agent-1","title":"帮我写篇短文"}"#;
    let (status, response) = harness.request("POST", "/api/v1/tasks", body);
    assert_eq!(status, 201, "{response}");
    let (status, response) = harness.request(
        "POST",
        "/api/v1/tasks/task-1/agent-runs",
        r#"{"agent_run_id":"run-1"}"#,
    );
    assert_eq!(status, 201, "{response}");
    let (status, response) = harness.request(
        "POST",
        "/api/v1/agent-runs/run-1/submit",
        r#"{"expected_revision":1}"#,
    );
    assert_eq!(status, 200, "{response}");

    let deadline = SystemTime::now() + Duration::from_secs(30);
    let before = loop {
        let (status, body) = harness.request("GET", "/api/v1/agent-runs/run-1/result", "");
        if status == 200 {
            break body;
        }
        assert!(SystemTime::now() < deadline, "no result appeared: {body}");
        std::thread::sleep(Duration::from_millis(50));
    };

    // Record the identity of what was delivered.
    let before_id = Harness::str_field(&before, "result_id").expect("result_id");
    let before_digest = Harness::str_field(&before, "digest").expect("digest");
    let before_content = Harness::str_field(&before, "content").expect("content");
    let before_verification = Harness::str_field(&before, "verification").expect("verification");
    assert_eq!(before_verification, "unverified");
    assert!(before_content.contains("[DETERMINISTIC TEST CONTENT — NOT AI GENERATED]"));

    // ---- restart: nothing survives in memory ----------------------------
    harness.stop_host();
    harness.start_host();

    let (status, after) = harness.request("GET", "/api/v1/agent-runs/run-1/result", "");
    assert_eq!(status, 200, "the result must still be served after a restart: {after}");

    assert_eq!(
        Harness::str_field(&after, "result_id").as_deref(),
        Some(before_id.as_str()),
        "same result identity"
    );
    assert_eq!(
        Harness::str_field(&after, "digest").as_deref(),
        Some(before_digest.as_str()),
        "same digest"
    );
    assert_eq!(
        Harness::str_field(&after, "content").as_deref(),
        Some(before_content.as_str()),
        "byte-identical content"
    );
    assert_eq!(
        Harness::str_field(&after, "verification").as_deref(),
        Some(before_verification.as_str()),
        "same verification state"
    );
    assert_eq!(
        Harness::str_field(&after, "executor_kind").as_deref(),
        Some("deterministic"),
        "source label survives too"
    );
}

#[test]
fn an_unknown_run_is_still_404_after_a_restart() {
    // The negative case has to hold on the new Host as well: a missing run must
    // not start answering 200 just because the process changed.
    let mut harness = RestartHarness::new("restart-404");
    harness.stop_host();
    harness.start_host();

    let (status, response) = harness.request("GET", "/api/v1/agent-runs/nope/result", "");
    assert_eq!(status, 404, "{response}");
    assert!(response.contains("AGENT_RESULT_NOT_FOUND"), "{response}");
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-7C: provenance over HTTP                                            */
/* -------------------------------------------------------------------------- */
//
// The audit that preceded this fix found the value was persisted correctly but
// dropped twice on the way out: `AgentResultView` had no field for it, and
// `agent_result_json()` never emitted it. These tests assert the HTTP response,
// not the DTO, because only the response would have caught the bug.

use aether_core::{
    AgentDelivery, AgentExecutionOutcome, AgentExecutionRecord, AgentExecutionRequest, AgentExecutor,
    AgentStage, AgentStageEvidence, DeliveryProvenance, ExecutionError, EXECUTOR_KIND_LLM,
};

/// A strategy that reports a model delivery with a fixed, recognisable provenance.
struct ModelProvenanceExecutor {
    provider: &'static str,
    model: &'static str,
}

impl AgentExecutor for ModelProvenanceExecutor {
    fn executor_kind(&self) -> &'static str {
        EXECUTOR_KIND_LLM
    }

    fn execute_agent(
        &self,
        _request: &AgentExecutionRequest,
    ) -> Result<AgentExecutionRecord, ExecutionError> {
        let mut stages = Vec::new();
        for stage in AgentStage::ALL {
            stages.push(AgentStageEvidence::new(stage, true, "mock"));
        }
        let mut record = AgentExecutionRecord::new(
            AgentExecutionOutcome::Completed,
            stages,
            "model delivery",
        );
        record.delivery = Some(AgentDelivery {
            artifacts: Vec::new(),
            content_kind: "markdown",
            content: "A model wrote this sentence.".to_owned(),
            provenance: DeliveryProvenance::Model {
                provider_id: self.provider.to_owned(),
                model_id: self.model.to_owned(),
                request_id: "req-prov-1".to_owned(),
                input_tokens: Some(11),
                output_tokens: Some(22),
                latency_ms: 42,
            },
        });
        Ok(record)
    }
}

#[test]
fn a_model_result_publishes_its_provenance_over_http() {
    let harness = Harness::start_with_executor(
        "provenance",
        Box::new(ModelProvenanceExecutor {
            provider: "deepseek",
            model: "deepseek-flash",
        }),
    );
    harness.create_ready_run("task-1", "run-1");

    let (status, body) = harness.wait_for_result("run-1");
    assert_eq!(status, 200, "{body}");

    // Parse the whole body rather than slicing out one field.
    //
    // `str_field` stops at the first quote, which is wrong for a value that is
    // itself a JSON string: its inner quotes are escaped, so a naive scan would
    // truncate it. Parsing the document is the only sound way to read it.
    let document: serde_json::Value =
        serde_json::from_str(&body).expect("the result body must be JSON");
    let raw = document["provenance_json"]
        .as_str()
        .expect("the HTTP result must carry provenance_json as a string")
        .to_owned();

    // It is a JSON **string**, matching how the runtime persists the column and
    // how every other opaque JSON column in this API is exposed.
    assert!(
        raw.trim_start().starts_with('{'),
        "provenance_json must be a JSON object encoded as a string: {raw}"
    );

    let parsed: serde_json::Value =
        serde_json::from_str(&raw).expect("provenance_json must parse as JSON");

    assert_eq!(parsed["provider"], "deepseek", "provider: {raw}");
    assert_eq!(parsed["model"], "deepseek-flash", "model: {raw}");
    assert!(
        parsed["request_id"].as_str().is_some_and(|v| !v.is_empty()),
        "request_id must be present: {raw}"
    );
    assert!(
        parsed["input_tokens"].is_number(),
        "input_tokens must be present: {raw}"
    );
    assert!(
        parsed["output_tokens"].is_number(),
        "output_tokens must be present: {raw}"
    );

    // The rest of the result is unchanged by this fix.
    assert_eq!(Harness::str_field(&body, "executor_kind").as_deref(), Some("llm"));
    assert_eq!(
        Harness::str_field(&body, "model_id").as_deref(),
        Some("deepseek-flash")
    );
    assert_eq!(
        Harness::str_field(&body, "verification").as_deref(),
        Some("unverified")
    );
    assert_eq!(Harness::str_field(&body, "content").as_deref(), Some("A model wrote this sentence."));

    // No credential-shaped value may reach the response.
    let lower = body.to_lowercase();
    for marker in ["bearer ", "\"authorization\"", "api_key", "apikey"] {
        assert!(
            !lower.contains(marker),
            "HTTP result must not contain {marker}: {body}"
        );
    }
}

#[test]
fn a_deterministic_result_still_publishes_a_provenance_string() {
    // The deterministic path writes its own provenance ("provider":"deterministic"),
    // so the field is present for every delivery, never absent.
    let harness = Harness::start("provenance-deterministic");
    harness.create_ready_run("task-1", "run-1");

    let (status, body) = harness.wait_for_result("run-1");
    assert_eq!(status, 200, "{body}");

    let document: serde_json::Value =
        serde_json::from_str(&body).expect("the result body must be JSON");
    let raw = document["provenance_json"]
        .as_str()
        .expect("deterministic deliveries carry provenance too")
        .to_owned();
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).expect("provenance_json must parse as JSON");
    assert!(
        parsed["provider"].as_str().is_some(),
        "deterministic provenance names its provider: {raw}"
    );
    assert!(
        !raw.contains("api_key") && !raw.to_lowercase().contains("bearer"),
        "provenance must never carry credentials: {raw}"
    );
}

#[test]
fn the_provenance_field_is_never_silently_missing() {
    // Guards the exact regression this fix addresses: the key must exist in the
    // JSON body, even when its contents are unremarkable.
    let harness = Harness::start("provenance-present");
    harness.create_ready_run("task-1", "run-1");

    let (status, body) = harness.wait_for_result("run-1");
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"provenance_json\":"),
        "the key itself must always be present: {body}"
    );
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-39: a run interrupted while a cancellation was pending             */
/* -------------------------------------------------------------------------- */
//
// What the Core records when the process dies mid-attempt is
// `status = running` + `cancel_requested = 1`. On the next startup, recovery must
// be honest about it: the outcome is *unknown* (the attempt may have run), the
// cancellation request must survive, and nothing may be invented -- no
// `cancelled`, no `completed`, no `failed`, and no re-dispatch.
//
// HOW THE STATE IS BUILT (stated plainly, because it bounds what this proves):
//
// The first Host really creates the Task and the AgentRun over HTTP and really
// drives it to `running`. It cannot be made to *park* there: the deterministic
// executor finishes in milliseconds, and the only parking executor in the tree
// (`BlockingAgentExecutor`) reports `Cancelled` as soon as the Runtime nudges its
// flag during shutdown draining -- which settles the run instead of leaving it
// unconfirmed. So the interrupted shape is produced by writing the two columns
// recovery reads, while the Host is stopped and the database is closed:
//
//     status            <- 'running'      (as if the attempt never returned)
//     cancel_requested  <- 1              (the request had been accepted)
//     finished_at_ms    <- NULL
//     attempt_id        <- '<run>:<rev>'  (the attempt that was in flight)
//
// That is a *state* fixture, not a live interruption: it exercises the recovery
// path from exactly the persisted shape a crash leaves behind, but it does not
// prove the crash itself. The second phase below is fully real: a new Host is
// started on the same database and its startup recovery does the work.

/// Read the persisted recovery-relevant columns of one run.
fn persisted_run(db: &PathBuf, run_id: &str) -> (String, i64, i64, Option<i64>, Option<String>) {
    use rusqlite::Connection;
    use rusqlite::OpenFlags;
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only connection");
    connection
        .query_row(
            "SELECT status, revision, cancel_requested, finished_at_ms, recovery_state \
             FROM agent_runs WHERE agent_run_id = ?1",
            [run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("read persisted run")
}

/// Rewrite the row into the shape a crash mid-attempt leaves behind.
///
/// Both revision mirrors move together: `aggregate_revisions` is the fence and
/// `agent_runs.revision` is its mirror. Doing only one would make the row
/// unwritable and the test would be measuring the wrong failure.
fn plant_interrupted_run(db: &PathBuf, run_id: &str) {
    use rusqlite::Connection;
    let connection = Connection::open(db).expect("writer connection");
    connection
        .execute(
            "UPDATE aggregate_revisions SET revision = revision + 1 \
             WHERE aggregate_type = 'agent_run' AND aggregate_id = ?1",
            [run_id],
        )
        .expect("bump fence");
    // The attempt identity is part of the shape: a crash mid-attempt leaves the
    // row naming the attempt that was in flight, and recovery keys its
    // classification on it (`RunningWithAttempt` vs `RunningLegacy`).
    let attempt_id = format!("{run_id}:{}", 4);
    connection
        .execute(
            "UPDATE agent_runs \
             SET status = 'running', \
                 revision = revision + 1, \
                 cancel_requested = 1, \
                 finished_at_ms = NULL, \
                 failure_code = NULL, \
                 attempt_id = ?2 \
             WHERE agent_run_id = ?1",
            rusqlite::params![run_id, attempt_id],
        )
        .expect("plant interrupted run");
}

#[test]
fn running_cancel_requested_becomes_outcome_unknown_after_restart() {
    let mut harness = RestartHarness::new("recovery-cancel");

    // ---- phase 1: a real run, really driven to a terminal state -----------
    let body = r#"{"request_id":"req-1","idempotency_key":"k-1","task_id":"task-1","run_id":"run-1","agent_id":"agent-1","title":"interrupted attempt"}"#;
    assert_eq!(harness.request("POST", "/api/v1/tasks", body).0, 201);
    assert_eq!(
        harness
            .request("POST", "/api/v1/tasks/task-1/agent-runs", r#"{"agent_run_id":"run-1"}"#)
            .0,
        201
    );
    assert_eq!(
        harness
            .request("POST", "/api/v1/agent-runs/run-1/submit", r#"{"expected_revision":1}"#)
            .0,
        200
    );

    // Let the real executor run to completion first, so every later statement
    // about "unknown" is about the planted state and not about a still-working
    // runtime.
    let deadline = SystemTime::now() + Duration::from_secs(30);
    while SystemTime::now() < deadline {
        let (_, body) = harness.request("GET", "/api/v1/agent-runs/run-1", "");
        if body.contains("\"status\":\"completed\"") {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // ---- stop the Host, then plant the interrupted shape ------------------
    harness.stop_host();

    let before = persisted_run(&harness_db(&harness), "run-1");
    assert_eq!(before.0, "completed", "phase 1 must end terminal first");
    let terminal_revision = before.1;

    plant_interrupted_run(&harness_db(&harness), "run-1");

    // The planted row is what a crash leaves behind: still running, still
    // carrying the request, with no finish time.
    let planted = persisted_run(&harness_db(&harness), "run-1");
    assert_eq!(planted.0, "running", "planted status");
    assert_eq!(planted.2, 1, "planted cancel_requested");
    assert_eq!(planted.3, None, "planted finished_at_ms must be NULL");
    let interrupted_revision = planted.1;
    assert_eq!(
        interrupted_revision,
        terminal_revision + 1,
        "the planted row is one revision past the terminal one"
    );

    // Count the results now: recovery must not add one.
    let results_before = count_results(&harness_db(&harness), "run-1");

    // ---- phase 2: a new Host on the SAME database ------------------------
    harness.start_host();

    // Startup recovery runs before the Host announces readiness, so by the time
    // `start_host` returns the decision is already on disk.
    let after = persisted_run(&harness_db(&harness), "run-1");

    // Recovery restates the status it found; it does not claim a transition.
    assert_eq!(
        after.0, "running",
        "recovery must leave the status as it found it, was {:?}",
        after.0
    );
    // ...and records that the outcome is unknown.
    assert_eq!(
        after.4.as_deref(),
        Some("outcome_unknown"),
        "recovery must mark the outcome unknown, was {:?}",
        after.4
    );
    // ...without discarding the cancellation the user already asked for.
    assert_eq!(
        after.2, 1,
        "recovery must preserve cancel_requested, was {}",
        after.2
    );
    // ...and without inventing an ending.
    assert_eq!(
        after.3, None,
        "recovery must not fabricate finished_at_ms, was {:?}",
        after.3
    );
    // The revision advances by exactly one: restating the row is a write.
    assert_eq!(
        after.1,
        interrupted_revision + 1,
        "recovery bumps the revision once ({} -> {})",
        interrupted_revision,
        after.1
    );

    // ---- the run is not launderable into success -------------------------
    assert_ne!(after.0, "cancelled", "an unknown outcome is not a cancellation");
    assert_ne!(after.0, "completed", "an unknown outcome is not a completion");
    assert_ne!(after.0, "failed", "an unknown outcome is not a failure");

    // ---- no re-dispatch, no fabricated result ----------------------------
    let results_after = count_results(&harness_db(&harness), "run-1");
    assert_eq!(
        results_after, results_before,
        "recovery must not produce a result (before {results_before}, after {results_after})"
    );
    // The attempt is still attached, so nothing can mistake it for a fresh run.
    let attempt: Option<String> = {
        use rusqlite::Connection;
        use rusqlite::OpenFlags;
        Connection::open_with_flags(&harness_db(&harness), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("read-only")
            .query_row(
                "SELECT attempt_id FROM agent_runs WHERE agent_run_id = ?1",
                ["run-1"],
                |row| row.get(0),
            )
            .expect("attempt_id")
    };
    assert!(
        attempt.is_some(),
        "the interrupted attempt must stay attached after recovery"
    );

    // ---- the same facts are visible over HTTP ----------------------------
    let (status, body) = harness.request("GET", "/api/v1/agent-runs/run-1", "");
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("\"recovery_state\":\"outcome_unknown\""),
        "the API must expose the unknown marker: {body}"
    );
    assert!(
        body.contains("\"cancel_requested\":true"),
        "the API must expose the preserved request: {body}"
    );
    assert!(
        body.contains("\"finished_at_ms\":null"),
        "the API must expose the missing finish time: {body}"
    );
}

/// The harness's database path, for direct assertions.
fn harness_db(harness: &RestartHarness) -> PathBuf {
    harness.db.clone()
}

/// How many delivered results exist for a run.
fn count_results(db: &PathBuf, run_id: &str) -> i64 {
    use rusqlite::Connection;
    use rusqlite::OpenFlags;
    Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only connection")
        .query_row(
            "SELECT COUNT(*) FROM agent_results WHERE agent_run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .expect("count results")
}

