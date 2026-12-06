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
    /// The session id this harness's client presents on every request.
    ///
    /// AETHER-LOCAL-IDENTITY-2A-R1: the business API now requires the request to
    /// carry the live session, not just the bearer token.
    session: String,
}

impl Harness {
    fn start(label: &str) -> Self {
        Self::start_with_session(label, true)
    }

    /// Start a Host, optionally with a live local login session.
    ///
    /// AETHER-LOCAL-IDENTITY-2A: `/api/v1/bootstrap` now refuses without one, and
    /// the auth routes need an identity store. Both are installed here the way
    /// production would: a second SQLite connection to the same database, and a
    /// session minted the way a successful login would mint one.
    ///
    /// The auth *tests* that check the gate itself use `start_with_session(_,
    /// false)`, where no session exists but the identity store is present.
    fn start_with_session(label: &str, signed_in: bool) -> Self {
        let path = unique_db(label);
        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
        let runtime = start_application_runtime(core);
        // The Host's own connection to the identity tables, exactly as `main.rs`
        // builds it.
        let identity = aether_host::local_identity_host::IdentityStore::new(path.clone());
        // Port 0 lets the OS choose a free loopback port for this test only.
        let host = aether_host::http_host::start_http_host_with_identity(runtime, identity, 0)
            .expect("http host");
        let mut session = String::new();
        if signed_in {
            let context = host.server().context();
            let id = context
                .local_sessions
                .login(aether_host::local_session::SessionPrincipal {
                    display_name: "Test user".to_owned(),
                    avatar_tone: "blue".to_owned(),
                    credential_generation: 1,
                })
                .expect("test session");
            session = id.reveal().to_owned();
        }
        register_session(
            SocketAddr::from(([127, 0, 0, 1], host.port())),
            &session,
        );
        Self {
            host: Some(host),
            db: path,
            session,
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

    /// The token currently in force.
    ///
    /// P1-2E-B2-8.1-R1: the server now hands out a copy of the live value rather
    /// than a reference, because a rotation must not leave a caller holding a
    /// stale secret it still believes is current.
    fn token(&self) -> String {
        self.host()
            .server()
            .token()
            .expect("token lock is not poisoned")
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

/// Sessions by listener address, so the many `request(...)` call sites do not
/// each have to thread a session id through.
///
/// AETHER-LOCAL-IDENTITY-2A-R1. The business API now requires `X-Aether-Session`
/// on every request, and two sessions must not be able to sign for each other --
/// which is exactly why the value is kept per address rather than globally. A
/// test that wants to send the *wrong* session uses `request_with_session`
/// directly.
fn session_registry() -> &'static std::sync::Mutex<std::collections::HashMap<SocketAddr, String>> {
    static REGISTRY: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<SocketAddr, String>>,
    > = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn register_session(addr: SocketAddr, session: &str) {
    if let Ok(mut registry) = session_registry().lock() {
        registry.insert(addr, session.to_owned());
    }
}

fn session_for(addr: SocketAddr) -> Option<String> {
    session_registry()
        .lock()
        .ok()
        .and_then(|registry| registry.get(&addr).cloned())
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
    // P1-8-4-SEC-FIX-001: a mutating request must prove its own origin through
    // Fetch Metadata, so this client sends what the real UI sends
    // (`rust-core-backend.ts`). Without it a POST/DELETE is refused with 403 --
    // which is the gate working, not a test that needs loosening.
    raw.push_str("Sec-Fetch-Site: same-origin\r\n");
    raw.push_str("Sec-Fetch-Mode: cors\r\n");
    if let Some(token) = token {
        raw.push_str(&format!("Authorization: Bearer {token}\r\n"));
        // A token alone no longer authorises a business request: the caller must
        // also present the live session. Every test that sends a token therefore
        // sends this harness's session, which is what a signed-in client does.
        if let Some(session) = session_for(addr) {
            raw.push_str(&format!("X-Aether-Session: {session}\r\n"));
        }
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

/// A request carrying `session` in `X-Aether-Session`.
fn request_with_session(
    addr: SocketAddr,
    authority: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    session: Option<&str>,
    body: Option<&str>,
) -> Response {
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {authority}\r\nOrigin: {ORIGIN}\r\n");
    raw.push_str("Sec-Fetch-Site: same-origin\r\n");
    raw.push_str("Sec-Fetch-Mode: cors\r\n");
    if let Some(token) = token {
        raw.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(session) = session {
        raw.push_str(&format!("X-Aether-Session: {session}\r\n"));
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

/// The common case: an authenticated request from this harness's client.
fn authed(harness: &Harness, method: &str, path: &str, body: Option<&str>) -> Response {
    request_with_session(
        harness.addr(),
        &harness.authority(),
        method,
        path,
        Some(&harness.token()),
        Some(&harness.session),
        body,
    )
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

/// P0-4B-S1: an absent Origin used to be rejected unconditionally. It is now
/// admitted ONLY for GET/HEAD with a same-origin Fetch Metadata signal, because
/// a real browser omits Origin on same-origin reads. This test keeps the
/// original intent for every other shape: no Fetch Metadata at all is still a
/// hard reject.
#[test]
fn b2_missing_origin_without_fetch_metadata_is_rejected() {
    let h = Harness::start("origin-missing");
    let token = h.token();
    let raw = format!(
        "GET /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "FORBIDDEN_ORIGIN");
}

/* -------------------------------------------------------------------------- */
/*  P0-4B-S1: absent-Origin compatibility for browser same-origin reads       */
/* -------------------------------------------------------------------------- */

/// Build a raw request with explicit optional Origin and Fetch Metadata.
fn raw_request(
    authority: &str,
    method: &str,
    path: &str,
    origin: Option<&str>,
    fetch_site: Option<&str>,
    token: Option<&str>,
    session: Option<&str>,
) -> String {
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(value) = origin {
        raw.push_str(&format!("Origin: {value}\r\n"));
    }
    if let Some(value) = fetch_site {
        raw.push_str(&format!("Sec-Fetch-Site: {value}\r\n"));
        raw.push_str("Sec-Fetch-Mode: cors\r\n");
    }
    if let Some(value) = token {
        raw.push_str(&format!("Authorization: Bearer {value}\r\n"));
    }
    if let Some(value) = session {
        raw.push_str(&format!("X-Aether-Session: {value}\r\n"));
    }
    raw.push_str("Connection: close\r\n\r\n");
    raw
}

#[test]
fn s1_absent_origin_same_origin_get_is_admitted_then_authenticated() {
    let h = Harness::start("s1-get");
    let token = h.token();
    let raw = raw_request(&h.authority(), "GET", "/api/v1/tasks", None, Some("same-origin"), Some(&token), Some(&h.session));
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 200, "{}", response.body);
    assert!(response.json()["items"].is_array());
}

#[test]
fn s1_absent_origin_same_origin_head_is_admitted() {
    let h = Harness::start("s1-head");
    let token = h.token();
    // HEAD has no route, so the router answers 404 -- but it must NOT be 403,
    // which proves the Origin gate admitted it.
    let raw = raw_request(&h.authority(), "HEAD", "/api/v1/tasks", None, Some("same-origin"), Some(&token), Some(&h.session));
    let response = exchange(h.addr(), raw.as_bytes());
    assert_ne!(response.status, 403, "{}", response.body);
}

#[test]
fn s1_absent_origin_same_origin_get_without_token_is_unauthorized() {
    let h = Harness::start("s1-get-noauth");
    let raw = raw_request(&h.authority(), "GET", "/api/v1/tasks", None, Some("same-origin"), None, None);
    let response = exchange(h.addr(), raw.as_bytes());
    // Passing the Origin gate must NOT imply authentication.
    assert_eq!(response.status, 401, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "UNAUTHORIZED");
}

#[test]
fn s1_absent_origin_head_without_token_is_unauthorized() {
    let h = Harness::start("s1-head-noauth");
    let raw = raw_request(&h.authority(), "HEAD", "/api/v1/tasks", None, Some("same-origin"), None, None);
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 401, "{}", response.body);
}

#[test]
fn s1_absent_origin_with_cross_site_is_rejected() {
    let h = Harness::start("s1-cross-site");
    let token = h.token();
    let raw = raw_request(&h.authority(), "GET", "/api/v1/tasks", None, Some("cross-site"), Some(&token), Some(&h.session));
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "FORBIDDEN_ORIGIN");
}

#[test]
fn s1_absent_origin_with_same_site_is_rejected() {
    let h = Harness::start("s1-same-site");
    let token = h.token();
    let raw = raw_request(&h.authority(), "GET", "/api/v1/tasks", None, Some("same-site"), Some(&token), Some(&h.session));
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
}

#[test]
fn s1_absent_origin_with_fetch_site_none_is_rejected() {
    let h = Harness::start("s1-none");
    let token = h.token();
    let raw = raw_request(&h.authority(), "GET", "/api/v1/tasks", None, Some("none"), Some(&token), Some(&h.session));
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
}

#[test]
fn s1_absent_origin_write_methods_are_rejected() {
    // No write method may ever be admitted without an Origin, even with a
    // same-origin Fetch Metadata signal.
    for (label, method, path) in [
        ("post", "POST", "/api/v1/tasks"),
        ("put", "PUT", "/api/v1/tasks"),
        ("patch", "PATCH", "/api/v1/tasks"),
        ("delete", "DELETE", "/api/v1/tasks"),
    ] {
        let h = Harness::start(&format!("s1-write-{label}"));
        let token = h.token();
        let raw = raw_request(&h.authority(), method, path, None, Some("same-origin"), Some(&token), Some(&h.session));
        let response = exchange(h.addr(), raw.as_bytes());
        assert_eq!(response.status, 403, "{method} must be rejected: {}", response.body);
    }
}

#[test]
fn s1_empty_origin_is_not_treated_as_absent() {
    let h = Harness::start("s1-empty-origin");
    let token = h.token();
    let raw = raw_request(&h.authority(), "GET", "/api/v1/tasks", Some(""), Some("same-origin"), Some(&token), Some(&h.session));
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
}

#[test]
fn s1_prefix_and_suffix_origin_tricks_are_rejected() {
    let h = Harness::start("s1-tricks");
    let token = h.token();
    for origin in [
        "http://127.0.0.1:4173/",
        "http://127.0.0.1:41730",
        "http://127.0.0.1:4173.evil.example",
        "https://127.0.0.1:4173",
        "http://localhost:4173",
    ] {
        let raw = raw_request(&h.authority(), "GET", "/api/v1/tasks", Some(origin), Some("same-origin"), Some(&token), Some(&h.session));
        let response = exchange(h.addr(), raw.as_bytes());
        assert_eq!(response.status, 403, "origin {origin} must be rejected: {}", response.body);
    }
}

#[test]
fn s1_bootstrap_without_origin_is_rejected() {
    let h = Harness::start("s1-bootstrap");
    // Bootstrap is a POST, so the absent-Origin exception must not apply.
    let raw = raw_request(&h.authority(), "POST", "/api/v1/bootstrap", None, Some("same-origin"), None, None);
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "FORBIDDEN_ORIGIN");
}

#[test]
fn s1_exact_origin_get_still_works() {
    let h = Harness::start("s1-exact-get");
    let token = h.token();
    let raw = request(
        h.addr(),
        &h.authority(),
        "GET",
        "/api/v1/tasks",
        Some(&token),
        None,
    );
    assert_eq!(raw.status, 200, "{}", raw.body);
}

#[test]
fn s1_exact_origin_head_is_not_forbidden() {
    let h = Harness::start("s1-exact-head");
    let token = h.token();
    let raw = raw_request(
        &h.authority(),
        "HEAD",
        "/api/v1/tasks",
        Some("http://127.0.0.1:4173"),
        Some("same-origin"),
        Some(&token),
        Some(&h.session),
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_ne!(response.status, 403, "{}", response.body);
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
fn b2_bootstrap_issues_a_stable_token() {
    let h = Harness::start("bootstrap");
    // AETHER-LOCAL-IDENTITY-2A-R1: bootstrap requires the live session header.
    let mut raw = format!(
        "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\nSec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\nX-Aether-Session: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        h.authority(),
        h.session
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

    // No per-minute budget and no rotation. This is a single-user loopback
    // process: the budget punished a user reloading the window, and rotation
    // invalidated the token a second window or the operator's own script was
    // already holding. Both are gone on purpose. What must still hold is that
    // every call succeeds and hands back the one live token.
    for _ in 0..12 {
        let response = exchange(h.addr(), raw.as_bytes());
        assert_eq!(
            response.status, 200,
            "bootstrap must neither be limited nor rotate: {}",
            response.body
        );
        let again = response.json()["session_token"]
            .as_str()
            .expect("token in bootstrap response")
            .to_owned();
        assert_eq!(again, issued, "the same live token is served every time");
    }
    assert_eq!(issued, h.token(), "the served token is the live one");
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

/* -------------------------------------------------------------------------- */
/*  P0-2: HTTP Task responses must be the authoritative protocol contract     */
/* -------------------------------------------------------------------------- */

/// Every HTTP Task body must be exactly `aether_protocol::TaskSnapshot`.
#[test]
fn p02_task_response_is_the_authoritative_protocol_contract() {
    let h = Harness::start("p02-contract");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();

    let create = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&create_body("task-p02-1", "p02k1")),
    );
    assert_eq!(create.status, 201, "{}", create.body);
    let created = create.json()["task"].clone();

    // Re-parse the HTTP body through the protocol DTO. If the adapter renamed,
    // dropped or added a semantically distinct field, this fails.
    let decoded: aether_protocol::TaskSnapshot =
        serde_json::from_value(created.clone()).expect("HTTP create body must decode as TaskSnapshot");

    // GET must produce the identical contract body.
    let get = request(
        addr,
        &authority,
        "GET",
        "/api/v1/tasks/task-p02-1",
        Some(&token),
        None,
    );
    assert_eq!(get.status, 200, "{}", get.body);
    let fetched: aether_protocol::TaskSnapshot =
        serde_json::from_value(get.json()).expect("HTTP get body must decode as TaskSnapshot");
    assert_eq!(decoded, fetched, "create and get must agree on the contract");

    // The advertised field set is exactly the contract's field set.
    let mut actual: Vec<&str> = created
        .as_object()
        .expect("task is an object")
        .keys()
        .map(String::as_str)
        .collect();
    actual.sort_unstable();
    let expected = serde_json::to_value(&decoded).expect("serialize");
    let mut expected_keys: Vec<&str> = expected
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    expected_keys.sort_unstable();
    assert_eq!(actual, expected_keys, "HTTP body must not add or drop contract fields");
}

#[test]
fn p02_task_response_carries_provenance_and_never_status_wire() {
    let h = Harness::start("p02-provenance");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();

    let create = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&create_body("task-p02-2", "p02k2")),
    );
    assert_eq!(create.status, 201, "{}", create.body);
    let body = create.json();
    let task = &body["task"];

    // Provenance is a product invariant, not an optional audit extra.
    assert!(
        task.get("provenance").is_some(),
        "HTTP task must publish provenance: {}",
        create.body
    );
    let provenance = &task["provenance"];
    assert_eq!(provenance["kind"], "simulated");
    assert!(
        provenance["provider_id"].as_str().is_some_and(|value| !value.is_empty()),
        "provider_id must be present"
    );

    // Exactly one status field: the raw persisted string is internal.
    assert!(
        task.get("status_wire").is_none(),
        "status_wire must not leak onto the wire: {}",
        create.body
    );
    assert_eq!(task["status"], "queued");

    // revision is part of the contract and starts at 1.
    assert_eq!(task["revision"], 1);
}

#[test]
fn p02_list_response_items_are_contract_tasks() {
    let h = Harness::start("p02-list");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();

    for index in 0..2 {
        let created = request(
            addr,
            &authority,
            "POST",
            "/api/v1/tasks",
            Some(&token),
            Some(&create_body(
                &format!("task-p02-list-{index}"),
                &format!("p02listk{index}"),
            )),
        );
        assert_eq!(created.status, 201, "{}", created.body);
    }

    let list = request(addr, &authority, "GET", "/api/v1/tasks", Some(&token), None);
    assert_eq!(list.status, 200, "{}", list.body);
    let body = list.json();
    let items = body["items"].as_array().expect("items array");
    assert_eq!(items.len(), 2);
    for item in items {
        let decoded: aether_protocol::TaskSnapshot =
            serde_json::from_value(item.clone()).expect("list item must decode as TaskSnapshot");
        assert_eq!(decoded.revision, 1);
        assert!(item.get("status_wire").is_none(), "list item must not leak status_wire");
    }
}

#[test]
fn p02_revision_from_http_drives_optimistic_concurrency() {
    let h = Harness::start("p02-revision");
    let token = h.token();
    let addr = h.addr();
    let authority = h.authority();

    let create = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&create_body("task-p02-rev", "p02revk")),
    );
    assert_eq!(create.status, 201, "{}", create.body);
    let revision_of = |body: &serde_json::Value| -> u64 {
        let task: aether_protocol::TaskSnapshot =
            serde_json::from_value(body["task"].clone()).expect("contract task");
        u64::from(task.revision)
    };
    let first = revision_of(&create.json());
    assert_eq!(first, 1);

    // Starting the task advances the revision reported by the same contract.
    let start = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-p02-rev/start",
        Some(&token),
        Some(&transition_body(first, "p02start")),
    );
    assert_eq!(start.status, 200, "{}", start.body);
    let second = revision_of(&start.json());
    assert_eq!(second, first + 1, "a committed transition must advance revision");

    // Replaying the stale revision is rejected, and the rejection is NOT a Task
    // body. The exact code depends on whether the stale revision or the state
    // machine is checked first; either way it must be a typed error, never a
    // Task success payload.
    let stale = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-p02-rev/start",
        Some(&token),
        Some(&transition_body(first, "p02stale")),
    );
    assert_eq!(stale.status, 409, "{}", stale.body);
    let stale_body = stale.json();
    assert!(
        stale_body["error"]["code"].is_string(),
        "a rejection must carry a typed error code: {}",
        stale.body
    );
    assert!(
        stale_body.get("task").is_none(),
        "an error response must never be mistaken for a Task success body"
    );
    assert!(stale_body.get("outcome").is_none());

    // A genuinely stale revision on a still-transitionable Task is a conflict.
    let created2 = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks",
        Some(&token),
        Some(&create_body("task-p02-rev2", "p02rev2k")),
    );
    assert_eq!(created2.status, 201, "{}", created2.body);
    let cancelled = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-p02-rev2/cancel",
        Some(&token),
        Some(&transition_body(1, "p02cancel")),
    );
    assert_eq!(cancelled.status, 200, "{}", cancelled.body);
    let stale_start = request(
        addr,
        &authority,
        "POST",
        "/api/v1/tasks/task-p02-rev2/start",
        Some(&token),
        Some(&transition_body(1, "p02stalestart")),
    );
    assert_eq!(stale_start.status, 409, "{}", stale_start.body);
    let stale_start_body = stale_start.json();
    let code = stale_start_body["error"]["code"].as_str().unwrap_or_default();
    assert!(
        code == "REVISION_CONFLICT" || code == "INVALID_TRANSITION",
        "a stale revision must be rejected with a concurrency or transition error, got {code}"
    );
    assert!(stale_start_body.get("task").is_none());
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-8.1-R1: session token rotation                                  */
/* -------------------------------------------------------------------------- */

/// One raw POST /api/v1/bootstrap frame with a chosen Origin.
fn bootstrap_raw(authority: &str, origin: &str) -> String {
    format!(
        "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {authority}\r\nOrigin: {origin}\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

/// Bootstrap and return the issued token.
fn bootstrap_token(h: &Harness) -> String {
    let raw = bootstrap_raw(&h.authority(), ORIGIN);
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(response.status, 200, "{}", response.body);
    response.json()["session_token"]
        .as_str()
        .expect("token in bootstrap response")
        .to_owned()
}

/// Read a protected endpoint with a specific token.
fn protected_status(h: &Harness, token: &str) -> u16 {
    request(
        h.addr(),
        &h.authority(),
        "GET",
        "/api/v1/tasks",
        Some(token),
        None,
    )
    .status
}

#[test]
fn r1_untrusted_origin_bootstrap_reveals_no_token() {
    let h = Harness::start("r1-origin");
    let live = h.token();

    let raw = bootstrap_raw(&h.authority(), "http://evil.example");
    let response = exchange(h.addr(), raw.as_bytes());

    assert_eq!(response.status, 403, "{}", response.body);
    assert!(!response.body.contains(&live), "the live token must not leak");
    // A refused bootstrap must not rotate: the old token is still in force.
    assert_eq!(
        protected_status(&h, &live),
        200,
        "a refused bootstrap must not invalidate the session"
    );
}

#[test]
fn r1_rejected_requests_do_not_rotate() {
    let h = Harness::start("r1-no-rotate");
    let live = h.token();

    // Wrong token: 401, no rotation.
    assert_eq!(protected_status(&h, "deadbeef"), 401);
    assert_eq!(h.token(), live, "a 401 must not rotate the token");

    // Absent token: 401, no rotation.
    let absent = request(h.addr(), &h.authority(), "GET", "/api/v1/tasks", None, None);
    assert_eq!(absent.status, 401);
    assert_eq!(h.token(), live, "an unauthenticated read must not rotate");
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-8.2-R1-P1B: WorkerActive HTTP error mapping                     */
/* -------------------------------------------------------------------------- */

/// The full mapping from a Core refusal to the HTTP error body a client reads.
///
/// Scope: this exercises `ErrorKind::status`, `ErrorKind::code` and
/// `error_response` -- the exact production code that turns a
/// `CoreApiError` into the JSON body served over HTTP. It does NOT drive a real
/// worker over a socket, and must not be read as worker-TOCTOU evidence: the
/// command-level refusal itself is covered by the Core tests
/// (`b282_a_recovery_command_is_refused_on_the_command_path` and friends).
#[test]
fn b282_worker_active_maps_to_409_and_its_own_code() {
    use aether_core::host_api::CoreApiError;
    use aether_host::http_api::routes::{error_response, ErrorKind};

    let kind = ErrorKind::Core(CoreApiError::AgentRunWorkerActive {
        agent_run_id: "run-1".to_owned(),
    });

    // A01/A02: the classification itself.
    assert_eq!(kind.status(), 409, "WorkerActive must be a conflict");
    assert_eq!(
        kind.code(),
        "AGENT_RUN_WORKER_ACTIVE",
        "the machine code a client matches on must be stable"
    );

    let outcome = error_response(&kind);

    // A03: the status actually written to the response.
    assert_eq!(outcome.status, 409);

    let body: serde_json::Value =
        serde_json::from_slice(&outcome.body).expect("the error body is JSON");

    // A04/A05: code and retry-ability.
    assert_eq!(
        body["error"]["code"], "AGENT_RUN_WORKER_ACTIVE",
        "body: {}",
        String::from_utf8_lossy(&outcome.body)
    );
    assert_eq!(
        body["error"]["retryable"], false,
        "a worker-active refusal is not retryable as-is"
    );

    // A06/A07/A08: it must not be collapsed into a neighbouring conflict.
    assert_ne!(body["error"]["code"], "AGENT_RUN_REVISION_CONFLICT");
    assert_ne!(body["error"]["code"], "AGENT_RUN_NOT_RECOVERABLE");
    assert_ne!(body["error"]["code"], "AGENT_RUN_ALREADY_DECIDED");

    // A09/A10: nothing internal may reach the body.
    let text = String::from_utf8_lossy(&outcome.body).to_string();
    assert!(
        !text.contains("run-1"),
        "the agent run id must not leak: {text}"
    );
    assert!(
        !text.contains("still executing"),
        "internal wording must not leak: {text}"
    );
}


/* -------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2A: the bootstrap gate                              */
/* -------------------------------------------------------------------------- */

/// Request with only an Origin header -- what a local script can trivially send.
fn raw_bootstrap(authority: &str, session: &str) -> Vec<u8> {
    format!(
        "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {authority}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n\
         X-Aether-Session: {session}\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

/// A raw request to an arbitrary path with no bearer token.
fn raw_no_auth(authority: &str, method: &str, path: &str, session: Option<&str>) -> Vec<u8> {
    let mut raw = format!(
        "{} {path} HTTP/1.1\r\nHost: {authority}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n",
        method
    );
    if let Some(session) = session {
        raw.push_str(&format!("X-Aether-Session: {session}\r\n"));
    }
    raw.push_str("Content-Length: 0\r\nConnection: close\r\n\r\n");
    raw.into_bytes()
}

/// A raw request carrying a JSON body, with no bearer token.
fn raw_json_no_auth(authority: &str, path: &str, body: &str) -> Vec<u8> {
    format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .into_bytes()
}

/// The hinge of the whole design: without a login session, a local process that
/// knows the port cannot mint a bearer token.
#[test]
fn bootstrap_is_refused_without_a_local_session() {
    let h = Harness::start_with_session("bootstrap-locked", false);
    let response = exchange(h.addr(), &raw_bootstrap(&h.authority(), &h.session));
    assert_eq!(
        response.status, 401,
        "an unauthenticated bootstrap must be refused: {}",
        response.body
    );
    assert!(
        !response.body.contains(&h.token()),
        "the token must not appear in a refusal: {}",
        response.body
    );
}

/// And once signed in, the same request succeeds.
#[test]
fn bootstrap_succeeds_with_a_local_session() {
    let h = Harness::start("bootstrap-allowed");
    let response = exchange(h.addr(), &raw_bootstrap(&h.authority(), &h.session));
    assert_eq!(response.status, 200, "{}", response.body);
}

/// Logging out kills the ability to bootstrap, immediately.
#[test]
fn logout_revokes_the_bootstrap_ability() {
    let h = Harness::start("bootstrap-logout");
    assert_eq!(
        exchange(h.addr(), &raw_bootstrap(&h.authority(), &h.session)).status,
        200
    );
    let logout = exchange(
        h.addr(),
        &raw_no_auth(&h.authority(), "POST", "/api/v1/auth/logout", Some(&h.session)),
    );
    assert_eq!(logout.status, 200, "{}", logout.body);
    assert_eq!(
        exchange(h.addr(), &raw_bootstrap(&h.authority(), &h.session)).status,
        401,
        "after logout the token must not be issuable"
    );
}

/// Business routes remain closed to a caller with no token.
#[test]
fn business_routes_are_refused_without_a_token() {
    let h = Harness::start_with_session("business-locked", false);
    for (method, path) in [("GET", "/api/v1/tasks"), ("GET", "/api/v1/events")] {
        let response = exchange(h.addr(), &raw_no_auth(&h.authority(), method, path, None));
        assert_eq!(
            response.status, 401,
            "{method} {path} must be refused without a token: {}",
            response.body
        );
    }
}

/// The pre-login surface is exactly what the login page needs, and no more.
#[test]
fn the_auth_state_route_is_reachable_without_a_token() {
    let h = Harness::start_with_session("auth-state", false);
    let response = exchange(
        h.addr(),
        &raw_no_auth(&h.authority(), "GET", "/api/v1/auth/state", None),
    );
    assert_eq!(response.status, 200, "{}", response.body);
    let body = response.json();
    // No user has been created in this fixture.
    assert_eq!(body["initialized"], serde_json::Value::Bool(false));
}

/// An unauthenticated caller cannot reach the password-change route.
#[test]
fn changing_the_password_needs_a_session() {
    let h = Harness::start_with_session("password-gate", false);
    let body = r#"{"current_password":"aaaaaaaa","new_password":"bbbbbbbb"}"#;
    let response = exchange(
        h.addr(),
        &raw_json_no_auth(&h.authority(), "/api/v1/auth/password", body),
    );
    assert!(
        response.status == 401 || response.status == 409,
        "a password change must not be available without a credential: {}",
        response.body
    );
}

/// Login against a database with no user is refused rather than creating one.
#[test]
fn login_without_a_user_does_not_create_one() {
    let h = Harness::start_with_session("login-nouser", false);
    let body = r#"{"password":"whatever-password"}"#;
    let response = exchange(
        h.addr(),
        &raw_json_no_auth(&h.authority(), "/api/v1/auth/login", body),
    );
    assert_eq!(
        response.status, 409,
        "login must not initialise: {}",
        response.body
    );
}


/* -------------------------------------------------------------------------- */
/*  AETHER-LOCAL-IDENTITY-2A-R1: per-request session isolation                */
/* -------------------------------------------------------------------------- */
//
// These prove the fix, not the old behaviour: every case below FAILED before the
// session header was required on bootstrap and on business routes.

/// Bootstrap with no session header, while somebody IS signed in.
///
/// Before the fix this succeeded, because the endpoint only asked "has anybody
/// in this process signed in". That is the exact hole: a second local process
/// could bootstrap while the user was signed in.
#[test]
fn bootstrap_without_a_session_header_is_refused_even_when_signed_in() {
    let h = Harness::start("r1-boot-nohdr");
    let raw = format!(
        "POST /api/v1/bootstrap HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(
        response.status, 401,
        "a bootstrap with no session header must be refused while signed in: {}",
        response.body
    );
}

/// Bootstrap with a random session id.
#[test]
fn bootstrap_with_a_random_session_is_refused() {
    let h = Harness::start("r1-boot-random");
    let response = exchange(h.addr(), &raw_bootstrap(&h.authority(), "deadbeef".repeat(8).as_str()));
    assert_eq!(
        response.status, 401,
        "a guessed session must not bootstrap: {}",
        response.body
    );
}

/// A second client with a different session cannot bootstrap into the first's.
#[test]
fn a_second_session_cannot_bootstrap_replacing_the_first() {
    let h = Harness::start("r1-boot-second");
    // The harness's own session still works.
    assert_eq!(
        exchange(h.addr(), &raw_bootstrap(&h.authority(), &h.session)).status,
        200
    );
    // A different (well-formed) value does not.
    let other = "a".repeat(64);
    assert_eq!(
        exchange(h.addr(), &raw_bootstrap(&h.authority(), &other)).status,
        401,
        "a session this Host never issued must not bootstrap"
    );
}

/// Business API with no session header, despite a valid bearer token.
#[test]
fn a_bearer_token_without_a_session_is_refused_on_business_routes() {
    let h = Harness::start("r1-business-nohdr");
    let token = h.token();
    let raw = format!(
        "GET /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n\
         Authorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        h.authority()
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(
        response.status, 401,
        "a token alone must not authorize a business route: {}",
        response.body
    );
}

/// Business API with a random session header.
#[test]
fn a_random_session_is_refused_on_business_routes() {
    let h = Harness::start("r1-business-random");
    let token = h.token();
    let raw = format!(
        "GET /api/v1/tasks HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n\
         Authorization: Bearer {token}\r\nX-Aether-Session: {}\r\n\
         Connection: close\r\n\r\n",
        h.authority(),
        "b".repeat(64)
    );
    let response = exchange(h.addr(), raw.as_bytes());
    assert_eq!(
        response.status, 401,
        "a guessed session must not authorize: {}",
        response.body
    );
}

/// After logout the token is useless without a session, and the session is dead.
#[test]
fn after_logout_the_old_token_cannot_reach_a_business_route() {
    let h = Harness::start("r1-logout-token");
    assert_eq!(authed(&h, "GET", "/api/v1/tasks", None).status, 200);
    // Log out with the session.
    assert_eq!(
        exchange(
            h.addr(),
            &raw_no_auth(&h.authority(), "POST", "/api/v1/auth/logout", Some(&h.session))
        )
        .status,
        200
    );
    // The old token plus the old session id is now refused.
    assert_eq!(
        request_with_session(
            h.addr(),
            &h.authority(),
            "GET",
            "/api/v1/tasks",
            Some(&h.token()),
            Some(&h.session),
            None
        )
        .status,
        401,
        "a revoked session must stop authorizing immediately"
    );
}

/// Logout with no session header must not end a live session.
#[test]
fn an_anonymous_logout_cannot_end_a_live_session() {
    let h = Harness::start("r1-logout-anon");
    let response = exchange(
        h.addr(),
        &raw_no_auth(&h.authority(), "POST", "/api/v1/auth/logout", None),
    );
    assert_eq!(
        response.status, 401,
        "an anonymous logout must be refused: {}",
        response.body
    );
    // The legitimate session is untouched.
    assert_eq!(
        authed(&h, "GET", "/api/v1/tasks", None).status,
        200,
        "an unauthenticated caller must not be able to log the user out"
    );
}

/// Logout with the wrong session id must not end a live session either.
#[test]
fn a_logout_with_the_wrong_session_cannot_end_the_live_one() {
    let h = Harness::start("r1-logout-wrong");
    let response = exchange(
        h.addr(),
        &raw_no_auth(
            &h.authority(),
            "POST",
            "/api/v1/auth/logout",
            Some("c".repeat(64).as_str()),
        ),
    );
    assert_eq!(
        response.status, 401,
        "a logout with an unknown session must be refused: {}",
        response.body
    );
    assert_eq!(
        authed(&h, "GET", "/api/v1/tasks", None).status,
        200,
        "the live session must survive a logout attempt with a wrong id"
    );
}

/// A repeated logout with the same (now dead) id is harmless.
#[test]
fn a_repeated_logout_is_idempotent() {
    let h = Harness::start("r1-logout-repeat");
    let first = exchange(
        h.addr(),
        &raw_no_auth(&h.authority(), "POST", "/api/v1/auth/logout", Some(&h.session)),
    );
    assert_eq!(first.status, 200, "{}", first.body);
    let second = exchange(
        h.addr(),
        &raw_no_auth(&h.authority(), "POST", "/api/v1/auth/logout", Some(&h.session)),
    );
    // Nothing is live, so there is nothing to revoke; the end state matches the
    // request and the call reports success rather than an error.
    assert_eq!(second.status, 200, "a repeat logout must not error: {}", second.body);
}

/// A token from a previous Host cannot work against a new one.
#[test]
fn a_token_from_a_previous_host_cannot_reach_a_new_one() {
    let old = Harness::start("r1-restart-old");
    let old_token = old.token();
    let old_session = old.session.clone();
    let new_host = Harness::start("r1-restart-new");
    // Both a fresh Host: the old credentials name nothing here.
    let response = request_with_session(
        new_host.addr(),
        &new_host.authority(),
        "GET",
        "/api/v1/tasks",
        Some(&old_token),
        Some(&old_session),
        None,
    );
    assert!(
        response.status == 401 || response.status == 400,
        "credentials from a previous Host must not carry over (got {}): {}",
        response.status,
        response.body
    );
}
