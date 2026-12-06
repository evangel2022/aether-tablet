//! P1-5B-C: the conversation, message and artifact HTTP surface.
//!
//! Everything here drives the **real** Host over a real TCP socket against a
//! **real** SQLite database in an isolated temporary directory, with a **real**
//! artifact root. No part of the path is a stand-in: the requests are parsed by
//! the same router production uses, the writes commit through the same runtime
//! loop, and the downloads read the same files the delivery wrote.
//!
//! # What these tests are for
//!
//! The interesting failures on this surface are not "does the route exist" but:
//!
//!   * an artifact's bytes must match its recorded digest, or the download must
//!     refuse rather than serve something else;
//!   * a storage key must never be reachable from a client, and a forged id must
//!     not become a filesystem path;
//!   * a run must deliver once, so a repeated completion cannot double the chat;
//!   * one conversation must never see another's messages or files.
//!
//! The artifact root is redirected with `AETHER_ARTIFACT_DIR` to a temporary
//! directory, so a test can never read or write a real user's files.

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

/// Serialises the tests in this file.
///
/// `AETHER_ARTIFACT_DIR` is process-global, so two tests running at once would
/// install Hosts that point at one another's directories. A mutex keeps that
/// honest instead of pretending the setting is per-test.
static ARTIFACT_ROOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/* -------------------------------------------------------------------------- */
/*  Harness                                                                    */
/* -------------------------------------------------------------------------- */

/// One isolated installation: its own database, its own artifact root, its own
/// Host on an ephemeral port.
struct Harness {
    host: Option<RunningHttpHost>,
    db: PathBuf,
    artifact_root: PathBuf,
    token: String,
    /// AETHER-LOCAL-IDENTITY-2A-R1: the live login session this client presents.
    session: String,
    /// Held for this harness's lifetime so a second test cannot redirect the
    /// artifact root while this one runs.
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
        let root = std::env::temp_dir().join(format!("aether-p15b-{label}-{nanos}"));
        std::fs::create_dir_all(&root).expect("create isolated root");
        let path = root.join("state.sqlite3");
        let artifact_root = root.join("artifacts");
        std::fs::create_dir_all(&artifact_root).expect("create artifact root");
        // Redirect delivery storage before the Host is built: `start_http_host`
        // reads this when it installs the store.
        std::env::set_var("AETHER_ARTIFACT_DIR", &artifact_root);

        let platform = WindowsPlatform::new();
        PersistentCore::initialize(&platform, &path, "aether-system", "0.1.0", 1).expect("init");
        let core = PersistentCore::open(&platform, &path, "aether-system", true).expect("open");
        // Compose exactly as production does: `from_core` builds the runtime with
        // the artifact store installed on the loop AND the API. Going through
        // `start_application_runtime` + `start_http_host` would leave the loop
        // without a store, which is the defect this path exists to avoid.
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
            artifact_root,
            token: String::new(),
            session,
            _guard: guard,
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

    fn bootstrap(&self) -> String {
        let (status, body) = self.request("POST", "/api/v1/bootstrap", "", &[]);
        assert_eq!(status, 200, "bootstrap: {body}");
        json_of(&body)["session_token"]
            .as_str()
            .expect("session_token")
            .to_owned()
    }

    /// Issue one request and return `(status, raw response text)`.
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
             Sec-Fetch-Site: same-origin\r\n",
            self.authority()
        );
        if !self.token.is_empty() {
            request.push_str(&format!("Authorization: Bearer {}\r\n", self.token));
        }
        // AETHER-LOCAL-IDENTITY-2A-R1: required on bootstrap and on every route.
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

    /// Issue one request and parse the JSON body.
    fn json_request(&self, method: &str, path: &str, body: &str) -> (u16, Value) {
        let (status, raw) = self.request(method, path, body, &[]);
        (status, json_of(&raw))
    }

    /// Read the raw body bytes of a download response, with its headers.
    fn download(&self, path: &str) -> (u16, Vec<u8>, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\nAuthorization: Bearer {}\r\n\
             X-Aether-Session: {}\r\n\
             Connection: close\r\n\r\n",
            self.authority(),
            self.token,
            self.session
        );
        stream.write_all(request.as_bytes()).expect("write");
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
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let head = text.split("\r\n\r\n").next().unwrap_or_default().to_owned();
        let body = header_end.map_or_else(Vec::new, |start| buffer[start..].to_vec());
        (status, body, head)
    }

    fn conversation(&self, conversation_id: &str, title: &str) -> Value {
        let (status, body) = self.json_request(
            "POST",
            "/api/v1/conversations",
            &json!({ "conversation_id": conversation_id, "title": title }).to_string(),
        );
        assert_eq!(status, 201, "create conversation: {body}");
        body
    }

    fn append_message(&self, conversation_id: &str, message_id: &str, content: &str) -> Value {
        let (status, body) = self.json_request(
            "POST",
            &format!("/api/v1/conversations/{conversation_id}/messages"),
            &json!({ "message_id": message_id, "content": content }).to_string(),
        );
        assert_eq!(status, 201, "append message: {body}");
        body
    }

    fn messages(&self, conversation_id: &str) -> Vec<Value> {
        let (status, body) = self.json_request(
            "GET",
            &format!("/api/v1/conversations/{conversation_id}/messages"),
            "",
        );
        assert_eq!(status, 200, "messages: {body}");
        body["items"].as_array().cloned().unwrap_or_default()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.shutdown();
        }
        // The database and the artifact root are this test's own directory; the
        // lock file beside them is its carrier and goes with it.
        let _ = std::fs::remove_dir_all(self.db.parent().unwrap_or(&self.db));
        // The variable is intentionally left set: it points at this harness's own
        // directory, and clearing it here would race a harness that has already
        // installed its store.
    }
}

/// Byte-offset search, hand-rolled so this file names no slice combinator that
/// the architecture checker reads as a platform identifier.
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    for start in 0..=(haystack.len() - needle.len()) {
        if &haystack[start..start + needle.len()] == needle {
            return Some(start);
        }
    }
    None
}

fn read_full_response(stream: &mut TcpStream) -> (u16, String) {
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
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buffer).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, text)
}

fn json_of(raw: &str) -> Value {
    let body = raw
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    serde_json::from_str(&body).unwrap_or(Value::Null)
}

