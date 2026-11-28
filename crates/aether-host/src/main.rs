//! Aether OS Core Host entry point.
//!
//! Commands:
//! - `--version` / `--help` / `--self-check` diagnostics
//! - `run` production host startup through `PersistentCore`
//!
//! P2.2.1 establishes host startup and process lifetime only. No Runtime Loop,
//! IPC, Dispatch or graceful business shutdown handler is implemented.

use aether_host::http_host;

use std::env;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::SystemTime;

#[cfg(not(feature = "test-close-failure"))]
use aether_core::persistent_core::start_admitted_runtime;
use aether_core::persistent_core::{PersistentCore, StartupError};
use aether_core::Core;
use aether_domain::{RequestId, UnixMillis};
use aether_platform_windows::WindowsPlatform;
use aether_protocol::{
    HelloRequest, PingRequest, SnapshotRequest, SnapshotResponse, CORE_VERSION, PROTOCOL_VERSION,
};
use serde::de::DeserializeOwned;
use serde::Serialize;

const EXIT_USAGE: u8 = 2;
const EXIT_STARTUP_FAILED: u8 = 3;
const EXIT_SHUTDOWN: u8 = 0;
const EXIT_SHUTDOWN_FAILED: u8 = 4;

#[derive(Debug, Serialize)]
struct SnapshotCounts {
    agents: usize,
    apps: usize,
    tasks: usize,
}

#[derive(Debug, Serialize)]
struct SelfCheckReport {
    ok: bool,
    component: &'static str,
    core_version: &'static str,
    protocol_version: u32,
    core_initialized: bool,
    hello_accepted: bool,
    hello_request_id: RequestId,
    ping_ok: bool,
    snapshot_metadata_ok: bool,
    serialization_ok: bool,
    ipc_status: &'static str,
    persistent_initialized: bool,
    persistent_epoch: u64,
    startup_ready: bool,
    snapshot_counts: SnapshotCounts,
}

/// Observed host lifecycle state, derived only from `PersistentCore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostState {
    Starting,
    Running,
    ShuttingDown,
    StartupFailed,
}

impl HostState {
    const fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::ShuttingDown => "ShuttingDown",
            Self::StartupFailed => "StartupFailed",
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.as_slice() {
        [] => {
            eprintln!("aether-core: use run, --self-check, --version or --help");
            ExitCode::from(EXIT_USAGE)
        }
        [arg] if arg == "--version" => {
            println!("aether-core {CORE_VERSION} (protocol {PROTOCOL_VERSION})");
            ExitCode::SUCCESS
        }
        [arg] if arg == "--help" => {
            print_help();
            ExitCode::SUCCESS
        }
        [arg] if arg == "--self-check" => self_check_command(),
        [arg] if arg == "run" => run_command(None, None),
        [arg] if arg == "serve" => serve_command(None, None),
        [arg] if arg == "run-configured" => {
            eprintln!("aether-core: use `run` for the production host entry");
            ExitCode::from(EXIT_USAGE)
        }
        _ => {
            eprintln!("aether-core: unsupported arguments; use --help");
            ExitCode::from(EXIT_USAGE)
        }
    }
}

fn print_help() {
    println!("aether-core {CORE_VERSION} (protocol {PROTOCOL_VERSION})");
    println!();
    println!("usage:");
    println!("  aether-core run                     start the production Core host");
    println!("  aether-core --self-check            run diagnostics only (no production runtime)");
    println!("  aether-core --version               print version");
    println!("  aether-core --help                  print this help");
    println!();
    println!("environment:");
    println!("  AETHER_DATA_DIR   override the Core data directory (default: %LOCALAPPDATA%\\AetherOS\\Core)");
}

fn data_root() -> Result<PathBuf, String> {
    if let Some(custom) = env::var_os("AETHER_DATA_DIR") {
        if !custom.is_empty() {
            return Ok(PathBuf::from(custom));
        }
    }
    let local = env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "LOCALAPPDATA is not set; set AETHER_DATA_DIR".to_owned())?;
    Ok(PathBuf::from(local).join("AetherOS").join("Core"))
}

fn database_path(root: &std::path::Path) -> PathBuf {
    root.join("state.sqlite3")
}

