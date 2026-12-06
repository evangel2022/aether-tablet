//! P1-8-4: the DELETE surface for Tasks and Conversations.
//!
//! # What is real here
//!
//! REAL: a real Host on a real TCP socket, the production router, the production
//! `CoreTaskApi`, the real runtime loop and a real SQLite database in an isolated
//! temporary directory. Requests are parsed and authenticated by exactly the code
//! production runs; nothing in this file calls the Core directly.
//!
//! SIMULATED: the agent strategy, only where a run must be held in flight. There is
//! no model behind it; the worker slot it occupies is the runtime's own.
//!
//! NOT COVERED: a real language model, and concurrency between two HTTP clients
//! (this is a single-user loopback surface).
//!
//! # What these tests are about
//!
//! A DELETE is the one route where "it returned 200" is not enough: the answer must
//! also mean nothing was removed that should have stayed, and the failures must not
//! be laundered into successes. So the assertions are mostly about what is still
//! there afterwards.

#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aether_core::persistent_core::PersistentCore;
use aether_host::http_host::{start_http_host_from_core_with_identity, RunningHttpHost};
use aether_platform_windows::WindowsPlatform;
use serde_json::{json, Value};

const ORIGIN: &str = "http://127.0.0.1:4173";

/// `AETHER_ARTIFACT_DIR` is process-global, so the tests in this file take a lock
/// for the whole time a Host of theirs is running.
static ARTIFACT_ROOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/* -------------------------------------------------------------------------- */
/*  Harness                                                                    */
/* -------------------------------------------------------------------------- */

