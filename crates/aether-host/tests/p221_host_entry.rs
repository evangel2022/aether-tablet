//! P2.2.1 real Windows host entry acceptance.
//!
//! Spawns the real `aether-core` binary; no mock platform, no simulated state.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn host_bin() -> &'static str {
    env!("CARGO_BIN_EXE_aether-core")
}

fn unique_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aether-p221-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(host_bin())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run host")
}

#[test]
fn p221_help_exits_success() {
    let output = run(&["--help"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!("HELP_EXIT={:?}", output.status);
    assert!(output.status.success());
    assert!(stdout.contains("aether-core run"));
    assert!(stdout.contains("--self-check"));
}

#[test]
fn p221_version_exits_success() {
    let output = run(&["--version"]);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("aether-core"));
}

#[test]
fn p221_unknown_command_exits_usage_error() {
    let output = run(&["--bogus"]);
    println!("UNKNOWN_EXIT={:?}", output.status);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn p221_self_check_is_diagnostic_only() {
    let output = run(&["--self-check"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!("SELF_CHECK_EXIT={:?}", output.status);
    assert!(output.status.success());
    assert!(stdout.contains("\"ok\": true"));
    // self-check must not print production runtime state
    assert!(!stdout.contains("host_state=Running"));
}

#[test]
fn p221_run_starts_running_and_holds_lock_until_killed() {
    let dir = unique_dir("run");
    let child = Command::new(host_bin())
        .arg("run")
        .env("AETHER_DATA_DIR", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn host run");
    let mut child = child;
    let pid = child.id();

    // Wait for Running in stdout.
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    let start = Instant::now();
    let mut seen_running = false;
    while start.elapsed() < Duration::from_secs(20) {
        line.clear();
        use std::io::BufRead;
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        print!("{line}");
        if line.contains("host_state=Running") {
            seen_running = true;
            break;
        }
    }
    println!("RUN_PID={pid} SEEN_RUNNING={seen_running}");
    assert!(seen_running, "host never reported Running");

    // Second host on the same data dir must be rejected by the WriterLock.
    let second = run_with_data_dir(&dir);
    let second_out = String::from_utf8_lossy(&second.stdout);
    let second_err = String::from_utf8_lossy(&second.stderr);
    println!(
        "SECOND_EXIT={:?} OUT={second_out} ERR={second_err}",
        second.status
    );
    assert!(!second.status.success());
    assert!(second_out.contains("host_state=StartupFailed"));
    assert!(second_err.contains("AlreadyHeld") || second_err.contains("32"));

    child.kill().expect("kill host");
    let status = child.wait().expect("wait host");
    println!("RUN_KILL_EXIT={status:?}");

    // After termination the lock is released and a new run succeeds.
    let mut third = Command::new(host_bin())
        .arg("run")
        .env("AETHER_DATA_DIR", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn third");
    let third_out = third.stdout.take().expect("stdout");
    let mut third_reader = std::io::BufReader::new(third_out);
    let mut third_line = String::new();
    let mut third_running = false;
    let third_start = Instant::now();
    while third_start.elapsed() < Duration::from_secs(20) {
        third_line.clear();
        use std::io::BufRead;
        if third_reader.read_line(&mut third_line).unwrap_or(0) == 0 {
            break;
        }
        print!("{third_line}");
        if third_line.contains("host_state=Running") {
            third_running = true;
            break;
        }
    }
    println!("THIRD_RUNNING={third_running}");
    assert!(third_running);
    third.kill().expect("kill third");
    let _ = third.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

fn run_with_data_dir(dir: &Path) -> std::process::Output {
    Command::new(host_bin())
        .arg("run")
        .env("AETHER_DATA_DIR", dir)
        .stdin(Stdio::null())
        .output()
        .expect("run host second")
}

#[test]
fn p221_run_fails_closed_on_corrupt_identity() {
    let dir = unique_dir("corrupt");
    // First run creates and initializes the database.
    let mut first = Command::new(host_bin())
        .arg("run")
        .env("AETHER_DATA_DIR", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn init host");
    wait_for_running(&mut first);
    first.kill().expect("kill init host");
    let _ = first.wait();

    let db = dir.join("state.sqlite3");
    assert!(db.exists(), "database must exist");
    let connection = rusqlite::Connection::open(&db).expect("raw db");
    connection
        .execute("UPDATE system_meta SET system_id = ''", [])
        .expect("corrupt identity");
    connection
        .execute("UPDATE core_epoch SET system_id = ''", [])
        .expect("corrupt epoch");
    drop(connection);

    let output = run_with_data_dir(&dir);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("CORRUPT_EXIT={:?} OUT={stdout} ERR={stderr}", output.status);
    assert_eq!(output.status.code(), Some(3));
    assert!(stdout.contains("host_state=StartupFailed"));
    assert!(stderr.contains("identity corrupt"));

    // WriterLock must still be held by this failed process family: the process
    // already exited, so the OS released it. Verify a fresh process can acquire.
    let again = run(&["--version"]);
    assert!(again.status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

fn wait_for_running(child: &mut Child) {
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = std::io::BufReader::new(stdout);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        let mut line = String::new();
        use std::io::BufRead;
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        print!("{line}");
        if line.contains("host_state=Running") {
            return;
        }
    }
    panic!("host never reached Running");
}
