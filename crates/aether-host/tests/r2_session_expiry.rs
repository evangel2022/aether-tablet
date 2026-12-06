//! AETHER-LOCAL-IDENTITY-2C-R2: session expiry and credential revocation, end to end.
//!
//! # Why the timeout is short here and 30 minutes in production
//!
//! A real session expires after `DEFAULT_LOGIN_IDLE_TIMEOUT` (30 minutes). Waiting
//! that long inside a test suite is not practical, and shortening the production
//! constant to make a test fast would be exactly the kind of change that silently
//! weakens the product. So the store is built with `with_timeout(...)` **for this
//! test process only**: `HttpApi::with_identity` accepts the store, so the shorter
//! window is injected at construction and the shipped default is untouched.
//!
//! The production value is asserted separately ([`the_production_timeout_is_unchanged`])
//! so a future edit that shortens it fails here rather than passing quietly.
//!
//! # What is exercised over real HTTP
//!
//! Every credential is used against the real loopback Host: login, bootstrap, a
//! business route. Nothing is mocked, and the assertions are HTTP status codes.

use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use aether_core::persistent_core::{start_application_runtime, PersistentCore};
use aether_host::local_identity_host::IdentityStore;
use aether_host::local_session::LocalSessionStore;
use aether_platform_windows::WindowsPlatform;

/// The production idle window, restated so a change to it is a test failure.
const PRODUCTION_LOGIN_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The shortened window these tests inject.
const TEST_LOGIN_TIMEOUT: Duration = Duration::from_millis(1500);

const PASSWORD: &str = "correct horse battery";

// -------------------------------------------------------------------------- //
// Harness                                                                    //
// -------------------------------------------------------------------------- //

struct Harness {
    authority: SocketAddr,
    _host: aether_host::http_api::HttpServer,
    _runner: std::thread::JoinHandle<aether_core::app_runtime::RuntimeReportView>,
    _dir: PathBuf,
    session: String,
}

fn unique_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("aether-r2-session-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// One raw HTTP request.
fn http(
    authority: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
    session: Option<&str>,
    bearer: Option<&str>,
) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect_timeout(&authority, Duration::from_secs(5))
        .expect("connect to the Host");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let payload = body.map(|value| value.to_string()).unwrap_or_default();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nOrigin: http://127.0.0.1:4173\r\n\
         Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n"
    );
    if let Some(value) = session {
        head.push_str(&format!("X-Aether-Session: {value}\r\n"));
    }
    if let Some(value) = bearer {
        head.push_str(&format!("Authorization: Bearer {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", payload.len()));
    stream.write_all(head.as_bytes()).expect("write head");
    stream.write_all(payload.as_bytes()).expect("write body");
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
    (status, body)
}

impl Harness {
    /// Start a Host whose login sessions expire after [`TEST_LOGIN_TIMEOUT`].
    ///
    /// The shortened window is injected HERE and nowhere else: the Host is built
    /// with its default store, and only that store's timeout is replaced. Nothing
    /// in `crates/` is compiled differently for this test.
    fn start(label: &str) -> Self {
        let dir = unique_dir(label);
        let db = dir.join("state.sqlite3");
        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &db, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &db, "aether-system", true).expect("open");
        let runtime = start_application_runtime(core);
        let identity = IdentityStore::new(db.clone());
        // Port 0: the OS picks a free loopback port for this test only.
        //
        // AETHER-LOCAL-IDENTITY-2C-R2: the SHORT window is supplied through the
        // builder, which installs it before any worker thread exists. Production
        // never calls `with_session_store`, so the shipped 30-minute default is
        // what ships; only this test process sees the shorter value.
        let sessions = std::sync::Arc::new(LocalSessionStore::with_timeout(TEST_LOGIN_TIMEOUT));