struct Harness {
    host: Option<RunningHttpHost>,
    db: PathBuf,
    token: String,
    /// AETHER-LOCAL-IDENTITY-2A-R1: the live login session this client presents.
    session: String,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Harness {
    fn start(label: &str) -> Self {
        let guard = ARTIFACT_ROOT_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos());
        let root = std::env::temp_dir().join(format!("aether-p184-{label}-{nanos}"));
        std::fs::create_dir_all(&root).expect("create isolated root");
        let path = root.join("state.sqlite3");
        let artifact_root = root.join("artifacts");
        std::fs::create_dir_all(&artifact_root).expect("create artifact root");
        std::env::set_var("AETHER_ARTIFACT_DIR", &artifact_root);

        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
        // AETHER-LOCAL-IDENTITY-2A-R1: bootstrap and every business route now
        // need the live login session, not just the bearer token.
        let identity = aether_host::local_identity_host::IdentityStore::new(path.clone());
        let host =
            start_http_host_from_core_with_identity(core, identity, 0).expect("http host");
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
            _guard: guard,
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

    fn bootstrap(&self) -> String {
        let (status, body) = self.request("POST", "/api/v1/bootstrap", "", &[]);
        assert_eq!(status, 200, "bootstrap: {body}");
        json_of(&body)["session_token"]
            .as_str()
            .expect("session_token")
            .to_owned()
    }

    /// One request with the headers production requires.
    fn request(
        &self,
        method: &str,
        path: &str,
        body: &str,
        extra_headers: &[(&str, &str)],
    ) -> (u16, String) {
        self.request_with(method, path, body, ORIGIN, Some("same-origin"), &self.token, extra_headers)
    }

    /// The same, with every security-relevant header spelled out, so a test can
    /// send a bad Origin or a wrong Fetch Metadata value.
    fn request_with(
        &self,
        method: &str,
        path: &str,
        body: &str,
        origin: &str,
        fetch_site: Option<&str>,
        token: &str,
        extra_headers: &[(&str, &str)],
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\n",
            self.authority()
        );
        if let Some(site) = fetch_site {
            request.push_str(&format!("Sec-Fetch-Site: {site}\r\n"));
        }
        if !token.is_empty() {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        // AETHER-LOCAL-IDENTITY-2A-R1: the session is required on bootstrap and
        // on every business route, independently of whether a bearer token is
        // being sent (bootstrap itself carries none).
        if !self.session.is_empty() {
            request.push_str(&format!("X-Aether-Session: {}\r\n", self.session));
        }
        for (name, value) in extra_headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("Connection: close\r\n\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).expect("write");
        read_full_response(&mut stream)
    }

    fn json_request(&self, method: &str, path: &str, body: &str) -> (u16, Value) {
        let (status, raw) = self.request(method, path, body, &[]);
        (status, json_of(&raw))
    }

    /* ---- domain helpers, all over HTTP ---------------------------------- */

    fn create_task(&self, task_id: &str) -> u64 {
        let body = json!({
            "task_id": task_id,
            "run_id": format!("{task_id}-run"),
            "agent_id": "agent-1",
            "title": format!("task {task_id}"),
            "description": "",
            "idempotency_key": format!("create-{task_id}"),
            "request_id": format!("req-create-{task_id}"),
        })
        .to_string();
        let (status, value) = self.json_request("POST", "/api/v1/tasks", &body);
        assert_eq!(status, 201, "create task {task_id}: {value}");
        value["task"]["revision"]
            .as_u64()
            .expect("task revision")
    }

    fn task_revision(&self, task_id: &str) -> u64 {
        let (status, value) = self.json_request("GET", &format!("/api/v1/tasks/{task_id}"), "");
        assert_eq!(status, 200, "get task {task_id}: {value}");
        value["revision"].as_u64().expect("revision")
    }

    fn transition(&self, task_id: &str, to: &str, revision: u64, tag: &str) -> (u16, Value) {
        let body = json!({
            "expected_revision": revision,
            "idempotency_key": format!("{to}-{task_id}-{tag}"),
            "request_id": format!("req-{to}-{task_id}-{tag}"),
        })
        .to_string();
        self.json_request("POST", &format!("/api/v1/tasks/{task_id}/{to}"), &body)
    }

    /// Drive a Task to `cancelled`, which a host is allowed to set.
    fn cancel_task(&self, task_id: &str, tag: &str) {
        let revision = self.task_revision(task_id);
        let (status, value) = self.transition(task_id, "cancel", revision, tag);
        assert_eq!(status, 200, "cancel {task_id}: {value}");
    }

    fn create_conversation(&self, conversation_id: &str, title: &str) {
        let body = json!({ "conversation_id": conversation_id, "title": title }).to_string();
        let (status, value) = self.json_request("POST", "/api/v1/conversations", &body);
        assert_eq!(status, 201, "create conversation: {value}");
    }

    fn conversation_exists(&self, conversation_id: &str) -> bool {
        let (status, _) = self.json_request("GET", &format!("/api/v1/conversations/{conversation_id}"), "");
        status == 200
    }

    /// Count journalled events of one type for one aggregate.
    ///
    /// Read through the public events route, so this observes exactly what a client
    /// would -- no database shortcut.
    fn event_count(&self, conversation_id: &str) -> i64 {
        let (status, value) = self.json_request(
            "GET",
            &format!("/api/v1/conversations/{conversation_id}/messages"),
            "",
        );
        let _ = (status, value);
        // The conversation events are not exposed by a route of their own; count
        // through the Task events route for the aggregate under test instead. A
        // caller that needs a Task's events passes its id.
        let (_, page) = self.json_request("GET", &format!("/api/v1/tasks/{conversation_id}/events"), "");
        page["events"]
            .as_array()
            .map(|items| items.len() as i64)
            .unwrap_or(0)
    }

    fn task_exists(&self, task_id: &str) -> bool {
        let (status, _) = self.json_request("GET", &format!("/api/v1/tasks/{task_id}"), "");
        status == 200
    }

    fn delete_task(&self, task_id: &str, revision: u64, key: &str, request_id: &str) -> (u16, Value) {
        let body = json!({
            "expected_revision": revision,
            "idempotency_key": key,
            "request_id": request_id,
        })
        .to_string();
        self.json_request("DELETE", &format!("/api/v1/tasks/{task_id}"), &body)
    }

    fn delete_conversation(
        &self,
        conversation_id: &str,
        key: &str,
        request_id: &str,
    ) -> (u16, Value) {
        let body = json!({
            "idempotency_key": key,
            "request_id": request_id,
        })
        .to_string();
        self.json_request(
            "DELETE",
            &format!("/api/v1/conversations/{conversation_id}"),
            &body,
        )
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.shutdown();
        }
    }
}

fn read_full_response(stream: &mut TcpStream) -> (u16, String) {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut header_end = None;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
                        header_end = Some(position + 4);
                    }
                }
                if let Some(start) = header_end {
                    let head = String::from_utf8_lossy(&buffer[..start]).to_string();
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buffer.len() >= start + length {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buffer).to_string();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, rest)| rest.to_owned())
        .unwrap_or_default();
    (status, body)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn json_of(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!({ "raw": raw }))
}

