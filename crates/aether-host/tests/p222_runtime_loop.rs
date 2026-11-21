//! P2.2.2 real Windows runtime loop acceptance.

#![cfg(windows)]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn host_bin() -> &'static str {
    env!("CARGO_BIN_EXE_aether-core")
}

fn unique_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aether-p222-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn spawn_run(dir: &PathBuf) -> (Child, BufReader<std::process::ChildStdout>) {
    let mut child = Command::new(host_bin())
        .arg("run")
        .env("AETHER_DATA_DIR", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn host");
    let stdout = child.stdout.take().expect("stdout");
    (child, BufReader::new(stdout))
}

fn wait_line(
    reader: &mut BufReader<std::process::ChildStdout>,
    needle: &str,
    timeout: Duration,
) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return false;
        }
        print!("{line}");
        if line.contains(needle) {
            return true;
        }
    }
    false
}

#[test]
fn p222_runtime_runs_without_stdin_and_stops_on_eof() {
    let dir = unique_dir("loop");
    let (mut child, mut reader) = spawn_run(&dir);
    assert!(wait_line(
        &mut reader,
        "host_state=Running",
        Duration::from_secs(20)
    ));
    let pid = child.id();
    println!("RUNTIME_PID={pid}");

    // Runtime must stay alive while stdin is still open (no stdin dependency).
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "runtime exited while running"
    );

    // Close stdin -> controlled shutdown request -> Stopped -> host exits.
    drop(child.stdin.take());
    let mut tail = String::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        print!("{line}");
        tail.push_str(&line);
        if line.contains("host_state=Exiting") {
            break;
        }
    }
    let status = child.wait().expect("wait host");
    println!("RUNTIME_EXIT={status:?}");
    assert!(tail.contains("runtime_terminal=Stopped"), "tail={tail}");
    assert!(tail.contains("shutdown_begin"));
    // The `test-close-failure` feature makes the P2.2.3-R2 harness exercise the
    // failure exit path (4); the default build exits 0.
    #[cfg(feature = "test-close-failure")]
    assert_eq!(status.code(), Some(4));
    #[cfg(not(feature = "test-close-failure"))]
    assert_eq!(status.code(), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p222_second_host_rejected_while_runtime_running() {
    let dir = unique_dir("second");
    let (mut child, mut reader) = spawn_run(&dir);
    assert!(wait_line(
        &mut reader,
        "host_state=Running",
        Duration::from_secs(20)
    ));

    let second = Command::new(host_bin())
        .arg("run")
        .env("AETHER_DATA_DIR", &dir)
        .stdin(Stdio::null())
        .output()
        .expect("second host");
    let out = String::from_utf8_lossy(&second.stdout);
    let err = String::from_utf8_lossy(&second.stderr);
    println!("SECOND_EXIT={:?} OUT={out} ERR={err}", second.status);
    assert_eq!(second.status.code(), Some(3));
    assert!(out.contains("host_state=StartupFailed"));
    assert!(err.contains("AlreadyHeld") || err.contains("32"));

    drop(child.stdin.take());
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p222_runtime_reaches_running_only_after_recovery_not_required() {
    let dir = unique_dir("admission");
    let (mut child, mut reader) = spawn_run(&dir);
    let mut log = String::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        print!("{line}");
        log.push_str(&line);
        if line.contains("host_state=Running") {
            break;
        }
    }
    assert!(log.contains("recovery_admission decision=NotRequired"));
    assert!(log.contains("startup_epoch="));
    assert!(log.contains("host_state=Running"));
    drop(child.stdin.take());
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
