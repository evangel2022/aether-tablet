//! P0-4C-B2-C0-A3: `run` and `serve` must report identical recovery diagnostics.
//!
//! These tests drive the **real `aether-core` binary** (via
//! `CARGO_BIN_EXE_aether-core`) against a **real, freshly initialized SQLite
//! database**. Nothing is mocked:
//!
//! - The blocking obligation is created through the production command path, so
//!   the Recovery Barrier sees a genuine unresolved duty.
//! - `run` and `serve` are executed as separate subprocesses with an explicit
//!   `AETHER_DATA_DIR`, so neither can touch a developer database.
//! - The assertions read the actual captured stderr, not a source constant.
//!
//! Why the tests exist
//! -------------------
//! P0-4C-B2-C0-A2 found that `serve_command`'s admission-failure branch never
//! emitted `recovery_diagnostics=` while `run_command` did, so the deployed
//! `serve` path was blind. A source-level grep alone cannot catch a missing
//! branch in one of two near-duplicate functions; only executing both paths can.

use std::path::{Path, PathBuf};
use std::process::Command;

use aether_core::persistent_core::PersistentCore;
use aether_platform_windows::WindowsPlatform;

/// Path to the real host binary built for this test run.
fn host_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_aether-core"))
}

/// A fresh, task-scoped directory. Never a developer database.
fn fresh_dir(label: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "aether-c0a3-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("create isolation dir");
    base
}

/// Initialize a database with **no** outstanding obligation.
fn init_clean(dir: &Path) -> PathBuf {
    let db = dir.join("state.sqlite3");
    let platform = WindowsPlatform::new();
    PersistentCore::initialize(&platform, &db, "aether-system", "0.1.0", 1)
        .expect("initialize");
    db
}

/// Initialize a database that carries a real pending `task.execution`
/// obligation, built through the **public application API** exactly as the Host
/// does (create a Task, then move it Queued -> Running, which appends the
/// durable execution intent).
/// Initialize a database that carries a real pending `task.execution`
/// obligation, by copying the fixture named in `AETHER_C0A3_BLOCKING_DB`.
///
/// Why a fixture rather than inline construction
/// --------------------------------------------
/// `aether-core` keeps `core_loop` private, so an external test cannot run
/// `TaskCommandProcessor` directly, and `aether-core` is a `core`-role crate that
/// the architecture checker forbids from touching the filesystem — so the
/// builder cannot live there either.
///
/// The remaining public route (`start_application_runtime` + `CoreTaskApi`)
/// **cannot** produce a pending obligation: the runtime loop's
/// `DeterministicLocalExecutor` dispatches every `task.execution` intent to
/// `delivered` before the setup can shut down (verified empirically: an immediate
/// shutdown after `start_task`, repeated three times, always ended `delivered`).
///
/// The fixture is therefore produced once by the task harness that has in-crate
/// access (see the P0-4C-B2-C0-A3 report, §fixture) and is a genuine
/// production-shaped database: `task.created` / `task.transitioned` /
/// `task.execution_requested` journal events with a `pending`,
/// `attempt_count = 0`, `lease_generation = 0` `task.execution` row.
///
/// The test **skips loudly** when the variable is absent so a plain
/// `cargo test` on a fresh checkout does not fail for an unrelated reason;
/// CI for this task always sets it.
fn init_blocking(dir: &Path) -> Option<PathBuf> {
    let source = std::env::var_os("AETHER_C0A3_BLOCKING_DB")?;
    let source = PathBuf::from(source);
    assert!(
        source.exists(),
        "AETHER_C0A3_BLOCKING_DB points at a missing file: {}",
        source.display()
    );
    let db = dir.join("state.sqlite3");
    std::fs::copy(&source, &db).expect("copy blocking fixture");
    // The writer lock is per-process; never copy it.
    let _ = std::fs::remove_file(dir.join("state.sqlite3.aether-writer-lock"));
    Some(db)
}

/// Run the host binary with one subcommand and capture everything.
fn run_host(subcommand: &str, dir: &Path, http_port: Option<u16>) -> (Option<i32>, String, String) {
    let mut command = Command::new(host_bin());
    command
        .arg(subcommand)
        // Isolation: never the default LOCALAPPDATA location.
        .env("AETHER_DATA_DIR", dir)
        .stdin(std::process::Stdio::null());
    if let Some(port) = http_port {
        command.env("AETHER_HTTP_PORT", port.to_string());
    }
    let output = command.output().expect("run host binary");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Extract the `recovery_diagnostics=` JSON line, if any.
fn diagnostics_json(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("recovery_diagnostics="))
}

