//! P1-8-5: the artifact cleanup worker, end to end through the real Host.
//!
//! # What is real here
//!
//! REAL: a real Host on a real TCP socket, the production router, the production
//! `CoreTaskApi`, the real runtime loop (including the cleanup tick it now runs),
//! a real SQLite database and a real artifact directory -- all under one isolated
//! temp root, redirected through `AETHER_ARTIFACT_DIR` exactly as production does.
//!
//! The file that is deleted here is a real file on disk. Nothing in this test stubs
//! the store: the assertion is `Path::exists()` on the path the Host actually wrote.
//!
//! SIMULATED: nothing.
//!
//! NOT COVERED: a `root` that is a junction or reparse point, a hard link spanning
//! volumes, and concurrent Host processes (a single writer lease prevents that by
//! construction, which is tested elsewhere).

#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aether_core::persistent_core::PersistentCore;
use aether_host::http_host::{start_http_host_from_core_with_identity, RunningHttpHost};
use aether_platform_windows::WindowsPlatform;
use serde_json::{json, Value};

const ORIGIN: &str = "http://127.0.0.1:4173";

/// `AETHER_ARTIFACT_DIR` is process-global, so the tests here take a lock for the
/// whole time a Host of theirs is running.
static ARTIFACT_ROOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/* -------------------------------------------------------------------------- */
/*  Harness                                                                    */
/* -------------------------------------------------------------------------- */

struct Harness {
    host: Option<RunningHttpHost>,
    root: PathBuf,
    artifact_root: PathBuf,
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
        let root = std::env::temp_dir().join(format!("aether-p185e2e-{label}-{nanos}"));
        std::fs::create_dir_all(&root).expect("create isolated root");
        let artifact_root = root.join("artifacts");
        std::fs::create_dir_all(&artifact_root).expect("create artifact root");
        std::env::set_var("AETHER_ARTIFACT_DIR", &artifact_root);

        let db = root.join("state.sqlite3");
        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &db, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &db, "aether-system", true).expect("open");
        // AETHER-LOCAL-IDENTITY-2A-R1: bootstrap and every business route now
        // need the live login session, not just the bearer token.
        let identity = aether_host::local_identity_host::IdentityStore::new(db.clone());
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
            root,
            artifact_root,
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
        let (status, raw) = self.request("POST", "/api/v1/bootstrap", "", &[]);
        assert_eq!(status, 200, "bootstrap: {raw}");
        json_of(&raw)["session_token"]
            .as_str()
            .expect("session_token")
            .to_owned()
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: &str,
        extra_headers: &[(&str, &str)],
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\n",
            self.authority()
        );
        if !self.token.is_empty() {
            request.push_str(&format!("Authorization: Bearer {}\r\n", self.token));
        }
        // AETHER-LOCAL-IDENTITY-2A-R1: the session is required on bootstrap and
        // on every business route.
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

    /// Every file currently in the artifact root.
    fn stored_files(&self) -> Vec<PathBuf> {
        match std::fs::read_dir(&self.artifact_root) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .collect(),
            Err(_) => Vec::new(),
        }
    }


}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.shutdown();
        }
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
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
/*  E2E: a delivered file is really removed after its conversation is deleted  */
/* -------------------------------------------------------------------------- */

/// The whole chain: deliver a file, delete its conversation, let the loop's
/// cleanup tick run, and observe the file gone from disk.
///
/// This is the one test that proves the worker is wired end to end. It asserts on
/// the filesystem, not on a mock, because "the row said done" and "the bytes are
/// gone" are different facts and only the second one is the point.
#[test]
fn deleting_a_conversation_removes_its_delivered_file() {
    let harness = Harness::start("deliver-and-clean");

    // A real delivery: create a conversation, a task, a run attached to it, and
    // hand the run's result to the chat. That is the only path that writes bytes.
    let delivered = create_delivered_file(&harness);
    let before = harness.stored_files();
    assert!(
        before.iter().any(|path| path == &delivered.1),
        "the delivered file must exist before the delete: {before:?}"
    );

    // Delete the conversation. Its file is queued for cleanup, not removed inline.
    let body = json!({ "idempotency_key": "del-e2e", "request_id": "req-del-e2e" }).to_string();
    let (status, value) =
        harness.json_request("DELETE", &format!("/api/v1/conversations/{}", delivered.0), &body);
    assert_eq!(status, 200, "delete conversation: {value}");
    assert_eq!(
        value["queued_cleanups"].as_u64(),
        Some(1),
        "the file must be queued, not deleted inline: {value}"
    );

    // The cleanup tick runs on the loop's own schedule. Poll for the file rather
    // than sleeping a fixed time, so the test is not timing-dependent.
    wait_until("the artifact to be removed", Duration::from_secs(30), || {
        !delivered.1.exists()
    });

    let after = harness.stored_files();
    assert!(
        !after.iter().any(|path| path == &delivered.1),
        "the delivered file must be gone from disk: {after:?}"
    );
}

