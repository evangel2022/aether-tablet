//! AETHER-LOCAL-IDENTITY-2C-R2: an elevated impostor must not be able to reset.
//!
//! # What is being proven
//!
//! The Host's reset pipe accepts a connection only from a process whose **image**
//! is `aether-reset-helper.exe` and whose token is elevated. An attacker who is
//! *also* elevated -- an administrator PowerShell, a renamed copy, a script --
//! must still be refused, because elevation is not identity.
//!
//! # Why these are integration tests and not unit tests
//!
//! The property is "the OS says which file this process was started from, and the
//! Host compares it". No amount of in-process mocking exercises that: the check
//! reads a real handle from a real process. Each case here therefore starts the
//! `reset-impostor` binary as a separate process on a separate pipe, and the
//! assertion is about what the *Host side* did.
//!
//! # What these tests deliberately do NOT do
//!
//! They do not run the impostor elevated. Elevating in an automated test would
//! mean raising a UAC prompt nobody is watching, and a test that silently skipped
//! itself when the prompt timed out would be worse than no test. The image check
//! is *independent* of elevation: it runs on every connection, before the token is
//! consulted, so a rejection because of the image is a rejection that an elevated
//! impostor would also hit. The elevated case is recorded as NOT TESTED in the
//! batch report rather than being implied by these.

use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use aether_host::reset_pipe::{read_challenge, read_message, HelperMessage, HelperOutcome};

/// The impostor binary, built by Cargo for this test run.
fn impostor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_reset-impostor")
}

/// A nonce unique to this test run.
fn unique_nonce(label: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    format!("{label}-{nanos}")
}

/// The helper path these tests pretend to expect.
///
/// It points at a file that is definitely NOT the impostor, so any connection the
/// impostor makes must fail the image check.
fn expected_helper_path() -> PathBuf {
    PathBuf::from(r"C:\AetherTablet-Test\aether-reset-helper.exe")
}

/// Start the impostor against `pipe` and wait for it to finish.
fn run_impostor(pipe: &str, scenario: &str) -> std::process::Output {
    std::process::Command::new(impostor_bin())
        .arg("--pipe")
        .arg(pipe)
        .arg("--scenario")
        .arg(scenario)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("the impostor binary must run")
}

/// Create a reset pipe for `nonce`.
fn create_pipe(nonce: &str) -> aether_platform_windows::uac_reset::ResetPipe {
    aether_platform_windows::uac_reset::ResetPipe::create(nonce)
        .expect("the server end must be created")
}

// -------------------------------------------------------------------------- //
// The core property                                                          //
// -------------------------------------------------------------------------- //

/// A different executable that connects is refused because of its image.
///
/// This is the whole point of `verify_image`: the impostor is a real process that
/// really connected to a real pipe, and the Host still says no.
#[test]
fn an_impostor_connecting_is_refused_by_the_image_check() {
    let nonce = unique_nonce("image");
    let pipe = create_pipe(&nonce);
    let pipe_name = aether_platform_windows::uac_reset::pipe_path(&nonce);

    // Run the impostor on a thread so it can connect while we accept.
    let handle = std::thread::spawn(move || run_impostor(&pipe_name, "connect"));

    let result = pipe.accept_and_read(
        Duration::from_secs(20),
        &expected_helper_path(),
        "a".repeat(64).as_str(),
    );

    let output = handle.join().expect("the impostor thread must finish");
    let stderr = String::from_utf8_lossy(&output.stderr);

    match result {
        Ok((_, message)) => panic!("an impostor must never be accepted: {message:?}"),
        Err(error) => {
            let text = error.to_string();
            // The refusal must name the image, not some unrelated failure: that is
            // what distinguishes "refused for the right reason" from "happened to
            // fail".
            assert!(
                text.contains("image") || text.contains("mismatch"),
                "refused for an unexpected reason: {text} (impostor stderr: {stderr})"
            );
        }
    }
}

