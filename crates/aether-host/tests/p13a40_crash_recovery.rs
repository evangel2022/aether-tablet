//! P1-3A-41: real subprocess crash recovery for a cancelled in-flight AgentRun.
//!
//! This is the test P1-3A-39 could not write. There, every actor lived in one
//! process, so the Core never lost its writer lock and the "crash" had to be
//! faked with SQL. Here the first phase is a *separate* process:
//!
//!   1. spawn `p13a41-child` (real Host + Core + Runtime in its own process),
//!   2. create a real AgentRun over HTTP and let it reach `running`,
//!   3. record a real cancellation over HTTP while its attempt is parked,
//!   4. verify `running + cancel_requested = 1` through a read-only connection,
//!   5. `kill()` that child -- the only process this test owns,
//!   6. let the OS release its file handles, then reopen the same database,
//!   7. start a second Host in-process and let real startup recovery run.
//!
//! What is REAL here: both hosts, the Core, the runtime, the worker, the SQLite
//! file, the cancellation request, the crash and the recovery pass.
//! What is NOT real: nothing is seeded. No SQL writes the pre-crash row; the
//! parked executor in `p13a41-child` simply ignores the cancel flag so the row
//! can stay `running` long enough to be killed.

#![cfg(windows)]
#![cfg(feature = "agent-executor-injection")]

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_core::persistent_core::{start_application_runtime, PersistentCore};
use aether_host::http_host::{start_http_host_with_identity, RunningHttpHost};
use aether_platform_windows::WindowsPlatform;
use rusqlite::{Connection, OpenFlags};

const ORIGIN: &str = "http://127.0.0.1:4173";

/* -------------------------------------------------------------------------- */
/*  Harness                                                                   */
/* -------------------------------------------------------------------------- */

fn child_bin() -> &'static str {
    env!("CARGO_BIN_EXE_p13a41-child")
}

/// A directory this test owns outright: `%TEMP%/aether-p13a41-<label>-<pid>-<nanos>`.
fn unique_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "aether-p13a41-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create isolated temp dir");
    dir
}

/// Bind a loopback port by asking the OS for one, then hand it back.
///
/// The child needs the number before it starts, so the port is probed and
/// released here. A small race with other processes is possible and acceptable:
/// the child reports its own bind failure and the test fails loudly rather than
/// silently using another port.
fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("probe port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

/// One spawned first-phase Host, owned exclusively by this test.
struct FirstPhaseHost {
    child: Child,
    reader: BufReader<std::process::ChildStdout>,
    log: String,
    port: u16,
    dir: PathBuf,
}

impl FirstPhaseHost {
    fn spawn(dir: &Path, port: u16, release: &Path) -> Self {
        let mut child = Command::new(child_bin())
            .env("AETHER_DATA_DIR", dir)
            .env("AETHER_HTTP_PORT", port.to_string())
            .env("AETHER_P13A41_RELEASE_FILE", release)
            .env("AETHER_P13A41_HOLD_SECS", "120")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn p13a41-child");
        let mut child = child;
        let out = child.stdout.take().expect("child stdout");
        Self {
            child,
            reader: BufReader::new(out),
            log: String::new(),
            port,
            dir: dir.to_path_buf(),
        }
    }

    /// Read child stdout until a line contains `needle`.
    ///
    /// Reading lines (rather than sleeping) is the synchronisation: the line
    /// exists only after the child has printed and flushed it.
    fn wait_for_line(&mut self, needle: &str, timeout: Duration) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for {needle:?}; child log:\n{}",
                    self.log
                ));
            }
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => {
                    let status = self.child.try_wait().ok().flatten();
                    return Err(format!(
                        "child exited while waiting for {needle:?} (status={status:?}); log:\n{}",
                        self.log
                    ));
                }
                Ok(_) => {
                    self.log.push_str(&line);
                    if line.contains(needle) {
                        return Ok(line.trim_end().to_owned());
                    }
                }
                Err(error) => return Err(format!("read child stdout: {error}")),
            }
        }
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }

    fn authority(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn request(&self, method: &str, path: &str, body: &str, token: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect child host");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\n",
            self.authority()
        );
        if !token.is_empty() {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("Connection: close\r\n\r\n");
        request.push_str(body);
        use std::io::Write as _;
        stream.write_all(request.as_bytes()).expect("write");
        read_response(&mut stream)
    }

    fn bootstrap(&self) -> String {
        let (status, body) = self.request("POST", "/api/v1/bootstrap", "", "");
        assert_eq!(status, 200, "bootstrap: {body}");
        str_field(&body, "session_token").expect("session_token")
    }

    fn db_path(&self) -> PathBuf {
        self.dir.join("state.sqlite3")
    }
}

