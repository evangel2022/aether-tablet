//! P2.2.3-R1 shutdown failure-path acceptance (real Windows subprocesses).
//!
//! Requires the `test-close-failure` cargo feature, which enables the
//! `close-failure` mode of the `b4c-child` test harness binary. Production
//! binaries never compile that feature, so no user-reachable fault switch
//! exists.

#![cfg(windows)]
#![cfg(feature = "test-close-failure")]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn child_bin() -> &'static str {
    env!("CARGO_BIN_EXE_b4c-child")
}

fn unique_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aether-p223r1-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn run_to_output(args: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(child_bin())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run child");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    (output.status.code(), stdout)
}

struct Held {
    child: Child,
    reader: BufReader<std::process::ChildStdout>,
    log: String,
}

impl Held {
    fn spawn(dir: &Path, mode: &str) -> Self {
        let mut child = Command::new(child_bin())
            .args(["--mode", mode])
            .arg("--db")
            .arg(dir.join("state.sqlite3"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child");
        let stdout = child.stdout.take().expect("stdout");
        Self {
            child,
            reader: BufReader::new(stdout),
            log: String::new(),
        }
    }

    fn wait_for(&mut self, needle: &str, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            let mut line = String::new();
            if self.reader.read_line(&mut line).unwrap_or(0) == 0 {
                return false;
            }
            print!("{line}");
            self.log.push_str(&line);
            if line.contains(needle) {
                return true;
            }
        }
        false
    }

    fn drain_remaining(&mut self) {
        let mut line = String::new();
        while self.reader.read_line(&mut line).unwrap_or(0) > 0 {
            print!("{line}");
            self.log.push_str(&line);
            line.clear();
        }
    }
}

#[test]
fn p223r1_close_failure_keeps_lock_and_reports_failure() {
    let dir = unique_dir("close-failure");
    let db = dir.join("state.sqlite3");
    let db_str = db.to_string_lossy().to_string();

    // Real initializer, real database.
    let (code, out) = run_to_output(&["--mode", "init", "--db", &db_str]);
    println!("INIT code={code:?} out={out}");
    assert_eq!(code, Some(0));

    // Host-like process: open, inject close failure, stay alive.
    let mut host = Held::spawn(&dir, "close-failure");
    assert!(host.wait_for("MODE=close-failure", Duration::from_secs(20)));
    assert!(
        host.wait_for(
            "CHILD_SHUTDOWN_OUTCOME=\"fail_closed\"",
            Duration::from_secs(20)
        ),
        "{}",
        host.log
    );
    println!("HOST_LOG={}", host.log);
    assert!(
        host.wait_for(
            "CHILD_REPEAT_OUTCOME=\"fail_closed\"",
            Duration::from_secs(20)
        ),
        "{}",
        host.log
    );
    assert!(host.log.contains("CHILD_STORE_OPEN=false"), "{}", host.log);
    // Store close failure always yields a fail-closed outcome; the Core gate\n    // lifecycle is ShuttingDown because begin_shutdown is irreversible.\n    assert!(host.log.contains("CHILD_LIFECYCLE=ShuttingDown"), "{}", host.log);

    // While the failed-shutdown process is alive, a second Core must NOT be
    // able to take the process WriterLock.
    let (probe_code, probe_out) = run_to_output(&["--mode", "probe", "--db", &db_str]);
    println!("PROBE code={probe_code:?} out={probe_out}");
    assert_eq!(probe_code, Some(0), "probe should report the held lock");
    assert!(
        probe_out.contains("PROBE_ACQUIRE_ERROR"),
        "second Core must not acquire the lock: {probe_out}"
    );
    assert!(
        probe_out.contains("AlreadyHeld"),
        "expected sharing violation: {probe_out}"
    );

    // Let the process exit; the OS must reclaim the WriterLock.
    host.child.kill().expect("terminate child");
    let _ = host.child.wait();
    host.drain_remaining();

    // After termination the lock is released: a fresh Core can open the DB.
    let (open_code, open_out) = run_to_output(&["--mode", "open", "--db", &db_str]);
    println!("OPEN code={open_code:?} out={open_out}");
    assert_eq!(open_code, Some(0), "{open_out}");
    assert!(open_out.contains("MODE=open"));

    // Epoch must have advanced across the restart.
    let epoch = open_out
        .split("EPOCH=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .expect("epoch");
    println!("EPOCH_AFTER_FAILED_SHUTDOWN={epoch}");
    assert!(epoch >= 2);

    let _ = std::fs::write(dir.join("done"), b"");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p223r1_handshake_uses_ready_file_not_sleep() {
    let dir = unique_dir("handshake");
    let db = dir.join("state.sqlite3");
    let db_str = db.to_string_lossy().to_string();
    let (code, _) = run_to_output(&["--mode", "init", "--db", &db_str]);
    assert_eq!(code, Some(0));

    let ready = dir.join("ready.txt");
    let ready_str = ready.to_string_lossy().to_string();
    let mut host = Command::new(child_bin())
        .args(["--mode", "close-failure"])
        .arg("--db")
        .arg(&db_str)
        .args(["--ready", &ready_str])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn");
    // Deterministic readiness: the child writes the ready marker after opening.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) && !ready.exists() {
        std::thread::yield_now();
    }
    assert!(ready.exists(), "child never signalled readiness");
    let (probe_code, probe_out) = run_to_output(&["--mode", "probe", "--db", &db_str]);
    println!("PROBE code={probe_code:?} out={probe_out}");
    assert_eq!(probe_code, Some(0));
    assert!(probe_out.contains("AlreadyHeld"));

    let _ = host.kill();
    let _ = host.wait();
    let _ = std::fs::write(dir.join("done"), b"");
    let _ = std::fs::remove_dir_all(&dir);
}

#[allow(dead_code)]
fn write_marker(path: &Path, bytes: &[u8]) {
    let mut file = std::fs::File::create(path).expect("marker");
    let _ = file.write_all(bytes);
}