        // The Core loop must be RUNNING before the HTTP server answers: a server
        // without it replies 503 to every business route. `http_host` does the same
        // two steps in `start_serving_with_identity`; here they are done by hand so
        // the builder can carry the injected session store.
        let api = runtime.api();
        let runner = std::thread::Builder::new()
            .name("aether-r2-core-loop".to_owned())
            .spawn(move || runtime.run())
            .expect("core loop thread");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !api.is_available() {
            assert!(
                std::time::Instant::now() < deadline,
                "the Core loop did not become available"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let host = aether_host::http_api::HttpServerBuilder::new(api.clone(), 0)
            .with_session_store(sessions)
            .with_identity_store(identity)
            .start()
            .expect("http host");

        let mut harness = Self {
            authority: SocketAddr::from(([127, 0, 0, 1], host.port())),
            _host: host,
            _runner: runner,
            _dir: dir,
            session: String::new(),
        };
        harness.initialize();
        harness
    }

    fn initialize(&mut self) {
        let (status, body) = http(
            self.authority,
            "POST",
            "/api/v1/auth/initialize",
            Some(&serde_json::json!({
                "display_name": "r2-user",
                "avatar_tone": "blue",
                "password": PASSWORD,
            })),
            None,
            None,
        );
        assert_eq!(status, 200, "initialize: {body}");
        let value: serde_json::Value = serde_json::from_str(&body).expect("json");
        self.session = value["session"].as_str().expect("session").to_owned();
    }

    fn login(&mut self) {
        let (status, body) = http(
            self.authority,
            "POST",
            "/api/v1/auth/login",
            Some(&serde_json::json!({ "password": PASSWORD })),
            None,
            None,
        );
        assert_eq!(status, 200, "login: {body}");
        let value: serde_json::Value = serde_json::from_str(&body).expect("json");
        self.session = value["session"].as_str().expect("session").to_owned();
    }

    /// Bootstrap with the current session; returns `(status, token)`.
    fn bootstrap(&self) -> (u16, Option<String>) {
        let (status, body) = http(
            self.authority,
            "POST",
            "/api/v1/bootstrap",
            Some(&serde_json::json!({})),
            Some(&self.session),
            None,
        );
        let token = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| value["session_token"].as_str().map(str::to_owned));
        (status, token)
    }

    /// One business read with both credentials.
    fn tasks(&self, session: Option<&str>, token: Option<&str>) -> u16 {
        http(self.authority, "GET", "/api/v1/tasks", None, session, token).0
    }

    fn logout(&self) -> u16 {
        http(
            self.authority,
            "POST",
            "/api/v1/auth/logout",
            Some(&serde_json::json!({})),
            Some(&self.session),
            None,
        )
        .0
    }
}

// -------------------------------------------------------------------------- //
// The production setting is not touched                                      //
// -------------------------------------------------------------------------- //

#[test]
fn the_production_timeout_is_unchanged() {
    assert_eq!(
        aether_host::local_session::DEFAULT_LOGIN_IDLE_TIMEOUT, PRODUCTION_LOGIN_TIMEOUT,
        "the shipped login idle timeout must stay at 30 minutes"
    );
}

// -------------------------------------------------------------------------- //
// Expiry                                                                     //
// -------------------------------------------------------------------------- //

/// A live session works; after the idle window it stops working everywhere.
#[test]
fn an_expired_session_is_refused_on_bootstrap_and_business_routes() {
    let harness = Harness::start("expiry");

    // Sanity: the fresh session works.
    let (status, token) = harness.bootstrap();
    assert_eq!(status, 200, "fresh bootstrap");
    let token = token.expect("token");
    assert_eq!(harness.tasks(Some(&harness.session), Some(&token)), 200);

    // Idle past the injected window.
    std::thread::sleep(TEST_LOGIN_TIMEOUT + Duration::from_millis(600));

    let (status, _) = harness.bootstrap();
    assert_eq!(status, 401, "an expired session must not bootstrap");

    // The bearer token alone must not survive the session.
    assert_eq!(
        harness.tasks(None, Some(&token)),
        401,
        "an expired session's token must not reach a business route"
    );
    // Nor the pair together: the session is what expired.
    assert_eq!(
        harness.tasks(Some(&harness.session), Some(&token)),
        401,
        "session + token must be refused once the session expired"
    );
}

