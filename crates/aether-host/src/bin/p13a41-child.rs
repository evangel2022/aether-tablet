//! P1-3A-41: crash-recovery harness child.
//!
//! A minimal `serve`-shaped host whose agent executor *ignores* cancellation and
//! parks until the parent releases it. That combination is what a real crash
//! test needs and what no existing executor provides:
//!
//!   * `BlockingAgentExecutor` (the production test seam) honours
//!     `request.is_cancelled()`, so the moment the Runtime observes a
//!     cancellation it returns `Cancelled` and the run settles -- the row can no
//!     longer be left `running + cancel_requested`, which is exactly the state a
//!     crash has to be measured from.
//!   * The deterministic executor finishes in milliseconds.
//!
//! So this binary supplies a third strategy: park, ignore the cancel flag, and
//! only return when the release file appears or the bounded hold expires. The
//! parent kills this process while the attempt is still parked, which is how the
//! interrupted row is produced *really* (no SQL seeding).
//!
//! This is a test harness, not a production host entry. It is only built as a
//! `src/bin/` target of the `aether-host` test crate and is never part of the
//! shipped `aether-core` binary.
//!
//! Environment (all required unless noted):
//!   AETHER_DATA_DIR              isolated Core data directory
//!   AETHER_HTTP_PORT             loopback port for the HTTP host
//!   AETHER_P13A41_RELEASE_FILE   file whose appearance ends the parked attempt
//!   AETHER_P13A41_HOLD_SECS      optional bound, default 120

use std::io::Write as _;
use std::time::{Duration, Instant};

use aether_core::persistent_core::{
    start_application_runtime_with_agent_executor, PersistentCore,
};
use aether_core::{
    AgentExecutionOutcome, AgentExecutionRecord, AgentExecutionRequest, AgentExecutor,
    AgentStage, AgentStageEvidence, ExecutionError, EXECUTOR_KIND_DETERMINISTIC,
};
use aether_host::http_host::start_http_host;
use aether_platform_windows::WindowsPlatform;

const EXIT_STARTUP_FAILED: u8 = 1;

/// Parks one attempt and ignores the Runtime's cancellation signal.
struct ParkedExecutor {
    release: std::path::PathBuf,
    hold: Duration,
}

impl AgentExecutor for ParkedExecutor {
    fn executor_kind(&self) -> &'static str {
        EXECUTOR_KIND_DETERMINISTIC
    }

    fn execute_agent(
        &self,
        request: &AgentExecutionRequest,
    ) -> Result<AgentExecutionRecord, ExecutionError> {
        // The attempt row was committed before this call, so the identity below
        // names the row the parent will inspect.
        let attempt_id = format!(
            "{}:{}",
            request.agent_run_id,
            request.expected_agent_run_revision + 1
        );
        // Advisory only. The parent verifies the persisted row itself; this line
        // just tells it *when* there is something to verify. Flushed so the
        // parent cannot read it before it exists.
        println!(
            "P13A41_ATTEMPT_PARKED run_id={} attempt_id={} revision={}",
            request.agent_run_id, attempt_id, request.expected_agent_run_revision
        );
        let _ = std::io::stdout().flush();

        // Deliberately NOT checking `request.is_cancelled()`. A real crash never
        // gives the executor the chance to react to a cancellation, and the test
        // needs the row to stay `running` after one has been recorded.
        let deadline = Instant::now() + self.hold;
        while Instant::now() < deadline {
            if self.release.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let detail = "parked attempt released by the harness";
        let stages: Vec<AgentStageEvidence> = AgentStage::ALL
            .iter()
            .map(|stage| AgentStageEvidence::new(*stage, false, detail))
            .collect();
        Ok(AgentExecutionRecord::new(
            AgentExecutionOutcome::Failed {
                failure_code: "agent.p13a41_parked_attempt".to_owned(),
            },
            stages,
            "p13a41:parked",
        ))
    }
}

fn env_required(name: &str) -> String {
    match std::env::var(name) {
        Ok(value) => value,
        Err(_) => {
            eprintln!("p13a41-child: {name} is required");
            std::process::exit(2);
        }
    }
}

fn main() -> std::process::ExitCode {
    let data_dir = env_required("AETHER_DATA_DIR");
    let port: u16 = match env_required("AETHER_HTTP_PORT").trim().parse() {
        Ok(port) if port != 0 => port,
        _ => {
            eprintln!("p13a41-child: AETHER_HTTP_PORT must be a non-zero port");
            return std::process::ExitCode::from(2);
        }
    };
    let release = std::path::PathBuf::from(env_required("AETHER_P13A41_RELEASE_FILE"));
    let hold_secs: u64 = std::env::var("AETHER_P13A41_HOLD_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(120);

    let root = std::path::PathBuf::from(&data_dir);
    if let Err(error) = std::fs::create_dir_all(&root) {
        eprintln!("startup_failed stage=create_data_dir error={error}");
        return std::process::ExitCode::from(EXIT_STARTUP_FAILED);
    }
    let db_path = root.join("state.sqlite3");
    let platform = WindowsPlatform::new();

    // A stale release file would let the parked attempt straight through.
    let _ = std::fs::remove_file(&release);

    if !db_path.exists() {
        if let Err(error) =
            PersistentCore::initialize(&platform, &db_path, "aether-system", "0.1.0", 1)
        {
            eprintln!("startup_failed stage=initialize error={error}");
            return std::process::ExitCode::from(EXIT_STARTUP_FAILED);
        }
    }
    let core = match PersistentCore::open(&platform, &db_path, "aether-system", true) {
        Ok(core) => core,
        Err(error) => {
            eprintln!("startup_failed stage=recovery_admission error={error}");
            return std::process::ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };

    let executor = Box::new(ParkedExecutor {
        release,
        hold: Duration::from_secs(hold_secs),
    });
    let runtime = start_application_runtime_with_agent_executor(core, executor);
    let host = match start_http_host(runtime, port) {
        Ok(host) => host,
        Err(error) => {
            eprintln!("startup_failed stage=http_listener error={error}");
            return std::process::ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };

    // The parent's ready signal: the listener is bound and the Core is running.
    println!("http_listen=http://{}", host.authority());
    println!("host_state=Running");
    println!("running_pid={}", std::process::id());
    let _ = std::io::stdout().flush();

    // Park until the parent closes stdin, exactly like `aether-core serve`. The
    // crash test never takes this path: it kills the process instead.
    let mut sink = [0_u8; 256];
    let mut stdin = std::io::stdin();
    loop {
        match std::io::Read::read(&mut stdin, &mut sink) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }

    println!("shutdown_begin");
    match host.shutdown() {
        Ok(report) => {
            println!("runtime_terminal={}", report.terminal_state);
        }
        Err(error) => {
            eprintln!("shutdown_failed error={error}");
        }
    }
    std::process::ExitCode::SUCCESS
}
