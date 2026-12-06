//! AETHER-LOCAL-IDENTITY-2C: the UAC-elevated password-reset helper.
//!
//! # What it is
//!
//! A very small console program. The Host launches it with `ShellExecuteW` and
//! the `runas` verb, which is what makes Windows show the real UAC prompt. Once
//! elevated, it connects to the pipe the Host opened, sends the challenge it was
//! given plus the user's decision, and exits.
//!
//! # What it deliberately cannot do
//!
//! * It does not touch the database.
//! * It does not hash or store a password.
//! * It does not decide whether the reset happens -- the Host does, after it has
//!   verified the connecting process is elevated and the challenge is live.
//!
//! It is a *confirmation channel*, not an authority. If it exits without sending
//! anything, the Host times out and refuses.
//!
//! # Arguments
//!
//! `--pipe <name> --challenge <hex> [--decline] [--cancel]`
//!
//! `--decline` and `--cancel` exist for the automated tests, which need to
//! produce a non-confirming outcome without a human clicking a button. They are
//! not reachable from the app: the Host always launches with neither flag.
//!
//! # Password handling
//!
//! The helper **never receives the password**. The new password is collected by
//! the renderer and sent to the Host over the loopback HTTP API after the
//! challenge is confirmed, so there is no plaintext on a command line, in a pipe
//! frame, or in this process's memory at all.

use std::io::Write as _;

use aether_host::reset_pipe::{
    pipe_name, read_challenge, write_message, HelperMessage, HelperOutcome,
};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Err(reason) = run(&args) {
        // Exit code 2 means "the helper ran but did not confirm", which the Host
        // treats exactly like a declined prompt: no reset.
        eprintln!("aether-reset-helper: {reason}");
        std::process::exit(2);
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let pipe = parse_flag(args, "--pipe")?;

    // AETHER-LOCAL-IDENTITY-2C-R1: the challenge is NOT an argument any more.
    //
    // It used to be, and any process on the machine could read it back with a
    // WMI query on `Win32_Process.CommandLine`. The helper does not need to be
    // trusted with it in advance: it now receives the challenge over the pipe,
    // after the Host has verified this process's image and token, and echoes it
    // back. Nothing secret is ever on a command line.
    if !pipe.starts_with(r"\\.\pipe\aether-tablet-reset-") {
        return Err("the pipe name is not an Aether reset pipe".to_owned());
    }

    let outcome = if args.iter().any(|arg| arg == "--decline") {
        HelperOutcome::Declined
    } else if args.iter().any(|arg| arg == "--cancel") {
        HelperOutcome::Cancelled
    } else {
        // The Host only launches this after Windows showed the elevation prompt
        // and the user accepted it -- that acceptance *is* the confirmation, so
        // reaching this line with a valid pipe means "confirmed".
        HelperOutcome::Confirmed
    };

    // `CreateFileW` on a pipe path is the standard way to open the client end.
    // The DACL admits only this user, Local System and Administrators, and the
    // Host independently verifies that whichever process connected is the helper
    // image and is elevated -- so this connection failing is a normal "not
    // allowed" outcome, not a crash.
    //
    // The pipe is duplex now: read the challenge, then send the verdict.
    let mut stream = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe)
        .map_err(|error| format!("cannot open the reset pipe: {error}"))?;

    let frame = read_challenge(&mut stream).map_err(|error| error.to_string())?;

    // The Host only ever mints 32 bytes rendered as 64 lowercase hex characters.
    // Validating that here means a malformed value cannot be echoed back into a
    // pipe frame, and the helper cannot be used as a generic write primitive.
    if frame.challenge.len() != 64 || !frame.challenge.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("the challenge is not a 64-character hex string".to_owned());
    }

    let message = HelperMessage {
        challenge: frame.challenge,
        outcome,
    };
    write_message(&mut stream, &message).map_err(|error| error.to_string())?;
    let _ = stream.flush();

    // Report the outcome on stdout so a manual run is legible. The Host does not
    // read this: it trusts only the pipe frame plus its own identity check.
    println!("outcome={outcome:?}");
    Ok(())
}

/// Read `--flag <value>` from the arguments.
fn parse_flag(args: &[String], flag: &str) -> Result<String, String> {
    let position = args
        .iter()
        .position(|arg| arg == flag)
        .ok_or_else(|| format!("missing {flag}"))?;
    args.get(position + 1)
        .cloned()
        .ok_or_else(|| format!("{flag} has no value"))
}

/// Expose the naming so tests and the Host agree on it.
#[must_use]
pub fn name_for(nonce: &str) -> String {
    pipe_name(nonce)
}