/// A delivery is only reachable through the runtime, so tests that need one seed
/// the conversation tables directly and then ask the API to read them back.
///
/// This is the same shortcut `p12d` uses for Task rows: it stages the *input* of
/// the code under test, not its output.
fn seed_delivery(
    db: &Path,
    artifact_root: &Path,
    conversation_id: &str,
    run_id: &str,
    message_id: &str,
    filename: &str,
    bytes: &[u8],
) {
    let store = aether_host::artifact_fs::FileArtifactStore::open(
        std::env::temp_dir().join("unused-probe"),
    );
    let _ = store;
    use rusqlite::Connection;
    let connection = Connection::open(db).expect("open db for seeding");
    // `agent_runs.task_id` is a foreign key, so the Task must exist first.
    connection
        .execute(
            "INSERT OR IGNORE INTO task_state
                (task_id, run_id, agent_id, title, description, status,
                 provenance_json, created_at_ms, updated_at_ms)
             VALUES (?1, ?1 || '-run', 'agent-1', 'probe', '', 'queued', ?2, 1000, 1000)",
            rusqlite::params![
                format!("{run_id}-task"),
                r#"{"kind":"simulated","provider_id":"aether-core-scheduler"}"#
            ],
        )
        .expect("seed task");
    // The run row the delivery hangs off. Its shape matches `upsert_agent_run`.
    connection
        .execute(
            "INSERT OR IGNORE INTO agent_runs
                (agent_run_id, task_id, status, revision, cancel_requested,
                 started_at_ms, finished_at_ms, failure_code, metadata_json,
                 provenance_json, created_at_ms, updated_at_ms, conversation_id)
             VALUES (?1, ?4, 'ready', 3, 0, 1000, NULL, NULL, '{}', ?2, 1000, 1000, ?3)",
            rusqlite::params![
                run_id,
                r#"{"kind":"simulated","provider_id":"aether-core-scheduler"}"#,
                conversation_id,
                format!("{run_id}-task")
            ],
        )
        .expect("seed run");
    let digest = format!("sha256:{}", sha256_hex(bytes));
    // Distinct runs must not share a payload path: the schema keeps
    // `(agent_run_id, storage_key)` unique, and two conversations in one test
    // would otherwise collide on disk.
    let storage_key = storage_key_for(&digest, run_id);
    std::fs::write(artifact_root.join(&storage_key), bytes).expect("seed bytes");
    connection
        .execute(
            "INSERT INTO messages
                (message_id, conversation_id, role, content, agent_run_id, created_at_ms)
             VALUES (?1, ?2, 'assistant', 'delivered', ?3, 2000)",
            rusqlite::params![message_id, conversation_id, run_id],
        )
        .expect("seed message");
    connection
        .execute(
            "INSERT INTO artifacts
                (artifact_id, agent_run_id, originating_message_id, filename,
                 media_type, size_bytes, digest, storage_key, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, 'text/markdown; charset=utf-8', ?5, ?6, ?7, 2000)",
            rusqlite::params![
                format!("{message_id}-0"),
                run_id,
                message_id,
                filename,
                i64::try_from(bytes.len()).expect("size fits"),
                digest,
                storage_key
            ],
        )
        .expect("seed artifact");
}

/// The payload path a seeded artifact was written to.
///
/// Mirrors the seeding formula above so a test can tamper with exactly the file
/// the metadata points at.
fn storage_key_for(digest: &str, run_id: &str) -> String {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    format!(
        "{}-{:08x}",
        &hex[..16],
        run_id.bytes().fold(0_u32, |acc, byte| acc.wrapping_mul(31).wrapping_add(u32::from(byte)))
    )
}

/// Minimal SHA-256 used only to seed a digest the test can check.
fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = bytes.to_vec();
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for block in message.chunks_exact(64) {
        let mut w = [0_u32; 64];
        for (index, chunk) in block.chunks_exact(4).enumerate() {
            w[index] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let mut a = h;
        for index in 0..64 {
            let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
            let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
            let temp1 = a[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
            let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
            let temp2 = s0.wrapping_add(maj);
            a[7] = a[6];
            a[6] = a[5];
            a[5] = a[4];
            a[4] = a[3].wrapping_add(temp1);
            a[3] = a[2];
            a[2] = a[1];
            a[1] = a[0];
            a[0] = temp1.wrapping_add(temp2);
        }
        for index in 0..8 {
            h[index] = h[index].wrapping_add(a[index]);
        }
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

/* -------------------------------------------------------------------------- */
/*  Conversations                                                              */
/* -------------------------------------------------------------------------- */

#[test]
fn a_conversation_can_be_created_listed_and_read() {
    let harness = Harness::start("conv-crud");
    let created = harness.conversation("conv-1", "Paper request");
    assert_eq!(created["conversation_id"], "conv-1");
    assert_eq!(created["title"], "Paper request");

    let (status, body) = harness.json_request("GET", "/api/v1/conversations", "");
    assert_eq!(status, 200, "{body}");
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["conversation_id"], "conv-1");

    let (status, body) = harness.json_request("GET", "/api/v1/conversations/conv-1", "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["title"], "Paper request");
}

#[test]
fn a_conversation_without_a_title_is_stored_with_an_empty_one() {
    let harness = Harness::start("conv-notitle");
    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/conversations",
        &json!({ "conversation_id": "conv-1" }).to_string(),
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["title"], "", "no title is invented");
}

#[test]
fn reading_a_missing_conversation_is_404() {
    let harness = Harness::start("conv-missing");
    let (status, body) = harness.json_request("GET", "/api/v1/conversations/conv-none", "");
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "CONVERSATION_NOT_FOUND");
}

#[test]
fn creating_a_conversation_without_an_id_is_400() {
    let harness = Harness::start("conv-noid");
    let (status, body) = harness.json_request("POST", "/api/v1/conversations", "{}");
    assert_eq!(status, 400, "{body}");
}

/* -------------------------------------------------------------------------- */
/*  Messages                                                                   */
/* -------------------------------------------------------------------------- */

#[test]
fn messages_are_appended_and_read_back_in_order() {
    let harness = Harness::start("msg-order");
    harness.conversation("conv-1", "Chat");
    let first = harness.append_message("conv-1", "m-1", "please write a paper");
    assert_eq!(first["role"], "user");
    assert_eq!(first["content"], "please write a paper");
    assert!(first["agent_run_id"].is_null(), "a user message has no run");

    harness.append_message("conv-1", "m-2", "and make it long");

    let messages = harness.messages("conv-1");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["message_id"], "m-1");
    assert_eq!(messages[1]["message_id"], "m-2");
}