impl Drop for FirstPhaseHost {
    /// Never leave the child running. This is the process this test owns, so a
    /// kill here is cleanup of a spawned-and-unfinished child, not a global
    /// sweep. The normal path kills it explicitly long before this.
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// One in-process second-phase Host over an existing database.
struct SecondPhaseHost {
    host: Option<RunningHttpHost>,
    dir: PathBuf,
}

impl SecondPhaseHost {
    fn start(dir: &Path) -> Self {
        let db = dir.join("state.sqlite3");
        let platform = WindowsPlatform::new();
        let core = PersistentCore::open(&platform, &db, "aether-system", true)
            .expect("second phase must be able to reopen the crashed database");
        let runtime = start_application_runtime(core);
        let host = start_http_host(runtime, 0).expect("second phase http host");
        Self {
            host: Some(host),
            dir: dir.to_path_buf(),
        }
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from((
            [127, 0, 0, 1],
            self.host.as_ref().expect("host running").port(),
        ))
    }

    fn authority(&self) -> String {
        format!("127.0.0.1:{}", self.addr().port())
    }

    fn request(&self, method: &str, path: &str, body: &str, token: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(self.addr()).expect("connect second host");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nOrigin: {ORIGIN}\r\n\
             Sec-Fetch-Site: same-origin\r\n",
            self.authority()
        );
        if !token.is_empty() {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("Connection: close\r\n\r\n");
        request.push_str(body);
        use std::io::Write as _;
        stream.write_all(request.as_bytes()).expect("write");
        read_response(&mut stream)
    }

    fn bootstrap(&self) -> String {
        let (status, body) = self.request("POST", "/api/v1/bootstrap", "", "");
        assert_eq!(status, 200, "bootstrap: {body}");
        str_field(&body, "session_token").expect("session_token")
    }
}

impl Drop for SecondPhaseHost {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.shutdown();
        }
    }
}

/* -------------------------------------------------------------------------- */
/*  HTTP / SQL helpers                                                        */
/* -------------------------------------------------------------------------- */

fn read_response(stream: &mut TcpStream) -> (u16, String) {
    use std::io::Read as _;
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buffer[..n]),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    (status, body)
}

fn str_field(body: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\":\"");
    body.split(&needle)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(str::to_owned)
}

#[derive(Debug)]
struct PersistedRun {
    status: String,
    revision: i64,
    cancel_requested: i64,
    finished_at_ms: Option<i64>,
    recovery_state: Option<String>,
    attempt_id: Option<String>,
}

/// Read the recovery-relevant columns straight from the database file.
fn persisted(db: &Path, run_id: &str) -> PersistedRun {
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only connection");
    connection
        .query_row(
            "SELECT status, revision, cancel_requested, finished_at_ms, recovery_state, attempt_id \
             FROM agent_runs WHERE agent_run_id = ?1",
            [run_id],
            |row| {
                Ok(PersistedRun {
                    status: row.get(0)?,
                    revision: row.get(1)?,
                    cancel_requested: row.get(2)?,
                    finished_at_ms: row.get(3)?,
                    recovery_state: row.get(4)?,
                    attempt_id: row.get(5)?,
                })
            },
        )
        .expect("read persisted run")
}

