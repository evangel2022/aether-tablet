//! P1-2E-B2-7: read-only recovery-decision history HTTP tests.
//!
//! Every test starts a real `PersistentCore`, a real `CoreRuntime` and a real
//! loopback HTTP listener, then drives it over TCP. The history endpoint is a
//! read: these tests check its status codes, its shape, and that it writes
//! nothing.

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
        let path = std::env::temp_dir().join(format!("aether-p12e-b27-{label}-{nanos}.sqlite"));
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

    /// Send an authenticated request.
    fn request(&self, method: &str, path: &str, body: &str) -> (u16, String) {
        self.request_with_token(method, path, body, Some(self.token.as_str()))
    }

    fn request_with_token(
        &self,
        method: &str,
        path: &str,
        body: &str,
        token: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\n",
            self.authority()
        );
        if let Some(token) = token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
            // AETHER-LOCAL-IDENTITY-2A-R1: a token alone no longer authorizes.
            request.push_str(&format!("X-Aether-Session: {}\r\n", self.session));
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
        value["session_token"]
            .as_str()
            .expect("token")
            .to_owned()
    }

    fn create_task(&self, task_id: &str) -> u16 {
        let body = format!(
            r#"{{"request_id":"req-{task_id}","idempotency_key":"k-{task_id}","task_id":"{task_id}","run_id":"run-1","agent_id":"agent-1","title":"{task_id}"}}"#
        );
        self.request("POST", "/api/v1/tasks", &body).0
    }

    fn create_run(&self, task_id: &str, run_id: &str) -> u64 {
        let body = format!(r#"{{"agent_run_id":"{run_id}"}}"#);
        let (status, response) = self.request(
            "POST",
            &format!("/api/v1/tasks/{task_id}/agent-runs"),
            &body,
        );
        assert_eq!(status, 201, "create: {response}");
        json(&response)["revision"].as_u64().expect("revision")
    }

    fn get_run(&self, run_id: &str) -> serde_json::Value {
        let (status, response) = self.request("GET", &format!("/api/v1/agent-runs/{run_id}"), "");
        assert_eq!(status, 200, "read: {response}");
        json(&response)
    }

    fn history(&self, run_id: &str) -> (u16, String) {
        self.request(
            "GET",
            &format!("/api/v1/agent-runs/{run_id}/recovery-history"),
            "",
        )
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.host = None;
    }
}

fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or(serde_json::Value::Null)
}

/// Count the rows this test cares about, so a read can be proven not to write.
fn counts(harness: &Harness) -> (i64, i64, i64) {
    let conn = rusqlite::Connection::open_with_flags(
        &harness.db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("inspect");
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM agent_run_recovery),
                (SELECT COUNT(*) FROM event_journal),
                (SELECT COUNT(*) FROM agent_runs)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .expect("counts")
}

/* -------------------------------------------------------------------------- */
/*  Success paths                                                             */
/* -------------------------------------------------------------------------- */

#[test]
fn history_for_a_run_with_no_decisions_is_200_with_an_empty_list() {
    let harness = Harness::start("empty");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    let (status, body) = harness.history("run-1");
    assert_eq!(status, 200, "{body}");
    let value = json(&body);
    assert_eq!(value["agent_run_id"].as_str(), Some("run-1"));
    assert_eq!(value["task_id"].as_str(), Some("task-1"));
    assert_eq!(
        value["decisions"].as_array().map(|rows| rows.len()),
        Some(0),
        "a run with no recoveries has an empty history, not an error"
    );
    assert_eq!(value["truncated"].as_bool(), Some(false));
}

#[test]
fn history_response_carries_the_documented_shape() {
    let harness = Harness::start("shape");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    // A freshly created run is not recoverable yet, so this test pins the
    // response ENVELOPE. The per-decision fields are covered by the Core
    // projection tests, which can seed audit rows directly.
    let (status, body) = harness.history("run-1");
    assert_eq!(status, 200, "{body}");
    let value = json(&body);

    assert_eq!(value["agent_run_id"].as_str(), Some("run-1"));
    assert_eq!(value["task_id"].as_str(), Some("task-1"));
    assert!(
        value["decisions"].is_array(),
        "decisions must always be an array, never null"
    );
    assert_eq!(value["truncated"].as_bool(), Some(false));
}

/* -------------------------------------------------------------------------- */
/*  Error paths                                                               */
/* -------------------------------------------------------------------------- */

#[test]
fn history_for_a_missing_run_is_404() {
    let harness = Harness::start("missing");

    let (status, body) = harness.history("no-such-run");
    assert_eq!(status, 404, "{body}");
    assert_eq!(
        json(&body)["error"]["code"].as_str(),
        Some("AGENT_RUN_NOT_FOUND")
    );
}