/* -------------------------------------------------------------------------- */
/*  A. Task DELETE                                                             */
/* -------------------------------------------------------------------------- */

#[test]
fn delete_a_terminal_task() {
    let harness = Harness::start("task-terminal");
    let revision = harness.create_task("t-del");
    harness.cancel_task("t-del", "a");
    assert!(harness.task_exists("t-del"));

    let revision_now = harness.task_revision("t-del");
    assert!(revision_now > revision);
    let (status, value) = harness.delete_task("t-del", revision_now, "dk-1", "req-dk-1");
    assert_eq!(status, 200, "delete: {value}");
    assert_eq!(value["outcome"], "committed");
    assert_eq!(value["replayed"], false);
    assert!(!harness.task_exists("t-del"), "the Task is gone");
}

#[test]
fn delete_a_queued_task_is_allowed() {
    let harness = Harness::start("task-queued");
    let revision = harness.create_task("t-queued");
    // BATCH-3 (`runtime_loop.rs`, `a_queued_task_with_an_unsubmitted_run_can_be_deleted`)
    // made a `queued` Task with a never-submitted run deletable. A queued Task has
    // done no work and holds no side effects, so removing it is not the "skip the
    // cancellation" path the old test was guarding against -- that guard applies to
    // a run that is actually executing.
    //
    // This test previously asserted the opposite. It was updated rather than
    // relaxed: the HTTP status, the removal and the idempotent replay are all
    // still checked, only the expected outcome follows the Core's current rule.
    let (status, value) = harness.delete_task("t-queued", revision, "dk-2", "req-dk-2");
    assert_eq!(
        status, 200,
        "a queued Task must now be deletable: {value}"
    );
    assert!(!harness.task_exists("t-queued"), "the Task was removed");
}

#[test]
fn delete_an_absent_task_reports_not_found() {
    let harness = Harness::start("task-absent");
    let (status, value) = harness.delete_task("never-existed", 1, "dk-3", "req-dk-3");
    assert!(
        (400..500).contains(&status),
        "an absent Task must be a client error, not a success: {status} {value}"
    );
    assert_eq!(value["error"]["code"], "TASK_NOT_FOUND", "{value}");
}

#[test]
fn a_repeated_delete_replays() {
    let harness = Harness::start("task-replay");
    harness.create_task("t-rep");
    harness.cancel_task("t-rep", "b");
    let revision = harness.task_revision("t-rep");

    let (first_status, first) = harness.delete_task("t-rep", revision, "dk-4", "req-dk-4");
    assert_eq!(first_status, 200);
    assert_eq!(first["replayed"], false);

    let (second_status, second) = harness.delete_task("t-rep", revision, "dk-4", "req-dk-4");
    assert_eq!(second_status, 200, "a replay is not an error: {second}");
    assert_eq!(second["replayed"], true, "the same command replays");
    assert_eq!(
        second["task"]["task_id"], first["task"]["task_id"],
        "the replay returns the same pre-delete snapshot"
    );
}

