//! P1-3A-5: cross-process DPAPI credential persistence.
//!
//! The unit tests in `src/credentials.rs` prove the store round-trips inside one
//! process. This file proves the property that actually matters to a user: a
//! credential written by one process is readable by a **different** process
//! later, because DPAPI binds the key to the Windows account rather than to the
//! writing process.
//!
//! Isolation: every test creates its own directory under the OS temp root and
//! removes it afterwards. Nothing here can reach `%LOCALAPPDATA%\AetherOS\Core`
//! or the Preview directory — the path is passed in explicitly, never derived
//! from the environment.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use aether_host::credentials::{CredentialStore, DpapiCredentialProvider};
use aether_llm::{CredentialProvider, LlmError, ProviderId, SecretKey};

const TEST_SECRET: &str = "sk-test-cross-process-not-a-real-credential";

fn isolated_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!("aether-p13a5-xproc-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("create isolated dir");
    dir
}

/// Path to this test binary, so a child process can run the same test harness.
fn current_exe() -> PathBuf {
    std::env::current_exe().expect("current exe")
}

#[test]
fn a_credential_written_here_is_readable_after_a_restart() {
    // Two independent `CredentialStore` values over the same path model two
    // separate process lifetimes faithfully enough for the file-format question:
    // nothing is cached in the struct, every read goes to disk and through DPAPI.
    let dir = isolated_dir("restart");
    let store = CredentialStore::in_data_dir(&dir);

    store.store(&SecretKey::new(TEST_SECRET)).expect("store");

    // A fresh store value: no shared state with the writer.
    let reopened = CredentialStore::in_data_dir(&dir);
    let recovered = reopened.load().expect("load after reopen");
    assert_eq!(&*recovered, TEST_SECRET);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_store_is_readable_from_a_real_child_process() {
    // Spawn a genuine second process that loads the same file. This is the
    // property a restart depends on: DPAPI keys are per Windows user, not per
    // process, so a different process of the same user must succeed.
    let dir = isolated_dir("child");

    // The child re-runs this same test binary with a filter that selects the
    // helper test below, passing the directory through the harness argument.
    let status = Command::new(current_exe())
        .args([
            "--exact",
            "child_process_writes_a_credential",
            // The helper is `#[ignore]`d, so the child must opt in explicitly.
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("AETHER_P13A5_CHILD_DIR", &dir)
        .status()
        .expect("spawn child");
    assert!(status.success(), "child process failed: {status:?}");

    // The parent reads what the child wrote.
    let store = CredentialStore::in_data_dir(&dir);
    let recovered = store.load().expect("parent reads the child's credential");
    assert_eq!(&*recovered, TEST_SECRET);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Helper that runs in the child process.
///
/// Ignored by default so a normal test run does not execute it in-process; the
/// parent selects it explicitly with `--exact` and `--ignored`.
#[test]
#[ignore = "helper: invoked by the_store_is_readable_from_a_real_child_process"]
fn child_process_writes_a_credential() {
    let Ok(dir) = std::env::var("AETHER_P13A5_CHILD_DIR") else {
        return;
    };
    let store = CredentialStore::in_data_dir(Path::new(&dir));
    store
        .store(&SecretKey::new(TEST_SECRET))
        .expect("child stores the credential");
}

#[test]
fn a_missing_store_still_fails_closed_after_a_restart() {
    let dir = isolated_dir("restart-missing");
    let provider = DpapiCredentialProvider::new(CredentialStore::in_data_dir(&dir));
    assert_eq!(
        provider.resolve(ProviderId::OpenAi),
        Err(LlmError::NoCredential),
        "an absent store must never yield an empty key"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_readme_path_is_never_touched() {
    // Guards the hard rule for this phase: tests must not reach the real data
    // directory. This asserts the helper builds paths from the supplied root, so
    // pointing it at a temp dir cannot escape to the profile.
    let dir = isolated_dir("containment");
    let store = CredentialStore::in_data_dir(&dir);
    assert!(store.path().starts_with(&dir));
    assert!(store.path().ends_with("credentials.bin"));
    let _ = std::fs::remove_dir_all(&dir);
}
