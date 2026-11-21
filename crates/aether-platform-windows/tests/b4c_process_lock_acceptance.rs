//! B4c real-Windows cross-process WriterLock acceptance.
//!
//! The parent test spawns this same integration-test binary as a detached child
//! process. The child acquires the real Windows `WriterLock` and holds it. The
//! parent verifies exclusion, kills the child, and verifies OS handle release.
//!
//! This is lock-handle acceptance only. It is NOT proof of SQLite consistency
//! and it is NOT a mock.

#![cfg(windows)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use aether_platform_windows::WriterLock;

const CHILD_ENV: &str = "AETHER_B4C_LOCK_CHILD";
const READY_ENV: &str = "AETHER_B4C_LOCK_READY";
const DB_ENV: &str = "AETHER_B4C_LOCK_DB";

fn unique_dir(label: &str) -> PathBuf {
    let mut dir = std::env::temp_dir();
    dir.push(format!(
        "aether-b4c-accept-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Child mode. When the env var is absent this test is a no-op in the parent
/// test process.
#[test]
fn child_lock_holder() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let ready = PathBuf::from(std::env::var_os(READY_ENV).expect("ready path"));
    let db_path = PathBuf::from(std::env::var_os(DB_ENV).expect("db path"));
    let lock = WriterLock::acquire(aether_platform_api::writer_lock_path(&db_path))
        .expect("child acquires real Windows lock");
    std::fs::write(&ready, format!("pid={}", std::process::id())).expect("ready signal");
    // Hold the lock until the parent kills this process.
    std::thread::sleep(Duration::from_secs(120));
    drop(lock);
}

fn wait_for_ready(path: &PathBuf, timeout: Duration) -> Result<String, String> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Ok(content) = std::fs::read_to_string(path) {
            return Ok(content);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!("child did not become ready: {}", path.display()))
}

#[test]
fn b4c_real_windows_process_lock_exclusion_and_release() {
    let dir = unique_dir("lock");
    let db_path = dir.join("process.db");
    let ready = dir.join("ready.txt");

    let mut child = Command::new(std::env::current_exe().expect("current exe"))
        .arg("--exact")
        .arg("child_lock_holder")
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .env(READY_ENV, &ready)
        .env(DB_ENV, &db_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn detached child");
    let child_pid = child.id();
    let ready_line = wait_for_ready(&ready, Duration::from_secs(15)).expect("child ready");

    let lock_path = aether_platform_api::writer_lock_path(&db_path);
    let err = WriterLock::acquire(&lock_path)
        .expect_err("parent must not acquire while child holds the lock");
    println!("T10_CHILD_PID={child_pid} READY={ready_line} PARENT_ACQUIRE={err:?}");
    assert!(
        err.os_code() == Some(32) || err.os_code() == Some(33),
        "expected ERROR_SHARING_VIOLATION/ERROR_LOCK_VIOLATION, got {err:?}"
    );

    child.kill().expect("kill detached child");
    let status = child.wait().expect("wait killed child");
    println!("T10_CHILD_EXIT={status:?}");

    let lock = WriterLock::acquire(&lock_path).expect("lock becomes acquirable after kill");
    println!("T06_ACQUIRE_AFTER_KILL=ok pid={}", std::process::id());
    drop(lock);
    println!("T06_HANDLE_RECORDED_RELEASE_IS_NOT_SQLITE_CONSISTENCY_PROOF");
    let _ = std::fs::remove_dir_all(&dir);
}