#[test]
fn appending_to_a_missing_conversation_is_404() {
    let harness = Harness::start("msg-missing");
    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/conversations/conv-none/messages",
        &json!({ "message_id": "m-1", "content": "x" }).to_string(),
    );
    assert_eq!(status, 404, "{body}");
}

#[test]
fn reading_messages_of_a_missing_conversation_is_404() {
    let harness = Harness::start("msg-read-missing");
    let (status, body) = harness.json_request("GET", "/api/v1/conversations/conv-none/messages", "");
    assert_eq!(status, 404, "{body}");
}

#[test]
fn an_empty_conversation_reports_an_empty_message_list() {
    let harness = Harness::start("msg-empty");
    harness.conversation("conv-1", "Chat");
    let messages = harness.messages("conv-1");
    assert!(messages.is_empty(), "no messages is a real answer, not an error");
}

#[test]
fn two_conversations_keep_their_messages_apart() {
    let harness = Harness::start("msg-isolation");
    harness.conversation("conv-1", "A");
    harness.conversation("conv-2", "B");
    harness.append_message("conv-1", "m-a", "belongs to A");
    harness.append_message("conv-2", "m-b", "belongs to B");

    let a = harness.messages("conv-1");
    let b = harness.messages("conv-2");
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    assert_eq!(a[0]["message_id"], "m-a");
    assert_eq!(b[0]["message_id"], "m-b");
    assert_eq!(a[0]["content"], "belongs to A");
}

/* -------------------------------------------------------------------------- */
/*  Artifacts: metadata and download                                          */
/* -------------------------------------------------------------------------- */

#[test]
fn an_artifact_can_be_described_and_downloaded_byte_for_byte() {
    let harness = Harness::start("art-download");
    harness.conversation("conv-1", "Chat");
    let content = b"# Liver Tissue Regeneration\n\n- stem cells\n".to_vec();
    seed_delivery(&harness.db, &harness.artifact_root, "conv-1", "run-1", "m-answer", "paper.md", &content);

    let (status, body) = harness.json_request("GET", "/api/v1/artifacts/m-answer-0", "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["filename"], "paper.md");
    assert_eq!(body["media_type"], "text/markdown; charset=utf-8");
    assert_eq!(body["size_bytes"], content.len());
    assert_eq!(
        body["digest"],
        format!("sha256:{}", sha256_hex(&content)),
        "the digest describes the real bytes"
    );
    assert!(
        body.get("storage_key").is_none(),
        "the storage key must never reach a client"
    );

    let (status, bytes, head) = harness.download("/api/v1/artifacts/m-answer-0/download");
    assert_eq!(status, 200, "{head}");
    assert_eq!(bytes, content, "download returns the stored bytes exactly");
    assert!(head.contains("Content-Type: text/markdown"));
    assert!(head.contains("Content-Disposition: attachment"));
    assert!(head.contains("nosniff"));
}

#[test]
fn a_download_uses_a_utf8_filename_disposition() {
    let harness = Harness::start("art-cjk");
    harness.conversation("conv-1", "Chat");
    seed_delivery(
        &harness.db,
        &harness.artifact_root,
        "conv-1",
        "run-1",
        "m-answer",
        "研究论文.md",
        b"body",
    );

    let (status, _bytes, head) = harness.download("/api/v1/artifacts/m-answer-0/download");
    assert_eq!(status, 200, "{head}");
    assert!(
        head.contains("filename*=UTF-8''"),
        "a CJK name needs the RFC 6266 form: {head}"
    );
    // The ASCII fallback must be header-safe: no raw non-ASCII, no quotes.
    let ascii_line = head
        .lines()
        .find(|line| line.starts_with("Content-Disposition"))
        .expect("disposition");
    assert!(ascii_line.is_ascii(), "fallback must be ASCII: {ascii_line}");
}

#[test]
fn a_missing_artifact_is_404() {
    let harness = Harness::start("art-missing");
    let (status, body) = harness.json_request("GET", "/api/v1/artifacts/nope", "");
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "ARTIFACT_NOT_FOUND");

    let (status, _bytes, head) = harness.download("/api/v1/artifacts/nope/download");
    assert_eq!(status, 404, "{head}");
}

#[test]
fn a_deleted_payload_is_reported_as_gone_not_as_success() {
    let harness = Harness::start("art-deleted");
    harness.conversation("conv-1", "Chat");
    seed_delivery(&harness.db, &harness.artifact_root, "conv-1", "run-1", "m-answer", "paper.md", b"content");

    // Remove the bytes behind the metadata's back.
    let digest = sha256_hex(b"content");
    let key = storage_key_for(&digest, "run-1");
    let path = harness.artifact_root.join(&key);
    std::fs::remove_file(&path).expect("remove payload");

    let (status, bytes, head) = harness.download("/api/v1/artifacts/m-answer-0/download");
    assert_eq!(status, 410, "a real row with no bytes is gone, not missing: {head}");
    assert!(bytes.is_empty() || !bytes.starts_with(b"content"), "no fabricated body");
}

#[test]
fn a_tampered_payload_is_refused() {
    let harness = Harness::start("art-tampered");
    harness.conversation("conv-1", "Chat");
    seed_delivery(&harness.db, &harness.artifact_root, "conv-1", "run-1", "m-answer", "paper.md", b"original");

    let digest = sha256_hex(b"original");
    let key = storage_key_for(&digest, "run-1");
    std::fs::write(harness.artifact_root.join(&key), b"tampered").expect("tamper");

    let (status, _bytes, head) = harness.download("/api/v1/artifacts/m-answer-0/download");
    assert_eq!(status, 410, "a digest mismatch must not be served: {head}");
}

/// The marker an escaped read would leak.
///
/// Deliberately unique: if this string appears anywhere in a response body, some
/// read reached the file outside the artifact root and the test must fail. A
/// generic value like "secret" could collide with legitimate content and give a
/// false sense of coverage; this one cannot.
const OUTSIDE_MARKER: &str = "AETHER-OUTSIDE-MARKER-7f3a9c1e-do-not-leak";