/// A request that arrives inside the window keeps extending it.
#[test]
fn an_active_session_survives_past_the_window() {
    let harness = Harness::start("active");
    let (status, token) = harness.bootstrap();
    assert_eq!(status, 200);
    let token = token.expect("token");

    // Touch the session three times, each well inside the window.
    for _ in 0..3 {
        std::thread::sleep(TEST_LOGIN_TIMEOUT / 2);
        assert_eq!(
            harness.tasks(Some(&harness.session), Some(&token)),
            200,
            "activity must keep the session alive"
        );
    }
}

/// Signing in again after expiry yields a session that works.
#[test]
fn logging_in_after_expiry_yields_a_working_session() {
    let mut harness = Harness::start("relogin");
    std::thread::sleep(TEST_LOGIN_TIMEOUT + Duration::from_millis(600));
    assert_eq!(harness.bootstrap().0, 401, "expired");

    harness.login();
    let (status, token) = harness.bootstrap();
    assert_eq!(status, 200, "a fresh login must bootstrap");
    assert_eq!(harness.tasks(Some(&harness.session), token.as_deref()), 200);
}

/// The new session is a different value from the expired one.
#[test]
fn a_new_session_is_a_new_value() {
    let mut harness = Harness::start("newvalue");
    let first = harness.session.clone();
    harness.logout();
    harness.login();
    assert_ne!(first, harness.session, "a new login must mint a new session id");
}

// -------------------------------------------------------------------------- //
// Revocation by event                                                        //
// -------------------------------------------------------------------------- //

/// Logout revokes the session and its token immediately.
#[test]
fn logout_revokes_the_session_and_the_token() {
    let harness = Harness::start("logout");
    let (status, token) = harness.bootstrap();
    assert_eq!(status, 200);
    let token = token.expect("token");

    assert_eq!(harness.logout(), 200);

    assert_eq!(harness.bootstrap().0, 401, "logged-out session must not bootstrap");
    assert_eq!(
        harness.tasks(Some(&harness.session), Some(&token)),
        401,
        "logged-out session must not reach business routes"
    );
    assert_eq!(
        harness.tasks(None, Some(&token)),
        401,
        "the token alone must not survive logout"
    );
}

/// Changing the password revokes the session that made the change.
#[test]
fn changing_the_password_revokes_the_session() {
    let harness = Harness::start("changepw");
    let (status, token) = harness.bootstrap();
    assert_eq!(status, 200);
    let token = token.expect("token");

    let (status, body) = http(
        harness.authority,
        "POST",
        "/api/v1/auth/password",
        Some(&serde_json::json!({
            "current_password": PASSWORD,
            "new_password": "a different horse battery",
        })),
        Some(&harness.session),
        None,
    );
    assert_eq!(status, 200, "change password: {body}");

    assert_eq!(harness.bootstrap().0, 401, "the old session must be dead");
    assert_eq!(
        harness.tasks(Some(&harness.session), Some(&token)),
        401,
        "the old token must be dead"
    );

    // The new password works, the old one does not.
    let (old_status, _) = http(
        harness.authority,
        "POST",
        "/api/v1/auth/login",
        Some(&serde_json::json!({ "password": PASSWORD })),
        None,
        None,
    );
    assert_eq!(old_status, 401, "the old password must no longer sign in");
    let (new_status, _) = http(
        harness.authority,
        "POST",
        "/api/v1/auth/login",
        Some(&serde_json::json!({ "password": "a different horse battery" })),
        None,
        None,
    );
    assert_eq!(new_status, 200, "the new password must sign in");
}