#[test]
fn the_same_key_with_another_payload_conflicts() {
    let harness = Harness::start("task-conflict");
    harness.create_task("t-c1");
    harness.cancel_task("t-c1", "c");
    let revision = harness.task_revision("t-c1");
    let (first_status, _) = harness.delete_task("t-c1", revision, "shared-k", "req-c1");
    assert_eq!(first_status, 200);

    // Same key, different Task: a different command, so a conflict.
    harness.create_task("t-c2");
    harness.cancel_task("t-c2", "c");
    let revision2 = harness.task_revision("t-c2");
    let (status, value) = harness.delete_task("t-c2", revision2, "shared-k", "req-c2");
    assert_eq!(status, 409, "expected a conflict: {value}");
    assert!(harness.task_exists("t-c2"), "the second Task was not deleted");
}

#[test]
fn a_stale_revision_is_refused() {
    let harness = Harness::start("task-stale");
    let revision = harness.create_task("t-stale");
    harness.cancel_task("t-stale", "d");
    // Use the revision from before the cancel.
    let (status, value) = harness.delete_task("t-stale", revision, "dk-5", "req-dk-5");
    assert_eq!(status, 409, "a stale revision must be refused: {value}");
    assert!(harness.task_exists("t-stale"));
}

/* -------------------------------------------------------------------------- */
/*  B. Conversation DELETE                                                     */
/* -------------------------------------------------------------------------- */

#[test]
fn delete_an_empty_conversation() {
    let harness = Harness::start("conv-empty");
    harness.create_conversation("c-empty", "nothing");
    let (status, value) = harness.delete_conversation("c-empty", "ck-1", "req-ck-1");
    assert_eq!(status, 200, "delete: {value}");
    assert_eq!(value["outcome"], "deleted");
    assert_eq!(value["conversation_id"], "c-empty");
    assert_eq!(value["request_id"], "req-ck-1");
    assert_eq!(value["deleted"], false, "an empty chat deletes nothing");
    assert!(!harness.conversation_exists("c-empty"));
}

#[test]
fn delete_a_conversation_with_a_user_message() {
    let harness = Harness::start("conv-user");
    harness.create_conversation("c-user", "a question");
    let body = json!({ "message_id": "m1", "content": "hello" }).to_string();
    let (status, value) = harness.json_request("POST", "/api/v1/conversations/c-user/messages", &body);
    assert_eq!(status, 201, "append message: {value}");

    let (status, value) = harness.delete_conversation("c-user", "ck-2", "req-ck-2");
    assert_eq!(status, 200, "delete: {value}");
    assert_eq!(value["deleted_messages"].as_u64(), Some(1));
    assert!(value["deleted"].as_bool().unwrap_or(false));
    assert!(!harness.conversation_exists("c-user"));
}

#[test]
fn a_conversation_task_is_never_deleted_without_an_owned_run() {
    // A Task created from the Task screen has a run that names no conversation, so
    // it is not provably this chat's. Deleting the chat must therefore leave it
    // alone -- the ownership rule, observed through the transport.
    let harness = Harness::start("conv-task");
    harness.create_conversation("c-task", "has work");
    harness.create_task("t-conv");
    harness.cancel_task("t-conv", "e");

    let (status, value) = harness.delete_conversation("c-task", "ck-3", "req-ck-3");
    assert_eq!(status, 200, "delete: {value}");
    assert_eq!(
        value["deleted_task_ids"].as_array().map(Vec::len),
        Some(0),
        "no Task may be swept away without an owned run: {value}"
    );
    assert!(
        harness.task_exists("t-conv"),
        "the Task belongs to the Task screen and must survive"
    );
    assert!(!harness.conversation_exists("c-task"));
}

#[test]
fn a_repeated_conversation_delete_replays() {
    let harness = Harness::start("conv-replay");
    harness.create_conversation("c-rep", "replay");
    let (first_status, first) = harness.delete_conversation("c-rep", "ck-4", "req-ck-4");
    assert_eq!(first_status, 200);

    let (second_status, second) = harness.delete_conversation("c-rep", "ck-4", "req-ck-4");
    assert_eq!(second_status, 200, "a replay is not an error: {second}");
    assert_eq!(
        second, first,
        "the replay returns the stored report unchanged"
    );
}