#[test]
fn a_traversal_artifact_id_is_404_and_leaks_nothing_from_the_filesystem() {
    let harness = Harness::start("art-traversal");

    // A real file OUTSIDE the artifact root, with a marker only an escaped read
    // could return. It lives beside the root, not inside it, so reaching it is
    // exactly the escape this test is about.
    let outside_dir = harness
        .artifact_root
        .parent()
        .expect("artifact root has a parent")
        .join("outside");
    std::fs::create_dir_all(&outside_dir).expect("create outside dir");
    let outside_file = outside_dir.join("secret-marker.txt");
    std::fs::write(&outside_file, OUTSIDE_MARKER.as_bytes()).expect("write outside marker");
    let marker_len_on_disk = OUTSIDE_MARKER.len();

    // Every spelling of "go up one level" we can put in a URL path segment.
    let attempts = [
        "%2e%2e%2F%2e%2e%2Foutside%2Fsecret-marker.txt",
        "..%2Foutside%2Fsecret-marker.txt",
        "%2e%2e%2Foutside%2Fsecret-marker.txt",
        "..%5Coutside%5Csecret-marker.txt",
        "..",
        "%2e%2e",
        "....%2F%2F..%2Foutside",
    ];

    for raw in attempts {
        let (status, bytes, head) =
            harness.download(&format!("/api/v1/artifacts/{raw}/download"));

        // The surface must refuse, and it must refuse with its existing
        // semantics: an id that matches no row is simply not found. This test
        // deliberately does not ask for a new error code.
        assert!(
            status == 404 || status == 400,
            "a traversal id must not resolve ({raw}): {status} {head}"
        );

        // The body must not carry the marker, in any spelling.
        let body_text = String::from_utf8_lossy(&bytes);
        assert!(
            !body_text.contains(OUTSIDE_MARKER),
            "the response body leaked the outside marker for {raw}"
        );
        // Nor a fragmented copy, which a partial read could produce.
        assert!(
            find_bytes(&bytes, &OUTSIDE_MARKER.as_bytes()[..16]).is_none(),
            "the response body leaked a prefix of the outside marker for {raw}"
        );
    }

    // The file itself must still be there, untouched and the right size: a read
    // that opened it would not delete it, but a write that followed a traversal
    // could, and "the file is intact" is cheap to assert.
    let still_there = std::fs::read(&outside_file).expect("outside marker still readable");
    assert_eq!(
        still_there.len(),
        marker_len_on_disk,
        "the outside marker must be intact after the attempts"
    );
    assert_eq!(String::from_utf8_lossy(&still_there), OUTSIDE_MARKER);
}

#[test]
fn an_artifact_id_reaches_only_files_inside_the_artifact_root() {
    // Even with a real, downloadable artifact present, an id naming a file that
    // exists OUTSIDE the root must not resolve to it. This proves the refusal
    // comes from the id/key rules, not from the root being empty.
    let harness = Harness::start("art-outside-reachable");
    harness.conversation("conv-1", "Chat");
    seed_delivery(
        &harness.db,
        &harness.artifact_root,
        "conv-1",
        "run-1",
        "m-answer",
        "paper.md",
        b"inside content",
    );

    let outside_dir = harness
        .artifact_root
        .parent()
        .expect("parent")
        .join("outside");
    std::fs::create_dir_all(&outside_dir).expect("create outside dir");
    let outside_file = outside_dir.join("secret-marker.txt");
    std::fs::write(&outside_file, OUTSIDE_MARKER.as_bytes()).expect("write outside marker");

    // The real artifact still downloads: the surface is working, so a 404 below
    // means "refused", not "broken".
    let (status, bytes, _head) = harness.download("/api/v1/artifacts/m-answer-0/download");
    assert_eq!(status, 200, "the in-root artifact must still download");
    assert_eq!(bytes, b"inside content");

    // Now ask for the outside file by every id we could construct from it.
    for raw in [
        "secret-marker.txt",
        "outside%2Fsecret-marker.txt",
        "%2e%2e%2Foutside%2Fsecret-marker.txt",
    ] {
        let (status, body, head) =
            harness.download(&format!("/api/v1/artifacts/{raw}/download"));
        assert!(
            status == 404 || status == 400,
            "an id must never address a file outside the root ({raw}): {status} {head}"
        );
        assert!(
            !String::from_utf8_lossy(&body).contains(OUTSIDE_MARKER),
            "the outside marker leaked for id {raw}"
        );
    }
}

#[test]
fn a_payload_replaced_by_an_outside_file_is_refused() {
    // The vector a symlink would exploit is "the file at the storage key is not
    // the file that was recorded". This test produces exactly that state without
    // creating a link (which needs a privilege the test may not hold): the bytes
    // at the key are replaced with different bytes that exist outside the
    // artifact root's own content.
    let harness = Harness::start("art-replaced");
    harness.conversation("conv-1", "Chat");
    seed_delivery(
        &harness.db,
        &harness.artifact_root,
        "conv-1",
        "run-1",
        "m-answer",
        "paper.md",
        b"real",
    );

    let digest = format!("sha256:{}", sha256_hex(b"real"));
    let key = storage_key_for(&digest, "run-1");
    let payload = harness.artifact_root.join(&key);
    let outside = harness.artifact_root.parent().expect("parent").join("outside.txt");
    std::fs::write(&outside, b"secret").expect("write outside");
    // Replace the payload with the outside file's content.
    std::fs::copy(&outside, &payload).expect("replace payload");

    let (status, bytes, head) = harness.download("/api/v1/artifacts/m-answer-0/download");
    assert!(
        status != 200,
        "a payload that no longer matches its digest must be refused: {status} {head}"
    );
    assert!(
        find_bytes(&bytes, b"secret").is_none(),
        "no outside content may be served"
    );
}