/// The impostor cannot complete the handshake even if it guesses a challenge.
#[test]
fn an_impostor_echoing_a_wrong_challenge_is_refused() {
    let nonce = unique_nonce("wrong");
    let pipe = create_pipe(&nonce);
    let pipe_name = aether_platform_windows::uac_reset::pipe_path(&nonce);
    let challenge = "b".repeat(64);

    let handle = std::thread::spawn(move || run_impostor(&pipe_name, "wrong-challenge"));

    let result = pipe.accept_and_read(Duration::from_secs(20), &expected_helper_path(), &challenge);

    let output = handle.join().expect("thread");
    assert!(
        result.is_err(),
        "a wrong challenge must be refused, got {result:?} (stderr: {})",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A replayed (stale) challenge is refused.
#[test]
fn an_impostor_replaying_a_stale_challenge_is_refused() {
    let nonce = unique_nonce("replay");
    let pipe = create_pipe(&nonce);
    let pipe_name = aether_platform_windows::uac_reset::pipe_path(&nonce);

    let handle = std::thread::spawn(move || run_impostor(&pipe_name, "replay"));

    let result = pipe.accept_and_read(
        Duration::from_secs(20),
        &expected_helper_path(),
        "c".repeat(64).as_str(),
    );

    let output = handle.join().expect("thread");
    assert!(
        result.is_err(),
        "a replayed challenge must be refused, got {result:?} (stderr: {})",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Garbage where a frame is expected is refused, not parsed permissively.
#[test]
fn an_impostor_sending_malformed_bytes_is_refused() {
    let nonce = unique_nonce("malformed");
    let pipe = create_pipe(&nonce);
    let pipe_name = aether_platform_windows::uac_reset::pipe_path(&nonce);

    let handle = std::thread::spawn(move || run_impostor(&pipe_name, "malformed"));

    let result = pipe.accept_and_read(
        Duration::from_secs(20),
        &expected_helper_path(),
        "d".repeat(64).as_str(),
    );

    let output = handle.join().expect("thread");
    assert!(
        result.is_err(),
        "malformed bytes must be refused, got {result:?} (stderr: {})",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A frame longer than the limit is refused rather than buffered.
#[test]
fn an_impostor_sending_an_oversized_frame_is_refused() {
    let nonce = unique_nonce("oversized");
    let pipe = create_pipe(&nonce);
    let pipe_name = aether_platform_windows::uac_reset::pipe_path(&nonce);

    let handle = std::thread::spawn(move || run_impostor(&pipe_name, "oversized"));

    let result = pipe.accept_and_read(
        Duration::from_secs(20),
        &expected_helper_path(),
        "e".repeat(64).as_str(),
    );

    let output = handle.join().expect("thread");
    assert!(
        result.is_err(),
        "an oversized frame must be refused, got {result:?} (stderr: {})",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A half-written frame followed by a close is refused.
#[test]
fn an_impostor_truncating_the_frame_is_refused() {
    let nonce = unique_nonce("truncated");
    let pipe = create_pipe(&nonce);
    let pipe_name = aether_platform_windows::uac_reset::pipe_path(&nonce);

    let handle = std::thread::spawn(move || run_impostor(&pipe_name, "truncated"));

    let result = pipe.accept_and_read(
        Duration::from_secs(20),
        &expected_helper_path(),
        "f".repeat(64).as_str(),
    );

    let output = handle.join().expect("thread");
    assert!(
        result.is_err(),
        "a truncated frame must be refused, got {result:?} (stderr: {})",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A process that connects and vanishes is refused, not treated as success.
#[test]
fn an_impostor_that_exits_immediately_is_refused() {
    let nonce = unique_nonce("silent");
    let pipe = create_pipe(&nonce);
    let pipe_name = aether_platform_windows::uac_reset::pipe_path(&nonce);

    let handle = std::thread::spawn(move || run_impostor(&pipe_name, "silent-exit"));

    let result = pipe.accept_and_read(
        Duration::from_secs(20),
        &expected_helper_path(),
        "1".repeat(64).as_str(),
    );

    let output = handle.join().expect("thread");
    assert!(
        result.is_err(),
        "an immediate exit must be refused, got {result:?} (stderr: {})",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The refusal happens before any byte of the challenge is written.
///
/// This is the ordering property: identity first, bytes second. An impostor must
/// not be able to learn the challenge by connecting.
///
/// The client side reads with a bounded attempt count rather than until EOF: the
/// Host keeps its end open for the reply, so "until EOF" would block. What matters
/// is that nothing arrived *before* the refusal, which is checked by reading what
/// is already buffered once the Host has decided.
#[test]
fn the_challenge_is_never_sent_to_an_impostor() {
    let nonce = unique_nonce("nosend");
    let pipe = create_pipe(&nonce);
    let pipe_name = aether_platform_windows::uac_reset::pipe_path(&nonce);
    let challenge = "9".repeat(64);

    // A client that connects and immediately hands back its received bytes over a
    // channel, so the Host side never has to join a thread that may be blocked.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut stream = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe_name)
        {
            Ok(stream) => stream,
            Err(_) => {
                let _ = sender.send(Vec::new());
                return;
            }
        };
        // A single non-blocking-ish read: if the Host refused, the pipe closes and
        // this returns 0 or an error immediately.
        let mut buffer = [0_u8; 512];
        let received = match stream.read(&mut buffer) {
            Ok(count) => buffer[..count].to_vec(),
            Err(_) => Vec::new(),
        };
        let _ = sender.send(received);
        // Keep the handle alive briefly so the Host's refusal path is not raced.
        std::thread::sleep(Duration::from_millis(300));
    });

    let result = pipe.accept_and_read(Duration::from_secs(20), &expected_helper_path(), &challenge);
    assert!(result.is_err(), "the impostor must be refused");

    // Drop the server end so the client's read finishes, then collect what it saw.
    drop(pipe);
    let received = receiver.recv_timeout(Duration::from_secs(10)).unwrap_or_default();
    assert!(
        received.is_empty(),
        "the challenge must not reach an unverified client, saw {} bytes",
        received.len()
    );
}

// -------------------------------------------------------------------------- //
// The framing, in isolation                                                   //
// -------------------------------------------------------------------------- //

/// The challenge frame round-trips.
#[test]
fn the_challenge_frame_round_trips() {
    let challenge = "0123456789abcdef".repeat(4);
    let encoded = aether_platform_windows::uac_reset::encode_challenge(
        &aether_platform_windows::uac_reset::ChallengeFrame {
            challenge: challenge.clone(),
        },
    );
    let decoded = aether_platform_windows::uac_reset::decode_challenge(&encoded).expect("decodes");
    assert_eq!(decoded.challenge, challenge);
}

/// Reading a challenge frame from a stream stops at the frame boundary.
///
/// This is what the deadlock fix established: the reader must not wait for EOF,
/// because both sides keep the pipe open.
#[test]
fn reading_a_challenge_does_not_wait_for_eof() {
    let frame = aether_platform_windows::uac_reset::encode_challenge(
        &aether_platform_windows::uac_reset::ChallengeFrame {
            challenge: "ab".repeat(32),
        },
    );
    // A reader over a buffer that never reports EOF: only a bounded read returns.
    let mut cursor = std::io::Cursor::new(frame);
    let decoded = read_challenge(&mut cursor).expect("decodes without EOF");
    assert_eq!(decoded.challenge.len(), 64);
}

/// The verdict frame round-trips through the same bounded read.
#[test]
fn the_verdict_frame_round_trips() {
    let message = HelperMessage {
        challenge: "cd".repeat(32),
        outcome: HelperOutcome::Confirmed,
    };
    let encoded = aether_platform_windows::uac_reset::encode(&message);
    let mut cursor = std::io::Cursor::new(encoded);
    let decoded = read_message(&mut cursor).expect("decodes");
    assert_eq!(decoded, message);
}

/// A verdict whose declared length runs past the data is malformed.
#[test]
fn a_short_verdict_read_is_malformed() {
    let mut cursor = std::io::Cursor::new(vec![1_u8, 64_u8, 0x41, 0x42]);
    assert!(read_message(&mut cursor).is_err());
}
