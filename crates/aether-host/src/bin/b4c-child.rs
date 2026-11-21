//! B4c deterministic child harness using the production Core persistence
//! composition and the real Windows platform provider.
//!
//! Modes are controlled by arguments; no mock platform is used.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use aether_core::persistent_core::PersistentCore;
use aether_platform_windows::WindowsPlatform;

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn ready(path: Option<&str>, extra: &str) -> bool {
    let Some(path) = path else {
        return false;
    };
    std::fs::write(path, format!("pid={}\n{extra}", std::process::id())).is_ok()
}

fn wait_for(path: &str, timeout_ms: u64) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(timeout_ms) {
        if std::path::Path::new(path).exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(mode) = arg_value(&args, "--mode") else {
        eprintln!("b4c-child: --mode required");
        return ExitCode::from(2);
    };
    let Some(db) = arg_value(&args, "--db") else {
        eprintln!("b4c-child: --db required");
        return ExitCode::from(2);
    };
    let ready_path = arg_value(&args, "--ready");
    let system_id = arg_value(&args, "--system-id").unwrap_or_else(|| "aether-system".to_owned());
    let platform = WindowsPlatform::new();
    let db = PathBuf::from(db);
    match mode.as_str() {
        "init" => match PersistentCore::initialize(&platform, &db, &system_id, "0.1.0", 1) {
            Ok(epoch) => {
                println!("CHILD_MODE=init EPOCH={epoch} SYSTEM_ID={system_id}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                println!("CHILD_ERROR={error:?}");
                ExitCode::from(3)
            }
        },
        "hold" | "shutdown" => {
            let core = match PersistentCore::open(&platform, &db, &system_id, true) {
                Ok(core) => core,
                Err(error) => {
                    println!("CHILD_ERROR={error}");
                    return ExitCode::from(3);
                }
            };
            println!(
                "CHILD_PID={} MODE={} EPOCH={} OWNER={}",
                std::process::id(),
                mode,
                core.epoch(),
                core.owner_id()
            );
            if mode == "shutdown" {
                core.begin_shutdown();
                println!(
                    "CHILD_STATE=SHUTTING_DOWN BUSINESS={:?}",
                    core.business_admission()
                );
            }
            ready(
                ready_path.as_deref(),
                &format!("mode={} epoch={}", mode, core.epoch()),
            );
            std::thread::sleep(Duration::from_secs(60));
            ExitCode::SUCCESS
        }
        "probe" => match PersistentCore::open(&platform, &db, &system_id, true) {
            Ok(_) => {
                println!("PROBE_ACQUIRED=unexpected");
                ExitCode::from(4)
            }
            Err(error) => {
                println!("PROBE_ACQUIRE_ERROR={error}");
                ExitCode::SUCCESS
            }
        },
        "barrier" => {
            let release = arg_value(&args, "--release").unwrap_or_default();
            let core = match PersistentCore::open(&platform, &db, &system_id, false) {
                Ok(core) => core,
                Err(error) => {
                    println!("CHILD_ERROR={error}");
                    return ExitCode::from(3);
                }
            };
            println!("BARRIER_BEFORE_BUSINESS={:?}", core.business_admission());
            println!("BARRIER_BEFORE_DISPATCH={:?}", core.dispatch_admission());
            ready(ready_path.as_deref(), "mode=barrier");
            if !wait_for(&release, 15_000) {
                println!("BARRIER_RELEASE_TIMEOUT");
                return ExitCode::from(5);
            }
            if let Err(error) = core.allow_recovery_barrier() {
                println!("BARRIER_ALLOW_ERROR={error}");
                return ExitCode::from(6);
            }
            println!("BARRIER_AFTER_BUSINESS={:?}", core.business_admission());
            println!("BARRIER_AFTER_DISPATCH={:?}", core.dispatch_admission());
            ExitCode::SUCCESS
        }
        // P2.2.3-R1 test-only failure path: run the real production shutdown
        // sequence with `PersistentCore::shutdown_fail_close_for_test`, which
        // exists only when the `test-close-failure` cargo feature is enabled.
        // This binary is a test harness; it is not a production host entry.
        #[cfg(feature = "test-close-failure")]
        "close-failure" => {
            let mut core = match PersistentCore::open(&platform, &db, &system_id, true) {
                Ok(core) => core,
                Err(error) => {
                    println!("CHILD_ERROR={error}");
                    return ExitCode::from(3);
                }
            };
            println!(
                "CHILD_PID={} MODE=close-failure EPOCH={} OWNER={}",
                std::process::id(),
                core.epoch(),
                core.owner_id()
            );
            ready(ready_path.as_deref(), "mode=close-failure");
            let outcome = core.shutdown_fail_close_for_test();
            println!("CHILD_SHUTDOWN_OUTCOME={:?}", outcome.label());
            println!("CHILD_LIFECYCLE={:?}", core.lifecycle());
            println!("CHILD_STORE_OPEN={}", core.store_is_open());
            println!("CHILD_BUSINESS={:?}", core.business_admission());
            // NOTE: `store_is_open` is false because the Store was retained for
            // inspection, not because a successful close occurred.
            let repeat = core.shutdown_fail_close_for_test();
            println!("CHILD_REPEAT_OUTCOME={:?}", repeat.label());
            if outcome.is_success() || repeat.is_success() {
                println!("CHILD_UNEXPECTED_SUCCESS");
                return ExitCode::from(7);
            }
            if core.store_is_open() {
                println!("CHILD_STORE_NOT_RETAINED");
                return ExitCode::from(8);
            }
            // Stay alive so the parent can prove the WriterLock is still held
            // after the failed shutdown, then exit normally.
            std::thread::sleep(Duration::from_secs(30));
            ExitCode::SUCCESS
        }
        "open" => match PersistentCore::open(&platform, &db, &system_id, true) {
            Ok(core) => {
                println!(
                    "CHILD_PID={} MODE=open EPOCH={} OWNER={}",
                    std::process::id(),
                    core.epoch(),
                    core.owner_id()
                );
                println!("CHILD_STARTUP_BARRIER=PASSED");
                ExitCode::SUCCESS
            }
            Err(error) => {
                println!("CHILD_ERROR={error}");
                ExitCode::from(3)
            }
        },
        other => {
            eprintln!("b4c-child: unknown mode {other}");
            ExitCode::from(2)
        }
    }
}