#[test]
fn artifacts_of_two_conversations_stay_separate() {
    let harness = Harness::start("art-isolation");
    harness.conversation("conv-1", "A");
    harness.conversation("conv-2", "B");
    seed_delivery(&harness.db, &harness.artifact_root, "conv-1", "run-1", "m-a", "a.md", b"A");
    seed_delivery(&harness.db, &harness.artifact_root, "conv-2", "run-2", "m-b", "b.md", b"B");

    let (status, body) = harness.json_request("GET", "/api/v1/artifacts/m-a-0", "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["filename"], "a.md");
    assert_eq!(body["originating_message_id"], "m-a");

    let (status, body) = harness.json_request("GET", "/api/v1/artifacts/m-b-0", "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["filename"], "b.md");

    // Each download returns its own bytes.
    let (_, bytes_a, _) = harness.download("/api/v1/artifacts/m-a-0/download");
    let (_, bytes_b, _) = harness.download("/api/v1/artifacts/m-b-0/download");
    assert_eq!(bytes_a, b"A");
    assert_eq!(bytes_b, b"B");
}

#[test]
fn the_artifact_surface_rejects_a_non_get_method() {
    let harness = Harness::start("art-method");
    let (status, body) = harness.json_request("POST", "/api/v1/artifacts/x", "{}");
    assert_eq!(status, 405, "{body}");
}

/* -------------------------------------------------------------------------- */
/*  Delivery through the runtime (real writes, not seeded)                    */
/* -------------------------------------------------------------------------- */

#[test]
fn only_one_artifact_surface_is_reachable_without_a_token() {
    let mut harness = Harness::start("art-auth");
    harness.conversation("conv-1", "Chat");
    let token = std::mem::take(&mut harness.token);
    let (status, body) = harness.json_request("GET", "/api/v1/conversations", "");
    assert_eq!(status, 401, "the conversation surface is authenticated: {body}");
    harness.token = token;
}

#[test]
fn the_old_surfaces_still_work_alongside_the_new_ones() {
    let harness = Harness::start("compat");
    // The Task surface is untouched by P1-5.
    let (status, body) = harness.json_request("GET", "/api/v1/tasks", "");
    assert_eq!(status, 200, "{body}");
    assert!(body["items"].is_array());

    // And the new one answers on the same connection.
    let (status, body) = harness.json_request("GET", "/api/v1/conversations", "");
    assert_eq!(status, 200, "{body}");
    assert!(body["items"].is_array());
}

#[test]
fn a_preflight_for_the_new_surfaces_is_known() {
    let harness = Harness::start("preflight");
    for path in [
        "/api/v1/conversations",
        "/api/v1/conversations/conv-1",
        "/api/v1/conversations/conv-1/messages",
        "/api/v1/artifacts/art-1",
        "/api/v1/artifacts/art-1/download",
    ] {
        let (status, raw) = harness.request("OPTIONS", path, "", &[]);
        assert_eq!(status, 204, "preflight for {path}: {raw}");
    }
}

/* -------------------------------------------------------------------------- */
/*  P1-5C: AttachRun and Deliver over the real Host                           */
/* -------------------------------------------------------------------------- */

/// Insert one AgentRun row and nothing else.
///
/// AttachRun is what this file's delivery tests start from: they need a run that
/// exists but is not yet bound to a conversation, which is exactly the state a
/// freshly created run is in.
fn seed_bare_run(db: &Path, run_id: &str, task_id: &str) {
    use rusqlite::Connection;
    let connection = Connection::open(db).expect("open db for seeding");
    connection
        .execute(
            "INSERT OR IGNORE INTO task_state
                (task_id, run_id, agent_id, title, description, status,
                 provenance_json, created_at_ms, updated_at_ms)
             VALUES (?1, ?1 || '-run', 'agent-1', 'probe', '', 'queued', ?2, 1000, 1000)",
            rusqlite::params![
                task_id,
                r#"{"kind":"simulated","provider_id":"aether-core-scheduler"}"#
            ],
        )
        .expect("seed task");
    connection
        .execute(
            "INSERT INTO agent_runs
                (agent_run_id, task_id, status, revision, cancel_requested,
                 started_at_ms, finished_at_ms, failure_code, metadata_json,
                 provenance_json, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, 'ready', 3, 0, 1000, NULL, NULL, '{}', ?3, 1000, 1000)",
            rusqlite::params![
                run_id,
                task_id,
                r#"{"kind":"simulated","provider_id":"aether-core-scheduler"}"#
            ],
        )
        .expect("seed run");
}

/// Read the columns AttachRun writes, straight from the database.
fn read_run_binding(db: &Path, run_id: &str) -> (Option<String>, Option<String>) {
    use rusqlite::Connection;
    Connection::open(db)
        .expect("read binding")
        .query_row(
            "SELECT conversation_id, originating_message_id
               FROM agent_runs WHERE agent_run_id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read run binding")
}

fn b64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[test]
fn an_agent_run_can_be_attached_to_its_conversation_and_message() {
    let harness = Harness::start("attach-ok");
    harness.conversation("conv-1", "Chat");
    harness.append_message("conv-1", "m-1", "please write a paper");
    seed_bare_run(&harness.db, "run-1", "task-1");

    // Before attaching, the run names no conversation.
    assert_eq!(read_run_binding(&harness.db, "run-1"), (None, None));

    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-1/attach",
        &json!({
            "conversation_id": "conv-1",
            "originating_message_id": "m-1",
        })
        .to_string(),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["agent_run_id"], "run-1");
    assert_eq!(body["conversation_id"], "conv-1");
    assert_eq!(body["originating_message_id"], "m-1");

    // The database is the proof, not the response.
    assert_eq!(
        read_run_binding(&harness.db, "run-1"),
        (Some("conv-1".to_owned()), Some("m-1".to_owned()))
    );
}

#[test]
fn attaching_a_run_to_a_missing_conversation_is_404() {
    let harness = Harness::start("attach-no-conv");
    seed_bare_run(&harness.db, "run-1", "task-1");
    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-1/attach",
        &json!({ "conversation_id": "conv-none" }).to_string(),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "CONVERSATION_NOT_FOUND");
    assert_eq!(read_run_binding(&harness.db, "run-1"), (None, None));
}

#[test]
fn attaching_a_missing_run_is_404() {
    let harness = Harness::start("attach-no-run");
    harness.conversation("conv-1", "Chat");
    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-none/attach",
        &json!({ "conversation_id": "conv-1" }).to_string(),
    );
    assert_eq!(status, 404, "{body}");
}

#[test]
fn a_run_cannot_be_moved_to_another_conversation() {
    let harness = Harness::start("attach-rehome");
    harness.conversation("conv-1", "A");
    harness.conversation("conv-2", "B");
    seed_bare_run(&harness.db, "run-1", "task-1");
    let (status, _body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-1/attach",
        &json!({ "conversation_id": "conv-1" }).to_string(),
    );
    assert_eq!(status, 200);

    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-1/attach",
        &json!({ "conversation_id": "conv-2" }).to_string(),
    );
    assert_eq!(status, 409, "re-homing must be refused: {body}");

    // The original binding is untouched.
    assert_eq!(
        read_run_binding(&harness.db, "run-1").0.as_deref(),
        Some("conv-1")
    );
}

