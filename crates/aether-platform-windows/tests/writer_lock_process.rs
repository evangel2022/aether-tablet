#![cfg(windows)]

//! Real cross-process writer-lock tests.
//!
//! These tests live in the platform adapter crate, outside `aether-core`, so
//! process/filesystem test code cannot leak into Core production boundaries.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_platform_api::writer_lock_path;
use aether_platform_windows::WriterLock;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-b3a-platform-{label}-{nanos}-{suffix}"))
}

fn test_dir(label: &str) -> PathBuf {
    let path = unique_path(label);
    std::fs::create_dir_all(&path).expect("create test dir");
    path
}

fn cleanup_dir(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let _ = std::fs::remove_dir(path);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

struct ChildGuard {
    child: Option<Child>,
    marker: PathBuf,
}

impl ChildGuard {
    fn spawn(lock_path: &Path, hold_ms: u64, label: &str) -> Self {
        let marker = unique_path(&format!("{label}-marker"));
        let exe = std::env::current_exe().expect("current test executable");
        let child = Command::new(exe)
            .args(["--exact", "child_hold_lock", "--nocapture"])
            .env("AETHER_B3A_CHILD_LOCK", lock_path)
            .env("AETHER_B3A_CHILD_MARKER", &marker)
            .env("AETHER_B3A_CHILD_HOLD_MS", hold_ms.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child test process");
        Self {
            child: Some(child),
            marker,
        }
    }

    fn wait_for_acquire(&self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if self.marker.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("child did not announce lock acquisition");
    }

    fn wait(mut self) {
        if let Some(mut child) = self.child.take() {
            child.wait().expect("child wait");
        }
    }

    fn kill(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.marker);
    }
}

#[test]
fn child_hold_lock() {
    let Some(lock_path) = std::env::var_os("AETHER_B3A_CHILD_LOCK") else {
        return;
    };
    let marker = std::env::var_os("AETHER_B3A_CHILD_MARKER").expect("child marker");
    let hold_ms = std::env::var("AETHER_B3A_CHILD_HOLD_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(5_000);
    let _lock = WriterLock::acquire(Path::new(&lock_path)).expect("child acquires lock");
    std::fs::write(&marker, b"acquired").expect("write child marker");
    std::thread::sleep(Duration::from_millis(hold_ms));
}

#[test]
fn first_process_acquires_and_normal_drop_releases() {
    let dir = test_dir("normal");
    let lock_path = dir.join("db.sqlite.aether-writer-lock");
    let first = WriterLock::acquire(&lock_path).expect("first acquire");
    drop(first);
    let second = WriterLock::acquire(&lock_path).expect("re-acquire after drop");
    let receipt = second.release();
    assert_eq!(receipt.lock_path, lock_path);
    assert!(lock_path.exists(), "lock file remains after release");
    cleanup_dir(&dir);
}

#[test]
fn second_process_is_denied() {
    let dir = test_dir("second-process");
    let lock_path = dir.join("db.sqlite.aether-writer-lock");
    let child = ChildGuard::spawn(&lock_path, 2_000, "second-process");
    child.wait_for_acquire();
    let error = WriterLock::acquire(&lock_path).expect_err("child owns lock");
    assert!(matches!(
        error,
        aether_platform_api::PlatformError::AlreadyHeld { .. }
    ));
    assert_eq!(error.os_code(), Some(32));
    child.wait();
    cleanup_dir(&dir);
}

#[test]
fn independent_paths_are_acquired_separately() {
    let dir = test_dir("independent");
    let first = WriterLock::acquire(dir.join("one.sqlite.aether-writer-lock")).expect("one");
    let second = WriterLock::acquire(dir.join("two.sqlite.aether-writer-lock")).expect("two");
    drop((first, second));
    cleanup_dir(&dir);
}

#[test]
fn child_normal_exit_releases_lock() {
    let dir = test_dir("child-exit");
    let lock_path = dir.join("db.sqlite.aether-writer-lock");
    let child = ChildGuard::spawn(&lock_path, 700, "child-exit");
    child.wait_for_acquire();
    let denied = WriterLock::acquire(&lock_path).expect_err("child owns lock");
    assert!(matches!(
        denied,
        aether_platform_api::PlatformError::AlreadyHeld { .. }
    ));
    child.wait();
    let acquired = WriterLock::acquire(&lock_path).expect("parent acquires after child exit");
    drop(acquired);
    assert!(lock_path.exists());
    cleanup_dir(&dir);
}

#[test]
fn child_forced_termination_releases_lock() {
    let dir = test_dir("child-crash");
    let lock_path = dir.join("db.sqlite.aether-writer-lock");
    let child = ChildGuard::spawn(&lock_path, 30_000, "child-crash");
    child.wait_for_acquire();
    let denied = WriterLock::acquire(&lock_path).expect_err("child owns lock");
    assert!(matches!(
        denied,
        aether_platform_api::PlatformError::AlreadyHeld { .. }
    ));
    child.kill();
    let acquired =
        WriterLock::acquire(&lock_path).expect("parent acquires after child termination");
    drop(acquired);
    cleanup_dir(&dir);
}

#[test]
fn acquire_after_confirmed_release() {
    let dir = test_dir("confirmed-release");
    let lock_path = dir.join("db.sqlite.aether-writer-lock");
    let first = WriterLock::acquire(&lock_path).expect("first");
    let receipt = first.release();
    assert!(receipt.released_at_ms >= receipt.acquired_at_ms);
    let second = WriterLock::acquire(&lock_path).expect("second after release");
    drop(second);
    cleanup_dir(&dir);
}

#[test]
fn lock_file_remains_after_release() {
    let dir = test_dir("file-remains");
    let lock_path = dir.join("db.sqlite.aether-writer-lock");
    let lock = WriterLock::acquire(&lock_path).expect("acquire");
    drop(lock);
    assert!(lock_path.exists());
    cleanup_dir(&dir);
}

#[test]
fn existing_pid_or_timestamp_file_does_not_grant_ownership() {
    let dir = test_dir("stale-file");
    let lock_path = dir.join("db.sqlite.aether-writer-lock");
    std::fs::write(&lock_path, b"pid=999999\nacquired_at=0\n").expect("stale file");
    let first = WriterLock::acquire(&lock_path).expect("existing file does not block");
    drop(first);
    let second = WriterLock::acquire(&lock_path).expect("after release");
    drop(second);
    assert!(lock_path.exists());
    cleanup_dir(&dir);
}

#[test]
fn lock_file_cannot_be_deleted_while_held() {
    let dir = test_dir("delete-blocked");
    let lock_path = dir.join("db.sqlite.aether-writer-lock");
    let _lock = WriterLock::acquire(&lock_path).expect("acquire");
    let error = std::fs::remove_file(&lock_path).expect_err("delete while held");
    assert_eq!(error.raw_os_error(), Some(32));
    assert!(lock_path.exists());
    cleanup_dir(&dir);
}

#[test]
fn lock_path_is_adjacent_and_distinct_from_database() {
    let db = Path::new("C:/aether/data/aether.sqlite");
    let lock = writer_lock_path(db);
    assert_ne!(db, lock);
    assert_eq!(
        lock.file_name().and_then(|name| name.to_str()),
        Some("aether.sqlite.aether-writer-lock")
    );
}