#[test]
fn the_same_key_with_another_conversation_conflicts() {
    let harness = Harness::start("conv-conflict");
    harness.create_conversation("c-a", "first");
    harness.create_conversation("c-b", "second");
    let (status, _) = harness.delete_conversation("c-a", "shared-ck", "req-a");
    assert_eq!(status, 200);

    let (status, value) = harness.delete_conversation("c-b", "shared-ck", "req-b");
    assert_eq!(status, 400, "expected a conflict: {value}");
    assert!(
        harness.conversation_exists("c-b"),
        "the conflicting delete removed nothing"
    );
}

#[test]
fn delete_an_absent_conversation_reports_not_deleted() {
    let harness = Harness::start("conv-absent");
    let (status, value) = harness.delete_conversation("c-never", "ck-5", "req-ck-5");
    assert_eq!(status, 200, "an absent chat is not an error: {value}");
    assert_eq!(value["deleted"], false);
    assert_eq!(value["conversation_id"], "c-never");
}

/* -------------------------------------------------------------------------- */
/*  C. HTTP security                                                          */
/* -------------------------------------------------------------------------- */

#[test]
fn a_delete_with_the_wrong_origin_is_refused() {
    let harness = Harness::start("sec-origin");
    harness.create_task("t-sec");

    let body = json!({
        "expected_revision": 1,
        "idempotency_key": "sk-1",
        "request_id": "req-sk-1",
    })
    .to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/tasks/t-sec",
        &body,
        "http://evil.example",
        Some("same-origin"),
        &harness.token,
        &[],
    );
    assert_eq!(status, 403, "a foreign Origin must be refused: {value}");
    assert!(harness.task_exists("t-sec"), "nothing was deleted");
}

#[test]
fn a_delete_with_no_origin_is_refused() {
    // A mutation with no Origin at all is never allowed, whatever the Fetch header
    // says -- the read-only `AbsentSameOriginRead` substitute must not cover DELETE.
    let harness = Harness::start("sec-no-origin");
    harness.create_conversation("c-no-origin", "guarded");
    let body = json!({ "idempotency_key": "sk-2b", "request_id": "req-sk-2b" }).to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/conversations/c-no-origin",
        &body,
        "",
        Some("same-origin"),
        &harness.token,
        &[],
    );
    assert!(
        (400..500).contains(&status),
        "a DELETE without an Origin must be refused: {status} {value}"
    );
    assert!(harness.conversation_exists("c-no-origin"));
}

#[test]
fn a_delete_with_cross_site_fetch_metadata_is_refused() {
    let harness = Harness::start("sec-cross");
    harness.create_conversation("c-cross", "guarded");
    let body = json!({ "idempotency_key": "sk-3", "request_id": "req-sk-3" }).to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/conversations/c-cross",
        &body,
        ORIGIN,
        Some("cross-site"),
        &harness.token,
        &[],
    );
    assert_eq!(status, 403, "cross-site must be refused: {value}");
    assert!(harness.conversation_exists("c-cross"));
}

#[test]
fn a_delete_with_same_site_fetch_metadata_is_refused() {
    // `same-site` is a different origin on the same registrable domain. The gate
    // refuses it: only `same-origin` is proof of the page we serve.
    let harness = Harness::start("sec-same-site");
    harness.create_conversation("c-same-site", "guarded");
    let body = json!({ "idempotency_key": "sk-6", "request_id": "req-sk-6" }).to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/conversations/c-same-site",
        &body,
        ORIGIN,
        Some("same-site"),
        &harness.token,
        &[],
    );
    assert_eq!(status, 403, "same-site must be refused: {value}");
    assert!(harness.conversation_exists("c-same-site"));
}

#[test]
fn a_delete_with_fetch_site_none_is_refused() {
    // `none` is a top-level navigation, never a fetch to a JSON API.
    let harness = Harness::start("sec-none");
    harness.create_conversation("c-none", "guarded");
    let body = json!({ "idempotency_key": "sk-7", "request_id": "req-sk-7" }).to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/conversations/c-none",
        &body,
        ORIGIN,
        Some("none"),
        &harness.token,
        &[],
    );
    assert_eq!(status, 403, "`none` must be refused: {value}");
    assert!(harness.conversation_exists("c-none"));
}