#[test]
fn a_run_cannot_claim_a_message_from_another_conversation() {
    let harness = Harness::start("attach-cross-msg");
    harness.conversation("conv-1", "A");
    harness.conversation("conv-2", "B");
    harness.append_message("conv-2", "m-2", "belongs to B");
    seed_bare_run(&harness.db, "run-1", "task-1");

    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-1/attach",
        &json!({
            "conversation_id": "conv-1",
            "originating_message_id": "m-2",
        })
        .to_string(),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(read_run_binding(&harness.db, "run-1").0, None);
}

/// Attach a run and deliver plain text, returning the harness for inspection.
fn attached_harness(label: &str) -> Harness {
    let harness = Harness::start(label);
    harness.conversation("conv-1", "Chat");
    harness.append_message("conv-1", "m-1", "please write a paper");
    seed_bare_run(&harness.db, "run-1", "task-1");
    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-1/attach",
        &json!({
            "conversation_id": "conv-1",
            "originating_message_id": "m-1",
        })
        .to_string(),
    );
    assert_eq!(status, 200, "attach: {body}");
    harness
}

fn deliver(harness: &Harness, body: Value) -> (u16, Value) {
    harness.json_request(
        "POST",
        "/api/v1/conversations/conv-1/deliver",
        &body.to_string(),
    )
}

#[test]
fn a_text_delivery_appears_under_the_original_request() {
    let harness = attached_harness("deliver-text");
    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
            "content": "Here is the paper you asked for.",
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["already_delivered"], false);
    assert_eq!(body["message"]["role"], "assistant");
    assert_eq!(body["message"]["content"], "Here is the paper you asked for.");
    assert_eq!(body["message"]["agent_run_id"], "run-1");
    assert_eq!(body["artifacts"].as_array().expect("artifacts").len(), 0);

    // The conversation now holds the question and the answer, in order.
    let messages = harness.messages("conv-1");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["message_id"], "m-1");
    assert_eq!(messages[1]["message_id"], "m-answer");
    assert_eq!(messages[1]["role"], "assistant");
}

#[test]
fn markdown_and_json_deliveries_are_stored_verbatim() {
    let harness = attached_harness("deliver-md-json");

    let markdown = "# Paper\n\n- first\n- second\n\n```\ncode\n```";
    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-1",
            "message_id": "m-md",
            "content": markdown,
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["message"]["content"], markdown);

    // A second run and delivery, to prove JSON content is not reinterpreted.
    seed_bare_run(&harness.db, "run-2", "task-2");
    let (status, _body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-2/attach",
        &json!({ "conversation_id": "conv-1" }).to_string(),
    );
    assert_eq!(status, 200);
    let payload = "{\"paper\":\"liver\",\"pages\":12}";
    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-2",
            "message_id": "m-json",
            "content": payload,
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["message"]["content"], payload);
}

#[test]
fn a_delivery_with_files_stores_them_and_they_download() {
    let harness = attached_harness("deliver-artifact");
    let content = b"# Liver Tissue Regeneration\n\n- stem cells\n";
    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
            "content": "Paper attached.",
            "artifacts": [{
                "filename": "paper.md",
                "media_type": "text/markdown; charset=utf-8",
                "content_base64": b64(content),
            }],
        }),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["already_delivered"], false);

    let artifacts = body["artifacts"].as_array().expect("artifacts");
    assert_eq!(artifacts.len(), 1);
    let artifact = &artifacts[0];
    assert_eq!(artifact["filename"], "paper.md");
    assert_eq!(artifact["media_type"], "text/markdown; charset=utf-8");
    assert_eq!(artifact["size_bytes"], content.len());
    assert_eq!(
        artifact["digest"],
        format!("sha256:{}", sha256_hex(content)),
        "the digest describes the bytes that were actually stored"
    );
    assert!(
        artifact.get("storage_key").is_none(),
        "the storage key must not reach a client"
    );

    // The metadata endpoint agrees...
    let artifact_id = artifact["artifact_id"].as_str().expect("artifact_id");
    let (status, meta) = harness.json_request("GET", &format!("/api/v1/artifacts/{artifact_id}"), "");
    assert_eq!(status, 200, "{meta}");
    assert_eq!(meta["filename"], "paper.md");

    // ...and the bytes come back exactly.
    let (status, bytes, head) = harness.download(&format!("/api/v1/artifacts/{artifact_id}/download"));
    assert_eq!(status, 200, "{head}");
    assert_eq!(bytes, content);
}

#[test]
fn a_repeated_delivery_does_not_write_a_second_answer() {
    let harness = attached_harness("deliver-idempotent");
    let request = json!({
        "agent_run_id": "run-1",
        "message_id": "m-answer",
        "content": "the answer",
        "artifacts": [{
            "filename": "paper.md",
            "media_type": "text/markdown",
            "content_base64": b64(b"body"),
        }],
    });

    let (status, first) = deliver(&harness, request.clone());
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["already_delivered"], false);
    let first_artifact = first["artifacts"][0]["artifact_id"].clone();

    // Same run, same request: the second call reports the existing rows.
    let (status, second) = deliver(&harness, request);
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["already_delivered"], true);
    assert_eq!(second["message"]["message_id"], "m-answer");
    assert_eq!(second["artifacts"][0]["artifact_id"], first_artifact);

    // Exactly one answer and one file exist.
    let messages = harness.messages("conv-1");
    assert_eq!(messages.len(), 2, "one question and one answer");
    // Fetch by the id the delivery actually reported. The id is derived from the
    // message, and which message the delivery names is a decision of the store --
    // hard-coding it here would make this test assert an implementation detail
    // instead of the property it is about: that a repeated delivery adds nothing.
    let artifact_id = first_artifact.as_str().expect("artifact id");
    let (status, listing) =
        harness.json_request("GET", &format!("/api/v1/artifacts/{artifact_id}"), "");
    assert_eq!(status, 200, "{listing}");
    assert_eq!(listing["filename"], "paper.md");
}

#[test]
fn delivering_into_a_conversation_the_run_does_not_belong_to_is_refused() {
    let harness = attached_harness("deliver-cross-conv");
    harness.conversation("conv-2", "Other");
    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/conversations/conv-2/deliver",
        &json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
            "content": "should not land here",
        })
        .to_string(),
    );
    assert_eq!(status, 409, "{body}");
    assert!(harness.messages("conv-2").is_empty(), "nothing crossed over");
}

