//! B4c real detached Core lifecycle acceptance.
//!
//! Spawns the real `b4c-child` binary which uses `PersistentCore` +
//! `WindowsPlatform`; no mock platform and no lock-only shortcut.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn child_bin() -> &'static str {
    env!("CARGO_BIN_EXE_b4c-child")
}

fn unique_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aether-b4c-core-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn spawn(mode: &str, db: &Path, ready: Option<&Path>, release: Option<&Path>) -> Child {
    let mut command = Command::new(child_bin());
    command
        .arg("--mode")
        .arg(mode)
        .arg("--db")
        .arg(db)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(ready) = ready {
        command.arg("--ready").arg(ready);
    }
    if let Some(release) = release {
        command.arg("--release").arg(release);
    }
    command.spawn().expect("spawn b4c-child")
}

fn wait_ready(path: &Path) -> String {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        if let Ok(content) = std::fs::read_to_string(path) {
            return content;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("child not ready: {}", path.display());
}

fn init_db(db: &Path) {
    let output = Command::new(child_bin())
        .arg("--mode")
        .arg("init")
        .arg("--db")
        .arg(db)
        .output()
        .expect("init child");
    assert!(
        output.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn run_output(mode: &str, db: &Path) -> std::process::Output {
    Command::new(child_bin())
        .arg("--mode")
        .arg(mode)
        .arg("--db")
        .arg(db)
        .output()
        .expect("run b4c-child")
}

#[test]
fn b4c_t05_shutdown_while_alive_keeps_lock() {
    let dir = unique_dir("t05");
    let db = dir.join("core.sqlite");
    init_db(&db);
    let ready = dir.join("a.ready");
    let mut a = spawn("shutdown", &db, Some(&ready), None);
    let ready_text = wait_ready(&ready);
    assert!(ready_text.contains("mode=shutdown"));

    let probe = run_output("probe", &db);
    let stdout = String::from_utf8_lossy(&probe.stdout);
    println!("T05_READY={ready_text}");
    println!("T05_PROBE_EXIT={:?} STDOUT={stdout}", probe.status);
    assert!(
        stdout.contains("AlreadyHeld") && stdout.contains("32"),
        "expected real sharing violation evidence: {stdout}"
    );

    a.kill().expect("kill shutdown child");
    let status = a.wait().expect("wait");
    println!("T05_CHILD_EXIT={status:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b4c_t08_recovery_barrier_blocks_then_allows() {
    let dir = unique_dir("t08");
    let db = dir.join("core.sqlite");
    init_db(&db);
    let ready = dir.join("barrier.ready");
    let release = dir.join("barrier.release");
    let child = spawn("barrier", &db, Some(&ready), Some(&release));
    let ready_text = wait_ready(&ready);
    std::fs::write(&release, "go").expect("release");
    let output = child.wait_with_output().expect("barrier child output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!("T08_READY={ready_text}");
    println!("T08_STDOUT={stdout}");
    assert!(stdout.contains("BARRIER_BEFORE_BUSINESS=Ok(Denied)"));
    assert!(stdout.contains("BARRIER_BEFORE_DISPATCH=Ok(Denied)"));
    assert!(stdout.contains("BARRIER_AFTER_BUSINESS=Ok(Allowed)"));
    assert!(stdout.contains("BARRIER_AFTER_DISPATCH=Ok(Allowed)"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b4c_t11_forced_kill_restart_advances_epoch_and_runs_startup() {
    let dir = unique_dir("t11");
    let db = dir.join("core.sqlite");
    init_db(&db);
    let ready = dir.join("a.ready");
    let mut a = spawn("hold", &db, Some(&ready), None);
    let ready_text = wait_ready(&ready);
    let epoch_a = ready_text
        .split("epoch=")
        .nth(1)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .expect("epoch A");
    println!("T11_A_READY={ready_text} EPOCH={epoch_a}");
    a.kill().expect("force kill A");
    let status = a.wait().expect("wait A");
    println!("T11_A_EXIT={status:?}");

    let b = run_output("open", &db);
    let stdout = String::from_utf8_lossy(&b.stdout);
    println!("T11_B_EXIT={:?} STDOUT={stdout}", b.status);
    assert!(b.status.success(), "child B failed: {stdout}");
    let epoch_b = stdout
        .split("EPOCH=")
        .nth(1)
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .expect("epoch B");
    assert!(
        epoch_b > epoch_a,
        "epoch must advance: {epoch_a} -> {epoch_b}"
    );
    assert!(stdout.contains("CHILD_STARTUP_BARRIER=PASSED"));
    println!("T11_EPOCH={epoch_a}->{epoch_b}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b4c_t09_missing_identity_fails_closed() {
    let dir = unique_dir("t09");
    let db = dir.join("fresh.sqlite");
    let output = run_output("hold", &db);
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!("T09_MISSING_EXIT={:?} STDOUT={stdout}", output.status);
    assert!(!output.status.success());
    assert!(
        stdout.contains("identity missing"),
        "expected identity missing: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn b4c_t09_identity_mismatch_fails_closed() {
    let dir = unique_dir("t09-mismatch");
    let db = dir.join("core.sqlite");
    init_db(&db);
    let output = Command::new(child_bin())
        .arg("--mode")
        .arg("hold")
        .arg("--db")
        .arg(&db)
        .arg("--system-id")
        .arg("different-system")
        .output()
        .expect("mismatch child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!("T09_MISMATCH_EXIT={:?} STDOUT={stdout}", output.status);
    assert!(!output.status.success());
    assert!(
        stdout.contains("identity mismatch"),
        "expected identity mismatch: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