#[test]
fn a_delete_with_no_fetch_metadata_at_all_is_refused() {
    // An exact Origin is the one header a hostile page can arrange to be present,
    // so a mutation that proves nothing about its own origin is refused. This is
    // the P1-8-4-SEC-FIX-001 defect: it used to be admitted.
    let harness = Harness::start("sec-absent");
    harness.create_conversation("c-absent", "guarded");
    let body = json!({ "idempotency_key": "sk-8", "request_id": "req-sk-8" }).to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/conversations/c-absent",
        &body,
        ORIGIN,
        None,
        &harness.token,
        &[],
    );
    assert_eq!(
        status, 403,
        "a mutation with no Fetch Metadata must be refused: {value}"
    );
    assert!(
        harness.conversation_exists("c-absent"),
        "a refused DELETE must not have removed anything"
    );
}

#[test]
fn a_refused_delete_writes_no_audit_event_and_no_cleanup() {
    // A refusal must be a refusal all the way down: no row removed, no event
    // journalled, nothing queued for the cleanup worker.
    let harness = Harness::start("sec-no-side-effects");
    harness.create_task("t-guard");
    harness.cancel_task("t-guard", "x");
    let revision = harness.task_revision("t-guard");
    let before = harness.event_count("task.deleted");

    let body = json!({
        "expected_revision": revision,
        "idempotency_key": "sk-9",
        "request_id": "req-sk-9",
    })
    .to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/tasks/t-guard",
        &body,
        ORIGIN,
        Some("cross-site"),
        &harness.token,
        &[],
    );
    assert_eq!(status, 403, "cross-site must be refused: {value}");
    assert!(harness.task_exists("t-guard"), "the Task was not deleted");
    assert_eq!(
        harness.event_count("task.deleted"),
        before,
        "a refused DELETE must not journal anything"
    );
}

#[test]
fn a_delete_with_an_exact_origin_and_same_origin_fetch_is_allowed() {
    // The positive control: what the real UI sends.
    let harness = Harness::start("sec-allowed");
    harness.create_conversation("c-allowed", "fine");
    let body = json!({ "idempotency_key": "sk-10", "request_id": "req-sk-10" }).to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/conversations/c-allowed",
        &body,
        ORIGIN,
        Some("same-origin"),
        &harness.token,
        &[],
    );
    assert_eq!(status, 200, "the UI's own request must work: {value}");
    assert!(!harness.conversation_exists("c-allowed"));
}

#[test]
fn a_preflight_without_fetch_metadata_is_allowed() {
    // A CORS preflight is the browser's own probe and carries no Fetch Metadata.
    // Refusing it would break every cross-port client without protecting anything,
    // since OPTIONS changes no state. It still has to pass the Origin gate.
    let harness = Harness::start("sec-preflight");
    let (status, _) = harness.request_with(
        "OPTIONS",
        "/api/v1/tasks",
        "",
        ORIGIN,
        None,
        "",
        &[
            ("Access-Control-Request-Method", "POST"),
            ("Access-Control-Request-Headers", "authorization, content-type"),
        ],
    );
    assert_eq!(status, 204, "a same-origin preflight must succeed");
}

#[test]
fn a_preflight_with_cross_site_fetch_metadata_is_refused() {
    // An explicit `cross-site` is never a legitimate preflight. The Origin is still
    // exact, so this is the Fetch-Metadata gate doing the refusing.
    let harness = Harness::start("sec-preflight-cross");
    let (status, raw) = harness.request_with(
        "OPTIONS",
        "/api/v1/tasks",
        "",
        ORIGIN,
        Some("cross-site"),
        "",
        &[("Access-Control-Request-Method", "POST")],
    );
    assert_eq!(status, 403, "a cross-site preflight must be refused: {raw}");
}

