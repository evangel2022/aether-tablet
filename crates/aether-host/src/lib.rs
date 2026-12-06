//! CP2-B2 Aether OS host library surface.
//!
//! Exposes the loopback HTTP adapter so integration tests (and future launcher
//! code) can drive the real listener. The production binary remains
//! `src/main.rs`; it consumes the same modules.

/// P1-5: filesystem implementation of the Core artifact store contract.
pub mod artifact_fs;

pub mod credentials;
pub mod http_api;
pub mod http_host;
// AETHER-LOCAL-IDENTITY-1: Argon2id password hashing for the local user.
pub mod local_identity_host;
pub mod local_password;
// AETHER-LOCAL-IDENTITY-1: the local login session (in-memory, per process).
pub mod local_session;
// AETHER-LOCAL-IDENTITY-2: server-side login throttling.
pub mod login_throttle;
// AETHER-LOCAL-IDENTITY-2A: one-time password-reset challenges.
pub mod local_reset;
// AETHER-LOCAL-IDENTITY-2C: the named pipe that carries a UAC reset result.
pub mod reset_pipe;


/// Emit a diagnostic line to stderr.
///
/// AETHER-LOCAL-IDENTITY-2A. The HTTP adapter is a library and cannot assume the
/// binary's logging helper exists, so the auth routes call this instead. It
/// writes to stderr only, and every caller is responsible for not putting a
/// password, hash or session id in `text`.
pub fn log_line(label: &str, text: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "[{label}] {text}");
}