#[test]
fn history_without_a_token_is_401() {
    let harness = Harness::start("unauth");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    let (status, _body) = harness.request_with_token(
        "GET",
        "/api/v1/agent-runs/run-1/recovery-history",
        "",
        None,
    );
    assert_eq!(status, 401);
}

#[test]
fn history_rejects_a_write_verb() {
    let harness = Harness::start("verb");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    let (status, _body) = harness.request(
        "POST",
        "/api/v1/agent-runs/run-1/recovery-history",
        "",
    );
    assert_eq!(status, 405, "history is GET-only");
}

/* -------------------------------------------------------------------------- */
/*  Read-only guarantee                                                       */
/* -------------------------------------------------------------------------- */

#[test]
fn reading_history_changes_nothing() {
    let harness = Harness::start("readonly");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision_before = harness.create_run("task-1", "run-1");
    let status_before = harness.get_run("run-1")["status"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let counts_before = counts(&harness);

    for _ in 0..5 {
        let (status, _body) = harness.history("run-1");
        assert_eq!(status, 200);
    }

    let counts_after = counts(&harness);
    assert_eq!(
        counts_before, counts_after,
        "a history read must not append audit rows or journal entries"
    );

    let run = harness.get_run("run-1");
    assert_eq!(run["status"].as_str().unwrap_or_default(), status_before);
    // A read never advances the run: the revision may move because the runtime
    // is executing, but it must never be lower than before.
    assert!(run["revision"].as_u64().unwrap_or(0) >= revision_before);
}

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-7-CLOSE: a run WITH history returns a complete 200              */
/* -------------------------------------------------------------------------- */

/// Insert one recovery decision straight into the test database.
///
/// The HTTP surface has no way to create history on a freshly created run: a
/// `created` run is not recoverable, so `POST /recovery` answers 422 by design.
/// Writing the audit row directly is what lets this test exercise the READ path
/// end to end without weakening any decision rule.
fn seed_decision(harness: &Harness, fields: &SeedDecision) {
    let conn = rusqlite::Connection::open(&harness.db).expect("write connection");
    conn.execute(
        "INSERT INTO agent_run_recovery
             (recovery_id, agent_run_id, attempt_id, from_status, to_status,
              actor, decision, reason, evidence_json, operator,
              from_revision, decided_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        rusqlite::params![
            fields.recovery_id,
            fields.agent_run_id,
            fields.attempt_id,
            fields.from_status,
            fields.to_status,
            fields.actor,
            fields.decision,
            fields.reason,
            fields.evidence_json,
            fields.operator,
            fields.from_revision,
            fields.decided_at_ms,
        ],
    )
    .expect("seed decision");
}

struct SeedDecision {
    recovery_id: &'static str,
    agent_run_id: &'static str,
    attempt_id: Option<&'static str>,
    from_status: &'static str,
    to_status: &'static str,
    actor: &'static str,
    decision: &'static str,
    reason: &'static str,
    evidence_json: Option<&'static str>,
    operator: &'static str,
    from_revision: i64,
    decided_at_ms: i64,
}

const EVIDENCE_MARKER: &str = "B27-CLOSE-EVIDENCE-MARKER";

#[test]
fn history_with_a_record_returns_200_and_every_field() {
    let harness = Harness::start("with-history");
    assert_eq!(harness.create_task("task-1"), 201);
    let revision = harness.create_run("task-1", "run-1");

    let evidence = format!(
        r#"{{"marker":"{EVIDENCE_MARKER}","note":"  spaced  "}}"#
    );
    seed_decision(
        &harness,
        &SeedDecision {
            recovery_id: "rec:b27-close:auto_marked_unknown:run-1:1",
            agent_run_id: "run-1",
            attempt_id: Some("run-1:1"),
            from_status: "running",
            to_status: "running",
            actor: "automatic",
            decision: "auto_marked_unknown",
            reason: "startup scan: running with an unresolved attempt; outcome unknown",
            evidence_json: Some(Box::leak(evidence.clone().into_boxed_str())),
            operator: "system:startup_recovery",
            from_revision: revision as i64,
            decided_at_ms: 1_795_523_842_361,
        },
    );

    let (status, body) = harness.history("run-1");
    assert_eq!(status, 200, "{body}");
    let value = json(&body);

    assert_eq!(value["agent_run_id"].as_str(), Some("run-1"));
    assert_eq!(value["task_id"].as_str(), Some("task-1"));
    assert_eq!(value["truncated"].as_bool(), Some(false));

    let decisions = value["decisions"].as_array().expect("decisions array");
    assert_eq!(decisions.len(), 1, "the seeded decision must be returned");
    let decision = &decisions[0];

    assert_eq!(
        decision["recovery_id"].as_str(),
        Some("rec:b27-close:auto_marked_unknown:run-1:1")
    );
    assert_eq!(decision["attempt_id"].as_str(), Some("run-1:1"));
    assert_eq!(decision["from_status"].as_str(), Some("running"));
    assert_eq!(decision["to_status"].as_str(), Some("running"));
    assert_eq!(decision["actor"].as_str(), Some("automatic"));
    assert_eq!(decision["decision"].as_str(), Some("auto_marked_unknown"));
    assert_eq!(
        decision["reason"].as_str(),
        Some("startup scan: running with an unresolved attempt; outcome unknown")
    );
    // Evidence is passed through as the exact stored STRING, never re-encoded.
    assert_eq!(decision["evidence_json"].as_str(), Some(evidence.as_str()));
    assert_eq!(decision["operator"].as_str(), Some("system:startup_recovery"));
    assert_eq!(decision["from_revision"].as_u64(), Some(revision));
    assert_eq!(decision["decided_at_ms"].as_u64(), Some(1_795_523_842_361));
}

#[test]
fn history_with_several_records_is_newest_first() {
    let harness = Harness::start("with-many");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    for (index, (id, ts)) in [
        ("rec-old", 1_000_i64),
        ("rec-mid", 2_000),
        ("rec-new", 3_000),
    ]
    .iter()
    .enumerate()
    {
        seed_decision(
            &harness,
            &SeedDecision {
                recovery_id: Box::leak(format!("{id}-{index}").into_boxed_str()),
                agent_run_id: "run-1",
                attempt_id: None,
                from_status: "running",
                to_status: "running",
                actor: if *id == "rec-new" { "human" } else { "automatic" },
                decision: if *id == "rec-new" {
                    "kept_unresolved"
                } else {
                    "auto_marked_unknown"
                },
                reason: "seeded",
                evidence_json: None,
                operator: if *id == "rec-new" {
                    "local-session"
                } else {
                    "system:startup_recovery"
                },
                from_revision: 1,
                decided_at_ms: *ts,
            },
        );
    }

    let (status, body) = harness.history("run-1");
    assert_eq!(status, 200, "{body}");
    let decisions = json(&body)["decisions"]
        .as_array()
        .expect("decisions")
        .clone();
    assert_eq!(decisions.len(), 3);
    assert_eq!(decisions[0]["recovery_id"].as_str(), Some("rec-new-2"));
    assert_eq!(decisions[1]["recovery_id"].as_str(), Some("rec-mid-1"));
    assert_eq!(decisions[2]["recovery_id"].as_str(), Some("rec-old-0"));
    // The human decision's operator is the session marker, never a person.
    assert_eq!(decisions[0]["operator"].as_str(), Some("local-session"));
}

#[test]
fn history_with_more_than_one_page_is_truncated() {
    let harness = Harness::start("with-101");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");

    for index in 0..101_i64 {
        seed_decision(
            &harness,
            &SeedDecision {
                recovery_id: Box::leak(format!("rec-{index:04}").into_boxed_str()),
                agent_run_id: "run-1",
                attempt_id: None,
                from_status: "running",
                to_status: "running",
                actor: "automatic",
                decision: "auto_marked_unknown",
                reason: "seeded",
                evidence_json: None,
                operator: "system:startup_recovery",
                from_revision: 1,
                decided_at_ms: 1_000 + index,
            },
        );
    }

    let (status, body) = harness.history("run-1");
    assert_eq!(status, 200, "{body}");
    let value = json(&body);
    assert_eq!(value["truncated"].as_bool(), Some(true));
    let decisions = value["decisions"].as_array().expect("decisions");
    assert_eq!(decisions.len(), 100, "a page is 100 rows, never 101");
    assert_eq!(decisions[0]["recovery_id"].as_str(), Some("rec-0100"));
}

#[test]
fn history_read_with_records_changes_nothing() {
    let harness = Harness::start("with-readonly");
    assert_eq!(harness.create_task("task-1"), 201);
    harness.create_run("task-1", "run-1");
    seed_decision(
        &harness,
        &SeedDecision {
            recovery_id: "rec-ro",
            agent_run_id: "run-1",
            attempt_id: None,
            from_status: "running",
            to_status: "running",
            actor: "automatic",
            decision: "auto_marked_unknown",
            reason: "seeded",
            evidence_json: None,
            operator: "system:startup_recovery",
            from_revision: 1,
            decided_at_ms: 5_000,
        },
    );

    let before = counts(&harness);
    let run_before = harness.get_run("run-1");

    for _ in 0..5 {
        let (status, _) = harness.history("run-1");
        assert_eq!(status, 200);
    }

    let after = counts(&harness);
    assert_eq!(before, after, "reading history must not write");
    let run_after = harness.get_run("run-1");
    assert_eq!(
        run_before["status"], run_after["status"],
        "a history read must not change run status"
    );
    assert_eq!(
        run_before["recovery_state"], run_after["recovery_state"],
        "a history read must not change the recovery marker"
    );
}