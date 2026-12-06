//! AETHER-LOCAL-IDENTITY-2C-R2: an impostor that tries to pass as the reset helper.
//!
//! # What this program is for
//!
//! The Host accepts a reset only when an **elevated** process connects to its
//! pipe and that process's **image** is `aether-reset-helper.exe`. This program
//! is the attack: a *different* executable, run elevated, that tries to complete
//! the handshake anyway. Every scenario here must be refused.
//!
//! # Why it must be a separate binary
//!
//! A unit test would prove nothing: the property under test is that the Host
//! rejects a process based on its image and token, and only a real second process
//! exercises that. Launching it needs the same `runas` elevation the real helper
//! gets, so a successful attack would mean the image check is not working.
//!
//! # Scenarios
//!
//! * `connect`            -- connect and say nothing (identity check must fire first)
//! * `wrong-challenge`    -- read the frame, echo a different challenge
//! * `replay`             -- echo a challenge that was already used
//! * `malformed`          -- send garbage where a frame is expected
//! * `oversized`          -- send a frame longer than the limit
//! * `truncated`          -- send a partial frame then close
//! * `silent-exit`        -- connect and close immediately
//! * `flood`              -- connect twice (only one instance is allowed)
//!
//! The exit code is always 0: this program asserts nothing, it just performs the
//! attack. The *Host* is what decides, and the driver reads the Host's verdict.

use std::io::Write as _;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let scenario = arg_value(&args, "--scenario").unwrap_or_else(|| "connect".to_owned());
    let pipe = arg_value(&args, "--pipe").unwrap_or_default();

    if pipe.is_empty() {
        eprintln!("impostor: --pipe is required");
        std::process::exit(2);
    }

    if let Err(reason) = attack(&scenario, &pipe) {
        // A failure to attack is still a refusal by the Host; report and exit 0 so
        // the driver can distinguish "attack refused" from "attack crashed".
        eprintln!("impostor: {reason}");
    }
    std::process::exit(0);
}

fn attack(scenario: &str, pipe: &str) -> Result<(), String> {
    // Everything here opens the client end read-write because the frame exchange
    // needs both directions, exactly like the real helper.
    let mut stream = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe)
        .map_err(|error| format!("connect failed: {error}"))?;

    match scenario {
        // Connect and hold the connection open. The Host should reject on image.
        "connect" => {
            std::thread::sleep(std::time::Duration::from_secs(3));
        }

        // Send a DIFFERENT challenge without waiting to read one.
        //
        // The Host verifies this process's image BEFORE writing anything, so a
        // blocking read here would wait forever and the test would hang rather
        // than observe the refusal. Writing first is also the more aggressive
        // attack: it does not depend on the Host cooperating.
        "wrong-challenge" => {
            let fake = "f".repeat(64);
            let mut frame = Vec::new();
            frame.push(1_u8);
            frame.push(u8::try_from(fake.len()).unwrap_or(64));
            frame.extend_from_slice(fake.as_bytes());
            frame.push(1_u8);
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }

        // Echo a fixed challenge that can never be the one this flow minted.
        "replay" => {
            let stale = "0".repeat(64);
            let mut frame = Vec::new();
            frame.push(1_u8);
            frame.push(u8::try_from(stale.len()).unwrap_or(64));
            frame.extend_from_slice(stale.as_bytes());
            frame.push(1_u8);
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }

        // Not a frame at all.
        "malformed" => {
            let _ = stream.write_all(&[0xFF, 0xFF, 0xFF, 0xFF]);
            let _ = stream.flush();
        }

        // A declared length far beyond the limit.
        "oversized" => {
            let mut frame = vec![1_u8, 255_u8];
            frame.extend(std::iter::repeat_n(0x41_u8, 2048));
            let _ = stream.write_all(&frame);
            let _ = stream.flush();
        }

        // Half a frame, then close: the Host must treat this as a refusal.
        "truncated" => {
            let _ = stream.write_all(&[1_u8, 64_u8, 0x41, 0x42]);
            let _ = stream.flush();
        }

        // Connect and leave before the Host can verify anything.
        "silent-exit" => {}

        // Try to hold two client ends at once; the pipe allows one instance.
        "flood" => {
            match std::fs::OpenOptions::new().read(true).write(true).open(pipe) {
                Ok(mut second) => {
                    let _ = second.write_all(&[1_u8, 1_u8, 0x41, 1_u8]);
                    let _ = second.flush();
                }
                Err(error) => {
                    eprintln!("impostor: second connect refused: {error}");
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }

        other => return Err(format!("unknown scenario {other}")),
    }
    Ok(())
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let position = args.iter().position(|arg| arg == flag)?;
    args.get(position + 1).cloned()
}