/// A file stored before any conversation existed must survive a delete.
#[test]
fn an_unrelated_file_survives_a_delete() {
    let harness = Harness::start("unrelated");

    // Something in the root that no queue row names.
    let stranger = harness.artifact_root.join("not-in-any-queue-00000000");
    std::fs::write(&stranger, b"must survive").expect("write stranger");

    let delivered = create_delivered_file(&harness);
    let body = json!({ "idempotency_key": "del-u", "request_id": "req-del-u" }).to_string();
    let (status, _) =
        harness.json_request("DELETE", &format!("/api/v1/conversations/{}", delivered.0), &body);
    assert_eq!(status, 200);
    wait_until("the queued file to be removed", Duration::from_secs(30), || {
        !delivered.1.exists()
    });

    assert!(
        stranger.exists(),
        "a file the queue never named must be untouched"
    );
}

/// The loop keeps serving while cleanup is pending, and the file still goes.
#[test]
fn the_host_stays_responsive_while_cleanup_is_pending() {
    let harness = Harness::start("responsive");
    let delivered = create_delivered_file(&harness);

    let body = json!({ "idempotency_key": "del-r", "request_id": "req-del-r" }).to_string();
    let (status, value) =
        harness.json_request("DELETE", &format!("/api/v1/conversations/{}", delivered.0), &body);
    assert_eq!(status, 200, "delete conversation: {value}");

    // The API answers while the cleanup is outstanding.
    let (health, _) = harness.json_request("GET", "/api/v1/health", "");
    assert_eq!(health, 200, "the Host must stay responsive");

    wait_until("the queued file to be removed", Duration::from_secs(30), || {
        !delivered.1.exists()
    });
}

/* -------------------------------------------------------------------------- */
/*  A real delivery, over HTTP                                                */
/* -------------------------------------------------------------------------- */

/// Create a conversation with one delivered file, returning `(conversation_id, path)`.
///
/// The delivery route requires an AgentRun attached to the conversation, so this
/// builds one through the real routes: create a Task, cancel it (a host may set a
/// terminal state), create the run, attach it, then deliver.
fn create_delivered_file(harness: &Harness) -> (String, PathBuf) {
    let conversation_id = format!(
        "conv-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos())
    );
    let body = json!({ "conversation_id": conversation_id, "title": "e2e" }).to_string();
    let (status, value) = harness.json_request("POST", "/api/v1/conversations", &body);
    assert_eq!(status, 201, "create conversation: {value}");

    // A Task, so there is a run to attach.
    let task_id = format!("t-{}", conversation_id);
    let body = json!({
        "task_id": task_id,
        "run_id": format!("{task_id}-run"),
        "agent_id": "agent-1",
        "title": "e2e task",
        "description": "",
        "idempotency_key": format!("k-{task_id}"),
        "request_id": format!("req-k-{task_id}"),
    })
    .to_string();
    let (status, value) = harness.json_request("POST", "/api/v1/tasks", &body);
    assert_eq!(status, 201, "create task: {value}");

    // Cancel the Task so the conversation can be deleted later: a conversation
    // that owns a non-terminal Task is refused, which is the rule under test
    // elsewhere. A host may set `cancelled`.
    let revision = {
        let (_, value) = harness.json_request("GET", &format!("/api/v1/tasks/{task_id}"), "");
        value["revision"].as_u64().expect("revision")
    };
    let body = json!({
        "expected_revision": revision,
        "idempotency_key": format!("cancel-{task_id}"),
        "request_id": format!("req-cancel-{task_id}"),
    })
    .to_string();
    let (status, value) = harness.json_request("POST", &format!("/api/v1/tasks/{task_id}/cancel"), &body);
    assert_eq!(status, 200, "cancel task: {value}");

    // An agent run for that Task.
    let run_id = format!("{task_id}-run2");
    let body = json!({ "agent_run_id": run_id, "metadata_json": "{}" }).to_string();
    let (status, value) = harness.json_request("POST", &format!("/api/v1/tasks/{task_id}/agent-runs"), &body);
    assert_eq!(status, 201, "create run: {value}");

    // Attach it to the conversation: `POST /api/v1/agent-runs/{id}/attach`.
    let body = json!({ "conversation_id": conversation_id }).to_string();
    let (status, value) =
        harness.json_request("POST", &format!("/api/v1/agent-runs/{run_id}/attach"), &body);
    assert_eq!(status, 200, "attach run: {value}");

    // Deliver one file through the run.
    let payload = base64_encode(b"the delivered bytes");
    let body = json!({
        "agent_run_id": run_id,
        "message_id": format!("m-{run_id}"),
        "content": "here is your file",
        "artifacts": [{
            "filename": "note.txt",
            "media_type": "text/plain",
            "content_base64": payload,
        }],
    })
    .to_string();
    let (status, value) =
        harness.json_request("POST", &format!("/api/v1/conversations/{conversation_id}/deliver"), &body);
    assert_eq!(status, 200, "deliver: {value}");

    // The delivery names the file it wrote. Any file the root already held (one
    // test seeds a stranger on purpose) is not part of this delivery, so the
    // newest entry is the one just written.
    let mut files = harness.stored_files();
    files.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    });
    let newest = files.pop().expect("a delivered file");
    (conversation_id, newest)
}

/* -------------------------------------------------------------------------- */
/*  Polling                                                                   */
/* -------------------------------------------------------------------------- */

/// Wait for a predicate, polling rather than sleeping a fixed period.
fn wait_until(label: &str, limit: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Keep the unused-field warning honest: the root is what the Host writes into.
#[allow(dead_code)]
fn artifact_root_of(harness: &Harness) -> &Path {
    &harness.artifact_root
}
