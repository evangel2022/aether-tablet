//! P2.2.3-R2: real `aether-host` failure exit closure.
//!
//! Built with `--features aether-host/test-close-failure` so the production host
//! binary contains the test-only failing-close selection. The default build has
//! no such code path.

#![cfg(windows)]
#![cfg(feature = "test-close-failure")]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn host_bin() -> &'static str {
    env!("CARGO_BIN_EXE_aether-core")
}

fn child_bin() -> &'static str {
    env!("CARGO_BIN_EXE_b4c-child")
}

fn unique_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aether-p223r2-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn run_child(args: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(child_bin())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run child");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).to_string(),
    )
}

struct Host {
    child: Child,
    reader: BufReader<std::process::ChildStdout>,
    log: String,
}

impl Host {
    fn spawn(dir: &Path) -> Self {
        let mut child = Command::new(host_bin())
            .arg("run")
            .env("AETHER_DATA_DIR", dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn host");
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
fn p223r2_host_reports_close_failure_and_exits_nonzero() {
    let dir = unique_dir("exit");
    let db = dir.join("state.sqlite3");
    let db_str = db.to_string_lossy().to_string();

    let (init_code, init_out) = run_child(&["--mode", "init", "--db", &db_str]);
    println!("INIT code={init_code:?} out={init_out}");
    assert_eq!(init_code, Some(0));

    let mut host = Host::spawn(&dir);
    let pid = host.child.id();
    println!("HOST_PID={pid}");
    assert!(host.wait_for("host_state=Running", Duration::from_secs(20)));
    assert!(host.log.contains("recovery_admission decision=NotRequired"));
    assert!(host.wait_for("test_close_failure_armed", Duration::from_secs(20)));
    assert!(
        host.child.try_wait().expect("try_wait").is_none(),
        "host must still be alive before shutdown is requested"
    );

    // Close stdin: the host requests shutdown and runs the failing close path.
    drop(host.child.stdin.take());
    host.drain_remaining();
    let status = host.child.wait().expect("wait host");
    println!("HOST_EXIT={status:?}");

    // Store close failure evidence and RuntimeReport evidence.
    assert!(
        host.log.contains("shutdown_outcome=fail_closed"),
        "{}",
        host.log
    );
    assert!(
        host.log.contains("shutdown_store_close=fail_closed"),
        "{}",
        host.log
    );
    assert!(
        host.log.contains("incomplete=false"),
        "queue drain must complete: {}",
        host.log
    );
    assert!(!host.log.contains("shutdown_outcome=store_closed"));

    // Exit code must be the failure code 4, never 0.
    assert_eq!(status.code(), Some(4), "host log={}", host.log);

    // After the process exited the OS released the WriterLock.
    let (open_code, open_out) = run_child(&["--mode", "open", "--db", &db_str]);
    println!("OPEN code={open_code:?} out={open_out}");
    assert_eq!(open_code, Some(0));
    let epoch = open_out
        .split("EPOCH=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|v| v.parse::<u64>().ok())
        .expect("epoch");
    println!("EPOCH_AFTER_FAILED_SHUTDOWN={epoch}");
    assert!(epoch >= 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p223r2_writer_lock_held_while_failed_host_is_alive() {
    let dir = unique_dir("lock");
    let db = dir.join("state.sqlite3");
    let db_str = db.to_string_lossy().to_string();
    assert_eq!(run_child(&["--mode", "init", "--db", &db_str]).0, Some(0));

    // Host reaches Running and holds the Store. The failing close is only
    // triggered by stdin EOF, so the lock keep-alive check happens while the
    // process is still in its normal Running state.
    let mut host = Host::spawn(&dir);
    assert!(host.wait_for("host_state=Running", Duration::from_secs(20)));
    assert!(
        host.wait_for("runtime_state=Starting", Duration::from_secs(20)),
        "{}",
        host.log
    );
    assert!(host.child.try_wait().expect("try_wait").is_none());

    // Competing Core while the failed host is still alive must be refused.
    let (probe_code, probe_out) = run_child(&["--mode", "probe", "--db", &db_str]);
    println!("PROBE code={probe_code:?} out={probe_out}");
    assert_eq!(probe_code, Some(0));
    assert!(probe_out.contains("PROBE_ACQUIRE_ERROR"), "{probe_out}");
    assert!(probe_out.contains("AlreadyHeld"), "{probe_out}");
    assert!(probe_out.contains("32"), "{probe_out}");

    // Trigger the failing close, then terminate; the OS reclaims the lock.
    drop(host.child.stdin.take());
    assert!(
        host.wait_for("shutdown_outcome=fail_closed", Duration::from_secs(20)),
        "{}",
        host.log
    );
    assert_eq!(host.child.wait().expect("wait").code(), Some(4));
    host.drain_remaining();
    let (open_code, open_out) = run_child(&["--mode", "open", "--db", &db_str]);
    println!("OPEN code={open_code:?} out={open_out}");
    assert_eq!(open_code, Some(0), "{open_out}");

    let _ = std::fs::remove_dir_all(&dir);
}