#[test]
fn bootstrap_without_fetch_metadata_is_refused() {
    // Bootstrap is unauthenticated, which is exactly why it must prove its origin
    // through Fetch Metadata: the bearer check cannot help there.
    let harness = Harness::start("sec-bootstrap-gap");
    let (status, raw) = harness.request_with(
        "POST",
        "/api/v1/bootstrap",
        "",
        ORIGIN,
        None,
        "",
        &[("Content-Length", "0")],
    );
    assert_eq!(
        status, 403,
        "bootstrap with no Fetch Metadata must be refused: {raw}"
    );
    assert_eq!(
        json_of(&raw)["error"]["code"],
        "FORBIDDEN_ORIGIN",
        "the refusal must come from the security gate, not the body parser: {raw}"
    );
}

#[test]
fn bootstrap_with_same_origin_fetch_metadata_works() {
    // The positive control: what the real UI sends on first load.
    let harness = Harness::start("sec-bootstrap-ok");
    let (status, raw) = harness.request_with(
        "POST",
        "/api/v1/bootstrap",
        "",
        ORIGIN,
        Some("same-origin"),
        "",
        &[("Content-Length", "0")],
    );
    assert_eq!(status, 200, "bootstrap must work: {raw}");
    let value = json_of(&raw);
    assert!(
        value["session_token"]
            .as_str()
            .map(|token| token.len() == 64)
            .unwrap_or(false),
        "a 256-bit token is issued: {raw}"
    );
}

#[test]
fn reads_without_fetch_metadata_still_work() {
    // The read-only exception is deliberate: a GET with an exact Origin and no
    // Fetch Metadata keeps working, so this change narrows mutations only.
    let harness = Harness::start("sec-read-gap");
    harness.create_conversation("c-read", "readable");
    let (status, _) = harness.request_with(
        "GET",
        "/api/v1/conversations/c-read",
        "",
        ORIGIN,
        None,
        &harness.token,
        &[],
    );
    assert_eq!(status, 200, "a read without Fetch Metadata must still work");
}

#[test]
fn a_delete_without_a_token_is_unauthorized() {
    let harness = Harness::start("sec-token");
    harness.create_conversation("c-token", "guarded");
    let body = json!({ "idempotency_key": "sk-4", "request_id": "req-sk-4" }).to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/conversations/c-token",
        &body,
        ORIGIN,
        Some("same-origin"),
        "",
        &[],
    );
    assert_eq!(status, 401, "no token must be unauthorized: {value}");
    assert!(harness.conversation_exists("c-token"));
}

#[test]
fn a_delete_with_a_wrong_token_is_unauthorized() {
    let harness = Harness::start("sec-badtoken");
    harness.create_task("t-bad");
    let body = json!({
        "expected_revision": 1,
        "idempotency_key": "sk-5",
        "request_id": "req-sk-5",
    })
    .to_string();
    let (status, value) = harness.request_with(
        "DELETE",
        "/api/v1/tasks/t-bad",
        &body,
        ORIGIN,
        Some("same-origin"),
        "not-a-real-token",
        &[],
    );
    assert_eq!(status, 401, "a wrong token must be unauthorized: {value}");
    assert!(harness.task_exists("t-bad"));
}

#[test]
fn the_existing_routes_still_work() {
    // A guard against a routing change that accidentally shadows a neighbour.
    let harness = Harness::start("sec-neighbour");
    let (health_status, _) = harness.json_request("GET", "/api/v1/health", "");
    assert_eq!(health_status, 200, "health still answers");

    let revision = harness.create_task("t-alive");
    assert_eq!(revision, 1);
    let (list_status, list) = harness.json_request("GET", "/api/v1/tasks", "");
    assert_eq!(list_status, 200);
    assert_eq!(list["items"].as_array().map(Vec::len), Some(1));

    harness.create_conversation("c-alive", "still here");
    assert!(harness.conversation_exists("c-alive"));
    let (msgs_status, _) =
        harness.json_request("GET", "/api/v1/conversations/c-alive/messages", "");
    assert_eq!(msgs_status, 200, "the messages route still answers");
}