fn run_command(
    system_id_override: Option<&str>,
    root_override: Option<&std::path::Path>,
) -> ExitCode {
    let mut state = HostState::Starting;
    println!("host_state={}", state.label());
    println!("startup_begin");

    let root = match root_override {
        Some(root) => root.to_path_buf(),
        None => match data_root() {
            Ok(root) => root,
            Err(error) => {
                eprintln!("startup_failed error={error}");
                return ExitCode::from(EXIT_STARTUP_FAILED);
            }
        },
    };
    if let Err(error) = std::fs::create_dir_all(&root) {
        state = HostState::StartupFailed;
        println!("host_state={}", state.label());
        eprintln!(
            "startup_failed stage=create_data_dir error={}",
            error.kind()
        );
        return ExitCode::from(EXIT_STARTUP_FAILED);
    }
    let db_path = database_path(&root);
    let system_id = system_id_override.unwrap_or("aether-system");
    println!("startup_database=state.sqlite3");

    let platform = WindowsPlatform::new();
    if !db_path.exists() {
        match PersistentCore::initialize(
            &platform,
            &db_path,
            system_id,
            CORE_VERSION,
            PROTOCOL_VERSION,
        ) {
            Ok(epoch) => println!("startup_initialized epoch={epoch}"),
            Err(error) => {
                state = HostState::StartupFailed;
                println!("host_state={}", state.label());
                eprintln!("startup_failed stage=initialize error={}", describe(&error));
                return ExitCode::from(EXIT_STARTUP_FAILED);
            }
        }
    }

    let core = match PersistentCore::open(&platform, &db_path, system_id, true) {
        Ok(core) => core,
        Err(error) => {
            state = HostState::StartupFailed;
            println!("host_state={}", state.label());
            eprintln!(
                "startup_failed stage=recovery_admission error={}",
                describe(&error)
            );
            // P0-4C-B2-C0-A1: an additional, structured line describing which
            // outbox rows block admission. Purely diagnostic — the exit code and
            // the human-readable line above are unchanged, and nothing here can
            // influence the refusal.
            if let Some(diagnostics) = recovery_diagnostics_json(&error) {
                eprintln!("recovery_diagnostics={diagnostics}");
            }
            return ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };

    let decision = core.recovery_decision();
    println!(
        "recovery_admission decision={} evidence_items={}",
        decision.label(),
        core.recovery_evidence().items.len()
    );
    if !decision.allows_running() || !core.business_allowed() {
        state = HostState::StartupFailed;
        println!("host_state={}", state.label());
        eprintln!("startup_failed stage=recovery_barrier");
        return ExitCode::from(EXIT_STARTUP_FAILED);
    }
    println!("startup_epoch={}", core.epoch());

    state = HostState::Running;
    println!("host_state={}", state.label());
    println!("running_pid={}", std::process::id());

    // P2.2.2: hand the admitted Core to the runtime loop. A background thread
    // watches stdin EOF and submits a controlled shutdown request; the loop
    // itself runs on the main thread.
    #[cfg(feature = "test-close-failure")]
    let mut runtime_core = aether_core::persistent_core::start_admitted_runtime_for_test(core);
    #[cfg(not(feature = "test-close-failure"))]
    let runtime_core = start_admitted_runtime(core).0;
    let handle = runtime_core.handle();
    let watcher = std::thread::spawn(move || {
        let mut sink = [0_u8; 256];
        let mut stdin = std::io::stdin();
        loop {
            match stdin.read(&mut sink) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = handle.request_shutdown("stdin_eof");
    });
    #[cfg(feature = "test-close-failure")]
    let runtime_core = {
        // Test-only: select the failing close path before the loop starts.
        runtime_core.request_failing_close_for_test();
        println!("test_close_failure_armed");
        runtime_core
    };
    println!("runtime_state=Starting");
    let report = runtime_core.run_with_report();
    let _ = watcher.join();
    let terminal = report.state;
    let drain = report.drain;
    let shutdown_ok = drain
        .shutdown
        .as_ref()
        .is_some_and(|outcome| outcome.is_success());
    let shutdown_label = drain
        .shutdown
        .as_ref()
        .map_or("none", |outcome| outcome.label());
    println!(
        "drain accepted={} processed={} rejected={} incomplete={}",
        drain.accepted, drain.processed, drain.rejected, drain.incomplete
    );
    println!("shutdown_outcome={shutdown_label}");
    let terminal_label = terminal.label();
    state = if terminal_label == "Failed" || !shutdown_ok {
        HostState::StartupFailed
    } else {
        HostState::ShuttingDown
    };
    println!("runtime_terminal={terminal_label}");
    println!("host_state={}", state.label());
    println!("shutdown_begin");
    println!("shutdown_store_close={shutdown_label}");
    println!("shutdown_lock_release=process_exit");
    println!("host_state=Exiting");
    if shutdown_ok {
        ExitCode::from(EXIT_SHUTDOWN)
    } else {
        ExitCode::from(EXIT_SHUTDOWN_FAILED)
    }
}

/// CP2-B2: run the Core and expose the Core Application API over loopback HTTP.
///
/// Exit codes:
/// - 0  clean shutdown
/// - 3  startup failure (core admission or HTTP listener bind)
/// - 4  shutdown failure (store close did not succeed)
fn serve_command(
    system_id_override: Option<&str>,
    root_override: Option<&std::path::Path>,
) -> ExitCode {
    let root = match root_override {
        Some(root) => root.to_path_buf(),
        None => match data_root() {
            Ok(root) => root,
            Err(error) => {
                eprintln!("startup_failed error={error}");
                return ExitCode::from(EXIT_STARTUP_FAILED);
            }
        },
    };
    if let Err(error) = std::fs::create_dir_all(&root) {
        eprintln!(
            "startup_failed stage=create_data_dir error={}",
            error.kind()
        );
        return ExitCode::from(EXIT_STARTUP_FAILED);
    }
    let db_path = database_path(&root);
    let system_id = system_id_override.unwrap_or("aether-system");
    let platform = WindowsPlatform::new();

    if !db_path.exists() {
        match PersistentCore::initialize(
            &platform,
            &db_path,
            system_id,
            CORE_VERSION,
            PROTOCOL_VERSION,
        ) {
            Ok(epoch) => println!("startup_initialized epoch={epoch}"),
            Err(error) => {
                eprintln!("startup_failed stage=initialize error={}", describe(&error));
                return ExitCode::from(EXIT_STARTUP_FAILED);
            }
        }
    }
    let core = match PersistentCore::open(&platform, &db_path, system_id, true) {
        Ok(core) => core,
        Err(error) => {
            eprintln!(
                "startup_failed stage=recovery_admission error={}",
                describe(&error)
            );
            // P0-4C-B2-C0-A3: `serve` must report the same structured diagnostics
            // as `run`. Purely diagnostic — the exit code and the human-readable
            // line above are unchanged, and nothing here can influence the refusal.
            if let Some(diagnostics) = recovery_diagnostics_json(&error) {
                eprintln!("recovery_diagnostics={diagnostics}");
            }
            return ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };
    let decision = core.recovery_decision();
    if !decision.allows_running() || !core.business_allowed() {
        eprintln!(
            "startup_failed stage=recovery_barrier decision={}",
            decision.label()
        );
        return ExitCode::from(EXIT_STARTUP_FAILED);
    }

    let port = http_host::configured_port();
    // P1-2E-B2-5: with the injection feature on, the runtime is built by the Core
    // with a blocking agent executor installed before the worker starts. The HTTP
    // host is then started around *that* runtime, so there is exactly one Core,
    // one worker and one HTTP adapter — the same shapes production has, differing
    // only in which agent strategy the worker holds.
    #[cfg(feature = "agent-executor-injection")]
    let host = match http_host::start_http_host(
        aether_core::persistent_core::start_application_runtime_with_blocking_agent_executor(core),
        port,
    ) {
        Ok(host) => host,
        Err(error) => {
            eprintln!("startup_failed stage=http_listener error={error}");
            return ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };
    #[cfg(not(feature = "agent-executor-injection"))]
    let host = match http_host::start_http_host_from_core(core, port) {
        Ok(host) => host,
        Err(error) => {
            // A listener failure must fail startup, never run without the API.
            eprintln!("startup_failed stage=http_listener error={error}");
            return ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };
    // Report the authority only. The session token is deliberately never
    // printed; clients obtain it through the loopback bootstrap endpoint.
    println!("http_listen=http://{}", host.authority());
    println!("host_state=Running");
    println!("running_pid={}", std::process::id());

    // Shutdown on stdin EOF, matching the existing host contract.
    let stdin_eof = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&stdin_eof);
    let watcher = std::thread::spawn(move || {
        let mut sink = [0_u8; 256];
        let mut stdin = std::io::stdin();
        loop {
            match stdin.read(&mut sink) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    while !stdin_eof.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = watcher.join();

    println!("shutdown_begin");
    match host.shutdown() {
        Ok(report) => {
            println!("runtime_terminal={}", report.terminal_state);
            println!(
                "shutdown_store_close={}",
                if report.shutdown_ok {
                    "committed"
                } else {
                    "failed"
                }
            );
            println!("host_state=Exiting");
            if report.shutdown_ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(EXIT_SHUTDOWN_FAILED)
            }
        }
        Err(error) => {
            eprintln!("shutdown_failed error={error}");
            ExitCode::from(EXIT_SHUTDOWN_FAILED)
        }
    }
}

fn describe(error: &StartupError) -> String {
    error.to_string()
}

/// Extract the structured recovery diagnostics already attached to `error`.
///
/// Returns `None` for every other error kind and for a serialisation failure, so
/// a diagnostic problem can never change how startup failure is reported.
fn recovery_diagnostics_json(error: &StartupError) -> Option<String> {
    match error {
        StartupError::RecoveryUnresolvedWithDiagnostics { diagnostics, .. } => diagnostics.to_json(),
        _ => None,
    }
}

fn self_check_command() -> ExitCode {
    match self_check() {
        Ok(report) => match serde_json::to_string_pretty(&report) {
            Ok(json) => {
                println!("{json}");
                if report.ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(error) => {
                eprintln!("aether-core: failed to serialize self-check: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("aether-core: self-check failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn self_check() -> Result<SelfCheckReport, String> {
    let platform = WindowsPlatform::new();
    let core = Core::new_with_platform(Arc::new(platform));
    let hello_request = HelloRequest {
        request_id: RequestId::new("self-check-hello").map_err(|e| e.to_string())?,
        protocol_version: PROTOCOL_VERSION,
        client_name: "aether-core-bin".to_owned(),
        client_version: CORE_VERSION.to_owned(),
    };
    let hello = core.hello(&hello_request);
    let ping = core.ping(&PingRequest {
        request_id: RequestId::new("self-check-ping").map_err(|e| e.to_string())?,
        sent_at_ms: UnixMillis::from_millis(0).map_err(|e| e.to_string())?,
    });
    let snapshot = core.get_snapshot(&SnapshotRequest {
        request_id: RequestId::new("self-check-snapshot").map_err(|e| e.to_string())?,
    });

    let snapshot_metadata_ok = snapshot.request_id.as_str() == "self-check-snapshot"
        && snapshot.protocol_version == PROTOCOL_VERSION
        && snapshot.core_version == CORE_VERSION
        && snapshot.generated_at_ms.as_u64() > 0;
    let ping_ok = ping.request_id.as_str() == "self-check-ping" && ping.received_at_ms.as_u64() > 0;
    let hello_accepted = hello.accepted
        && hello.request_id.as_str() == "self-check-hello"
        && hello.protocol_version == PROTOCOL_VERSION
        && hello.error.is_none();
    let serialization_ok = json_round_trip(&hello)
        && json_round_trip(&ping)
        && json_round_trip(&snapshot)
        && json_round_trip::<SnapshotResponse>(&snapshot);
    let persistent_check = self_check_persistence();

    Ok(SelfCheckReport {
        ok: hello_accepted
            && ping_ok
            && snapshot_metadata_ok
            && serialization_ok
            && persistent_check.is_ok(),
        component: "aether-core",
        core_version: CORE_VERSION,
        protocol_version: PROTOCOL_VERSION,
        core_initialized: true,
        hello_accepted,
        hello_request_id: hello.request_id,
        ping_ok,
        snapshot_metadata_ok,
        serialization_ok,
        ipc_status: "not_implemented",
        persistent_initialized: persistent_check.is_ok(),
        persistent_epoch: persistent_check.as_ref().map_or(0, |(_, epoch, _)| *epoch),
        startup_ready: persistent_check.as_ref().is_ok_and(|(_, _, ready)| *ready),
        snapshot_counts: SnapshotCounts {
            agents: snapshot.agents.len(),
            apps: snapshot.apps.len(),
            tasks: snapshot.tasks.len(),
        },
    })
}

fn json_round_trip<T>(value: &T) -> bool
where
    T: Serialize + DeserializeOwned,
{
    let Ok(encoded) = serde_json::to_string(value) else {
        return false;
    };
    serde_json::from_str::<T>(&encoded).is_ok()
}

fn self_check_persistence() -> Result<(bool, u64, bool), String> {
    let db = std::env::temp_dir().join(format!(
        "aether-core-self-check-{}-{}.sqlite",
        std::process::id(),
        UnixMillis::now_for_self_check()
    ));
    let platform = WindowsPlatform::new();
    let system_id = "aether-core-self-check";
    PersistentCore::initialize(&platform, &db, system_id, CORE_VERSION, PROTOCOL_VERSION)
        .map_err(|error| error.to_string())?;
    let core =
        PersistentCore::open(&platform, &db, system_id, true).map_err(|error| error.to_string())?;
    let epoch = core.epoch();
    let ready = core.business_allowed();
    drop(core);
    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_file(aether_platform_api::writer_lock_path(&db));
    Ok((true, epoch, ready))
}

trait SelfCheckNow {
    fn now_for_self_check() -> u64;
}

impl SelfCheckNow for UnixMillis {
    fn now_for_self_check() -> u64 {
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| {
                u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
            })
    }
}