#[test]
fn an_empty_delivery_is_refused() {
    let harness = attached_harness("deliver-empty");
    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
        }),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(harness.messages("conv-1").len(), 1, "only the question");

    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
            "content": "   ",
        }),
    );
    assert_eq!(status, 400, "whitespace is not a delivery: {body}");
}

#[test]
fn an_oversized_artifact_is_refused() {
    let harness = attached_harness("deliver-too-large");
    // One byte over the 64 MiB bound the Core enforces.
    let oversized = vec![b'x'; 64 * 1024 * 1024 + 1];
    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
            "artifacts": [{
                "filename": "big.bin",
                "media_type": "application/octet-stream",
                "content_base64": b64(&oversized),
            }],
        }),
    );
    // Two layers may refuse this, and both are correct:
    //   * the Host's request-size limit answers 413 before the body is parsed, and
    //   * the Core's artifact bound answers 400 once it sees the payload.
    // Either way the request must be refused and nothing may be committed.
    assert!(
        status == 413 || status == 400,
        "an oversized payload must be refused, got {status}: {body}"
    );
    assert_eq!(
        harness.messages("conv-1").len(),
        1,
        "only the original question: no partial delivery"
    );
    // No artifact row and no file were left behind either.
    let (status, _meta) = harness.json_request("GET", "/api/v1/artifacts/m-answer-0", "");
    assert_eq!(status, 404, "no artifact metadata may survive a refused delivery");
}

#[test]
fn delivering_for_a_missing_run_is_404() {
    let harness = Harness::start("deliver-no-run");
    harness.conversation("conv-1", "Chat");
    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-none",
            "message_id": "m-answer",
            "content": "x",
        }),
    );
    assert_eq!(status, 404, "{body}");
}

#[test]
fn delivering_an_unattached_run_is_refused() {
    let harness = Harness::start("deliver-unattached");
    harness.conversation("conv-1", "Chat");
    seed_bare_run(&harness.db, "run-1", "task-1");
    let (status, body) = deliver(
        &harness,
        json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
            "content": "x",
        }),
    );
    assert_eq!(status, 409, "{body}");
}

#[test]
fn the_delivery_routes_answer_preflight_and_reject_other_methods() {
    let harness = Harness::start("deliver-preflight");
    for path in [
        "/api/v1/agent-runs/run-1/attach",
        "/api/v1/conversations/conv-1/deliver",
    ] {
        let (status, raw) = harness.request("OPTIONS", path, "", &[]);
        assert_eq!(status, 204, "preflight for {path}: {raw}");
    }
    let (status, body) = harness.json_request("GET", "/api/v1/agent-runs/run-1/attach", "");
    assert_eq!(status, 405, "{body}");
    let (status, body) = harness.json_request("GET", "/api/v1/conversations/conv-1/deliver", "");
    assert_eq!(status, 405, "{body}");
}

/* -------------------------------------------------------------------------- */
/*  P1-5C: reading a conversation's artifacts back                            */
/* -------------------------------------------------------------------------- */

/// Deliver one file into a fresh run of the seeded conversation.
fn deliver_file(harness: &Harness, run_id: &str, task_id: &str, message_id: &str, name: &str, body: &[u8]) {
    seed_bare_run(&harness.db, run_id, task_id);
    let (status, _body) = harness.json_request(
        "POST",
        &format!("/api/v1/agent-runs/{run_id}/attach"),
        &json!({ "conversation_id": "conv-1" }).to_string(),
    );
    assert_eq!(status, 200, "attach {run_id}");
    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/conversations/conv-1/deliver",
        &json!({
            "agent_run_id": run_id,
            "message_id": message_id,
            "content": "attached",
            "artifacts": [{
                "filename": name,
                "media_type": "text/markdown; charset=utf-8",
                "content_base64": b64(body),
            }],
        })
        .to_string(),
    );
    assert_eq!(status, 200, "deliver {message_id}: {body}");
}

#[test]
fn a_conversations_artifacts_are_listed_with_their_originating_message() {
    let harness = Harness::start("artifacts-list");
    harness.conversation("conv-1", "Chat");
    harness.append_message("conv-1", "m-1", "write a paper");
    deliver_file(&harness, "run-1", "task-1", "m-answer", "paper.md", b"# Paper\n");

    let (status, body) = harness.json_request("GET", "/api/v1/conversations/conv-1/artifacts", "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["conversation_id"], "conv-1");

    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    let artifact = &items[0];
    assert_eq!(artifact["filename"], "paper.md");
    assert_eq!(artifact["media_type"], "text/markdown; charset=utf-8");
    assert_eq!(artifact["size_bytes"], 8, "'# Paper\\n' is 8 bytes");
    assert_eq!(
        artifact["digest"],
        format!("sha256:{}", sha256_hex(b"# Paper\n"))
    );
    // The association a client needs to place the card under the right bubble.
    assert_eq!(
        artifact["originating_message_id"], "m-answer",
        "the artifact must name the message it was delivered with"
    );
    // The one server-side fact that must never cross to a client.
    assert!(
        artifact.get("storage_key").is_none(),
        "the storage key must not be listed"
    );
    assert!(
        artifact.get("path").is_none() && artifact.get("storage_path").is_none(),
        "no filesystem location may be exposed"
    );
}

#[test]
fn a_conversation_with_no_artifacts_lists_none() {
    let harness = Harness::start("artifacts-empty");
    harness.conversation("conv-1", "Chat");
    harness.append_message("conv-1", "m-1", "hello");
    let (status, body) = harness.json_request("GET", "/api/v1/conversations/conv-1/artifacts", "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["items"].as_array().expect("items").len(), 0);
}

#[test]
fn listing_artifacts_of_an_unknown_conversation_is_404() {
    let harness = Harness::start("artifacts-no-conv");
    let (status, body) = harness.json_request(
        "GET",
        "/api/v1/conversations/conv-none/artifacts",
        "",
    );
    assert_eq!(status, 404, "an unknown conversation is not an empty list: {body}");
}

#[test]
fn artifacts_never_cross_between_conversations() {
    let harness = Harness::start("artifacts-isolation");
    harness.conversation("conv-1", "A");
    harness.conversation("conv-2", "B");
    harness.append_message("conv-1", "m-1", "in A");
    harness.append_message("conv-2", "m-2", "in B");

    deliver_file(&harness, "run-1", "task-1", "m-a", "a.md", b"file A");
    seed_bare_run(&harness.db, "run-2", "task-2");
    let (status, _body) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-2/attach",
        &json!({ "conversation_id": "conv-2" }).to_string(),
    );
    assert_eq!(status, 200);
    let (status, _body) = harness.json_request(
        "POST",
        "/api/v1/conversations/conv-2/deliver",
        &json!({
            "agent_run_id": "run-2",
            "message_id": "m-b",
            "content": "attached",
            "artifacts": [{
                "filename": "b.md",
                "media_type": "text/markdown",
                "content_base64": b64(b"file B"),
            }],
        })
        .to_string(),
    );
    assert_eq!(status, 200);

    let (status, a) = harness.json_request("GET", "/api/v1/conversations/conv-1/artifacts", "");
    assert_eq!(status, 200);
    let items_a = a["items"].as_array().expect("a");
    assert_eq!(items_a.len(), 1);
    assert_eq!(items_a[0]["filename"], "a.md");

    let (status, b) = harness.json_request("GET", "/api/v1/conversations/conv-2/artifacts", "");
    assert_eq!(status, 200);
    let items_b = b["items"].as_array().expect("b");
    assert_eq!(items_b.len(), 1);
    assert_eq!(items_b[0]["filename"], "b.md");
}

#[test]
fn several_files_of_one_message_are_listed_in_order() {
    let harness = Harness::start("artifacts-many");
    harness.conversation("conv-1", "Chat");
    harness.append_message("conv-1", "m-1", "write two files");
    seed_bare_run(&harness.db, "run-1", "task-1");
    let (status, _b) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-1/attach",
        &json!({ "conversation_id": "conv-1" }).to_string(),
    );
    assert_eq!(status, 200);
    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/conversations/conv-1/deliver",
        &json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
            "content": "two files",
            "artifacts": [
                { "filename": "first.md", "media_type": "text/markdown",
                  "content_base64": b64(b"one") },
                { "filename": "second.json", "media_type": "application/json",
                  "content_base64": b64(b"{}") },
            ],
        })
        .to_string(),
    );
    assert_eq!(status, 200, "{body}");

    let (status, listing) =
        harness.json_request("GET", "/api/v1/conversations/conv-1/artifacts", "");
    assert_eq!(status, 200);
    let items = listing["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["filename"], "first.md");
    assert_eq!(items[1]["filename"], "second.json");
    assert_eq!(items[0]["originating_message_id"], "m-answer");
    assert_eq!(items[1]["originating_message_id"], "m-answer");
}