fn count_results(db: &Path, run_id: &str) -> i64 {
    Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("read-only connection")
        .query_row(
            "SELECT COUNT(*) FROM agent_results WHERE agent_run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .expect("count results")
}

/* -------------------------------------------------------------------------- */
/*  The test                                                                  */
/* -------------------------------------------------------------------------- */

#[test]
fn running_cancel_requested_survives_a_real_subprocess_crash_into_outcome_unknown() {
    let dir = unique_dir("crash");
    let release = dir.join("release.flag");
    let port = free_port();

    // ---- phase 1: a real Host in its own process -------------------------
    let mut first = FirstPhaseHost::spawn(&dir, port, &release);
    first
        .wait_for_line("http_listen=", Duration::from_secs(60))
        .expect("first phase host must become ready");
    first
        .wait_for_line("host_state=Running", Duration::from_secs(60))
        .expect("first phase must report Running");
    let token = first.bootstrap();
    let db = first.db_path();

    // A real Task and a real AgentRun, submitted over HTTP.
    let task = r#"{"request_id":"req-1","idempotency_key":"k-1","task_id":"task-1","run_id":"run-1","agent_id":"agent-1","title":"crash recovery probe"}"#;
    assert_eq!(first.request("POST", "/api/v1/tasks", task, &token).0, 201);
    assert_eq!(
        first
            .request(
                "POST",
                "/api/v1/tasks/task-1/agent-runs",
                r#"{"agent_run_id":"run-1"}"#,
                &token
            )
            .0,
        201
    );
    assert_eq!(
        first
            .request(
                "POST",
                "/api/v1/agent-runs/run-1/submit",
                r#"{"expected_revision":1}"#,
                &token
            )
            .0,
        200
    );

    // The parked executor announces itself only after the `running` row and the
    // attempt identity have been committed, so this line is the "attempt is in
    // flight" signal. It is flushed by the child.
    let parked = first
        .wait_for_line("P13A41_ATTEMPT_PARKED", Duration::from_secs(60))
        .expect("attempt must reach the parked executor");

    // The row really is `running` now (independent read-only connection).
    let running = persisted(&db, "run-1");
    assert_eq!(
        running.status, "running",
        "the attempt must be persisted as running, got {running:?}"
    );
    let attempt_id = running
        .attempt_id
        .clone()
        .expect("a dispatched attempt must name itself");
    assert!(
        parked.contains(&attempt_id),
        "the parked line must name the persisted attempt: {parked} vs {attempt_id}"
    );

    // ---- cancel while the attempt is parked ------------------------------
    let (status, body) = first.request(
        "POST",
        "/api/v1/agent-runs/run-1/cancel",
        &format!(r#"{{"expected_revision":{}}}"#, running.revision),
        &token,
    );
    assert_eq!(status, 200, "cancel must be accepted: {body}");

    let cancelled_view = persisted(&db, "run-1");
    assert_eq!(
        cancelled_view.status, "running",
        "the route records intent only; status must still be running, got {cancelled_view:?}"
    );
    assert_eq!(
        cancelled_view.cancel_requested, 1,
        "the request must be persisted, got {cancelled_view:?}"
    );
    assert_eq!(
        cancelled_view.finished_at_ms, None,
        "no ending may be recorded yet, got {cancelled_view:?}"
    );
    let pre_crash_revision = cancelled_view.revision;
    let pre_crash_results = count_results(&db, "run-1");
    assert_eq!(
        pre_crash_results, 0,
        "a parked attempt must not have delivered a result yet"
    );

    // The parked executor ignores the cancel flag, so the row survives even if
    // the runtime has already observed the request. Confirm that is still true
    // right before the kill -- this is the state a crash would freeze.
    assert!(
        matches!(first.child.try_wait(), Ok(None)),
        "the first phase child must still be alive before the crash"
    );

    // ---- the crash -------------------------------------------------------
    first.child.kill().expect("kill the first-phase child");
    let exit = first.child.wait().expect("reap the first-phase child");
    assert!(
        !exit.success(),
        "a killed child must not report success, got {exit:?}"
    );

    // THE CRASH ITSELF CHANGED NOTHING: the row is still exactly what it was.
    let after_crash = persisted(&db, "run-1");
    assert_eq!(
        after_crash.status, "running",
        "a crash must leave the row running, got {after_crash:?}"
    );
    assert_eq!(
        after_crash.cancel_requested, 1,
        "a crash must not clear the cancellation, got {after_crash:?}"
    );
    assert_eq!(
        after_crash.revision, pre_crash_revision,
        "a crash must not move the revision, got {after_crash:?}"
    );
    assert_eq!(
        after_crash.attempt_id.as_deref(),
        Some(attempt_id.as_str()),
        "the interrupted attempt must still be named, got {after_crash:?}"
    );

    // ---- phase 2: a new Host over the SAME database ----------------------
    let second = SecondPhaseHost::start(&dir);
    let token_b = second.bootstrap();

    let recovered = persisted(&db, "run-1");

    // Recovery restates the status it found and records that the outcome is
    // unknown; it never claims a transition it cannot prove.
    assert_eq!(
        recovered.status, "running",
        "recovery must not invent a status, got {recovered:?}"
    );
    assert_eq!(
        recovered.recovery_state.as_deref(),
        Some("outcome_unknown"),
        "recovery must mark the outcome unknown, got {recovered:?}"
    );
    assert_eq!(
        recovered.cancel_requested, 1,
        "recovery must preserve the cancellation request, got {recovered:?}"
    );
    assert_eq!(
        recovered.finished_at_ms, None,
        "recovery must not fabricate an ending, got {recovered:?}"
    );
    assert_eq!(
        recovered.attempt_id.as_deref(),
        Some(attempt_id.as_str()),
        "recovery must keep the interrupted attempt identity, got {recovered:?}"
    );
    assert_eq!(
        recovered.revision,
        pre_crash_revision + 1,
        "recovery bumps the revision exactly once ({} -> {}), got {recovered:?}",
        pre_crash_revision,
        recovered.revision
    );
    // The three states an unknown outcome must never become.
    assert_ne!(recovered.status, "cancelled", "unknown is not a cancellation");
    assert_ne!(recovered.status, "completed", "unknown is not a completion");
    assert_ne!(recovered.status, "failed", "unknown is not a failure");

    // ---- no re-dispatch, no fabricated result ---------------------------
    assert_eq!(
        count_results(&db, "run-1"),
        pre_crash_results,
        "recovery must not deliver a result"
    );
    // Give the second runtime a moment to show it does not pick the run up, then
    // assert it still has not been dispatched.
    std::thread::sleep(Duration::from_millis(500));
    let settled = persisted(&db, "run-1");
    assert_eq!(
        settled.status, "running",
        "an unknown-outcome run must not be re-dispatched, got {settled:?}"
    );
    assert_eq!(
        settled.revision, recovered.revision,
        "nothing may touch the row after recovery, got {settled:?}"
    );

    // ---- the API agrees with the database -------------------------------
    let (api_status, api_body) = second.request("GET", "/api/v1/agent-runs/run-1", "", &token_b);
    assert_eq!(api_status, 200, "{api_body}");
    assert!(
        api_body.contains("\"recovery_state\":\"outcome_unknown\""),
        "the API must expose the unknown marker: {api_body}"
    );
    assert!(
        api_body.contains("\"cancel_requested\":true"),
        "the API must expose the preserved request: {api_body}"
    );
    assert!(
        api_body.contains("\"finished_at_ms\":null"),
        "the API must expose the missing finish time: {api_body}"
    );

    println!("P13A41_OK dir={}", dir.display());
    println!("P13A41_ATTEMPT={attempt_id}");
    println!("P13A41_REVISION={pre_crash_revision}->{}", recovered.revision);

    // Success: every handle is closed, so the isolated directory can go.
    drop(second);
    drop(first);
    let _ = std::fs::remove_dir_all(&dir);
}