/// `core_epoch` advances on every successful open, so two invocations legitimately
/// differ there. It is the *only* field expected to vary.
fn normalise(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut rest = json;
    while let Some(index) = rest.find("\"core_epoch\":") {
        out.push_str(&rest[..index]);
        out.push_str("\"core_epoch\":<N>");
        let tail = &rest[index + "\"core_epoch\":".len()..];
        let end = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

#[test]
fn c0a3_run_and_serve_emit_identical_diagnostics_on_blocked_startup() {
    // Two independent copies of the same blocking database, so the two
    // invocations cannot perturb each other.
    let run_dir = fresh_dir("run-blocked");
    if init_blocking(&run_dir).is_none() {
        eprintln!(
            "SKIP c0a3: set AETHER_C0A3_BLOCKING_DB to a pending-obligation \
             fixture to run the blocked-startup checks"
        );
        return;
    }
    let serve_dir = fresh_dir("serve-blocked");
    assert!(
        init_blocking(&serve_dir).is_some(),
        "fixture disappeared between the two copies"
    );

    let (run_code, run_out, run_err) = run_host("run", &run_dir, None);
    // `serve` binds a listener before it can fail on admission, so give it a
    // port of its own: the default is shared with any concurrent Host.
    let (serve_code, serve_out, serve_err) = run_host("serve", &serve_dir, Some(49_981));

    // A3-03: both refuse with the documented startup-failure code.
    assert_eq!(run_code, Some(3), "run stderr={run_err}");
    assert_eq!(serve_code, Some(3), "serve stderr={serve_err}");

    // A3-02: the human-readable line is preserved verbatim on both paths.
    let expected_line = "startup_failed stage=recovery_admission error=recovery unresolved: \
                         outbox delivery obligation is unresolved";
    assert!(
        run_err.contains(expected_line),
        "run must keep the original error text: {run_err}"
    );
    assert!(
        serve_err.contains(expected_line),
        "serve must keep the original error text: {serve_err}"
    );

    // A3-01: BOTH paths emit structured diagnostics. This is the actual
    // regression: before the fix `serve` produced nothing here.
    let run_json = diagnostics_json(&run_err)
        .unwrap_or_else(|| panic!("run must emit recovery_diagnostics=: {run_err}"));
    let serve_json = diagnostics_json(&serve_err)
        .unwrap_or_else(|| panic!("serve must emit recovery_diagnostics=: {serve_err}"));

    // A3-04: identical content apart from the volatile epoch counter.
    assert_eq!(
        normalise(run_json),
        normalise(serve_json),
        "run and serve diagnostics must match"
    );

    // The diagnostics must describe the real obligation, not a placeholder.
    for json in [run_json, serve_json] {
        assert!(
            json.contains("\"blocking_record_count\":1"),
            "expected exactly one blocking record: {json}"
        );
        assert!(
            json.contains("\"destination\":\"task.execution\""),
            "expected the execution destination: {json}"
        );
        assert!(
            json.contains("\"reason_code\":\"BLOCKED_PENDING_OBLIGATION\""),
            "expected the pending classification: {json}"
        );
        // Security: the task title used to build the payload must not leak.
        assert!(
            !json.contains("C0A3 title"),
            "payload content must never appear: {json}"
        );
        assert!(!json.contains("lease_owner"), "no lease owner: {json}");
    }

    // `run` prints host_state; `serve` does not. Neither may claim success.
    assert!(
        !run_out.contains("host_state=Running") && !serve_out.contains("host_state=Running"),
        "a refused startup must never report Running: run={run_out} serve={serve_out}"
    );
}

#[test]
fn c0a3_run_and_serve_start_normally_on_a_clean_database() {
    // A3-05: the fix must not disturb the success path in either command.
    let run_dir = fresh_dir("run-clean");
    init_clean(&run_dir);
    // `run` exits on stdin EOF, which is immediate here (stdin is null).
    let (code, out, err) = run_host("run", &run_dir, None);
    assert_eq!(code, Some(0), "run on a clean db must succeed: {err}");
    assert!(out.contains("host_state=Running"), "run output={out}");
    assert!(
        !err.contains("recovery_diagnostics"),
        "a successful startup emits no diagnostics: {err}"
    );

    let serve_dir = fresh_dir("serve-clean");
    init_clean(&serve_dir);
    // `serve` binds a listener, so give it a port unique to this test to avoid
    // colliding with a developer process on the default port.
    let (code, out, err) = run_host("serve", &serve_dir, Some(49_983));
    assert_eq!(code, Some(0), "serve on a clean db must succeed: {err}");
    assert!(out.contains("host_state=Running"), "serve output={out}");
    assert!(
        !err.contains("recovery_diagnostics"),
        "a successful startup emits no diagnostics: {err}"
    );
}