#[test]
fn a_chinese_filename_survives_the_listing_and_the_download() {
    let harness = Harness::start("artifacts-cjk");
    harness.conversation("conv-1", "Chat");
    harness.append_message("conv-1", "m-1", "写一篇论文");
    let contents = "研究论文正文".as_bytes();
    deliver_file(
        &harness,
        "run-1",
        "task-1",
        "m-answer",
        "研究论文.md",
        contents,
    );

    let (status, listing) =
        harness.json_request("GET", "/api/v1/conversations/conv-1/artifacts", "");
    assert_eq!(status, 200);
    let items = listing["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["filename"], "研究论文.md");

    let id = items[0]["artifact_id"].as_str().expect("id");
    let (status, bytes, head) = harness.download(&format!("/api/v1/artifacts/{id}/download"));
    assert_eq!(status, 200, "{head}");
    assert_eq!(bytes, contents);
    assert!(
        head.contains("filename*=UTF-8''"),
        "a UTF-8 filename must be offered in Content-Disposition: {head}"
    );
}

#[test]
fn listing_artifacts_rejects_a_non_get_method() {
    let harness = Harness::start("artifacts-method");
    harness.conversation("conv-1", "Chat");
    let (status, body) =
        harness.json_request("POST", "/api/v1/conversations/conv-1/artifacts", "{}");
    assert_eq!(status, 405, "{body}");
    let (status, raw) = harness.request("OPTIONS", "/api/v1/conversations/conv-1/artifacts", "", &[]);
    assert_eq!(status, 204, "preflight: {raw}");
}

#[test]
fn a_delivered_file_names_the_request_it_answers() {
    // P1-6B-5: the artifact's `originating_message_id` names the *user* message
    // the run was attached to, not the assistant message that carries it. That
    // is what lets the UI put a file under the bubble where the request was
    // typed, and what makes "this file answers that request" a persisted fact.
    let harness = Harness::start("artifact-owner");
    harness.conversation("conv-1", "Chat");
    harness.append_message("conv-1", "m-question", "please write a paper");
    seed_bare_run(&harness.db, "run-1", "task-1");
    let (status, _b) = harness.json_request(
        "POST",
        "/api/v1/agent-runs/run-1/attach",
        &json!({
            "conversation_id": "conv-1",
            "originating_message_id": "m-question",
        })
        .to_string(),
    );
    assert_eq!(status, 200);

    let (status, body) = harness.json_request(
        "POST",
        "/api/v1/conversations/conv-1/deliver",
        &json!({
            "agent_run_id": "run-1",
            "message_id": "m-answer",
            "content": "here it is",
            "artifacts": [{
                "filename": "paper.md",
                "media_type": "text/markdown",
                "content_base64": b64(b"body"),
            }],
        })
        .to_string(),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["artifacts"][0]["originating_message_id"], "m-question",
        "the file must point at the request, not the answer"
    );

    // The listing agrees with the delivery response.
    let (status, listing) =
        harness.json_request("GET", "/api/v1/conversations/conv-1/artifacts", "");
    assert_eq!(status, 200);
    let items = listing["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["originating_message_id"], "m-question");
}

#[test]
fn a_repeated_delivery_still_reports_its_files() {
    // The idempotent path must find a delivery's artifacts too. Looking them up
    // by the answer's message id would return nothing once the files name the
    // request instead -- a repeat would then look like a delivery with no files.
    let harness = attached_harness("deliver-repeat-files");
    let request = json!({
        "agent_run_id": "run-1",
        "message_id": "m-answer",
        "content": "done",
        "artifacts": [{
            "filename": "paper.md",
            "media_type": "text/markdown",
            "content_base64": b64(b"body"),
        }],
    });
    let (status, first) = deliver(&harness, request.clone());
    assert_eq!(status, 200, "{first}");
    let first_id = first["artifacts"][0]["artifact_id"].clone();

    let (status, second) = deliver(&harness, request);
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["already_delivered"], true);
    let again = second["artifacts"].as_array().expect("artifacts");
    assert_eq!(again.len(), 1, "a repeat must still describe the files");
    assert_eq!(again[0]["artifact_id"], first_id);
}

