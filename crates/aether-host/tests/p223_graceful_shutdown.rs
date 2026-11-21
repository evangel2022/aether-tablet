//! P2.2.3 graceful shutdown acceptance with real Windows subprocesses.

#![cfg(windows)]
// The P2.2.3-R2 harness feature forces the failure exit path, so the graceful
// success expectations only hold for the default build.
#![cfg(not(feature = "test-close-failure"))]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn host_bin() -> &'static str {
    env!("CARGO_BIN_EXE_aether-core")
}

fn unique_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aether-p223-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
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

    fn close_stdin(&mut self) {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = stdin.write_all(b"\n");
            let _ = stdin.flush();
        }
        drop(self.child.stdin.take());
    }
}

#[test]
fn p223_graceful_shutdown_exits_zero_after_store_close() {
    let dir = unique_dir("graceful");
    let mut host = Host::spawn(&dir);
    assert!(host.wait_for("host_state=Running", Duration::from_secs(20)));

    host.close_stdin();
    host.drain_remaining();
    let status = host.child.wait().expect("wait");
    println!("GRACEFUL_EXIT={status:?}");
    assert_eq!(status.code(), Some(0));
    assert!(
        host.log.contains("shutdown_outcome=store_closed"),
        "{}",
        host.log
    );
    assert!(host.log.contains("incomplete=false"), "{}", host.log);
    assert!(host.log.contains("runtime_terminal=Stopped"));

    // After a clean Store close a fresh Core can open the same database.
    let mut restarted = Host::spawn(&dir);
    assert!(restarted.wait_for("host_state=Running", Duration::from_secs(20)));
    assert!(
        restarted
            .log
            .contains("recovery_admission decision=NotRequired"),
        "{}",
        restarted.log
    );
    restarted.close_stdin();
    restarted.drain_remaining();
    let status = restarted.child.wait().expect("wait restart");
    assert_eq!(status.code(), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p223_writer_lock_held_until_process_exit() {
    let dir = unique_dir("lock");
    let mut host = Host::spawn(&dir);
    assert!(host.wait_for("host_state=Running", Duration::from_secs(20)));

    // While the first host owns the Store, a second host must be refused.
    let second = Command::new(host_bin())
        .arg("run")
        .env("AETHER_DATA_DIR", &dir)
        .stdin(Stdio::null())
        .output()
        .expect("second host");
    let err = String::from_utf8_lossy(&second.stderr);
    println!("SECOND_EXIT={:?} ERR={err}", second.status);
    assert_eq!(second.status.code(), Some(3));

    host.close_stdin();
    host.drain_remaining();
    let status = host.child.wait().expect("wait");
    assert_eq!(status.code(), Some(0));

    // After the process exited, the OS released the WriterLock.
    let mut third = Host::spawn(&dir);
    assert!(third.wait_for("host_state=Running", Duration::from_secs(20)));
    third.close_stdin();
    third.drain_remaining();
    assert_eq!(third.child.wait().expect("wait third").code(), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p223_epoch_increments_across_restart() {
    let dir = unique_dir("epoch");
    let mut first = Host::spawn(&dir);
    assert!(first.wait_for("host_state=Running", Duration::from_secs(20)));
    let first_epoch = extract_epoch(&first.log).expect("first epoch");
    first.close_stdin();
    first.drain_remaining();
    assert_eq!(first.child.wait().expect("wait").code(), Some(0));

    let mut second = Host::spawn(&dir);
    assert!(second.wait_for("host_state=Running", Duration::from_secs(20)));
    let second_epoch = extract_epoch(&second.log).expect("second epoch");
    println!("EPOCH {first_epoch} -> {second_epoch}");
    assert!(second_epoch > first_epoch);
    second.close_stdin();
    second.drain_remaining();
    assert_eq!(second.child.wait().expect("wait").code(), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p223_forced_termination_releases_lock_and_bumps_epoch() {
    let dir = unique_dir("kill");
    let mut host = Host::spawn(&dir);
    assert!(host.wait_for("host_state=Running", Duration::from_secs(20)));
    let before = extract_epoch(&host.log).expect("epoch");
    host.child.kill().expect("kill");
    let _ = host.child.wait();

    let mut next = Host::spawn(&dir);
    assert!(next.wait_for("host_state=Running", Duration::from_secs(20)));
    let after = extract_epoch(&next.log).expect("epoch");
    println!("FORCED_EPOCH {before} -> {after}");
    assert!(after > before);
    next.close_stdin();
    next.drain_remaining();
    assert_eq!(next.child.wait().expect("wait").code(), Some(0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p223_self_check_stays_diagnostic_only() {
    let output = Command::new(host_bin())
        .arg("--self-check")
        .stdin(Stdio::null())
        .output()
        .expect("self-check");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success());
    assert!(!stdout.contains("host_state=Running"));
    assert!(!stdout.contains("shutdown_outcome"));
}

fn extract_epoch(log: &str) -> Option<u64> {
    log.lines()
        .find_map(|line| line.strip_prefix("startup_epoch="))
        .and_then(|value| value.trim().parse().ok())
}
