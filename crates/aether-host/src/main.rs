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
    /// P1-3A-5: LLM configuration probe. No provider is contacted and the
    /// stored credential is never read; only presence is reported.
    llm: serde_json::Value,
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
        // P1-3A-7: credential management. The key is read from **stdin**, never
        // from argv: an argument would land in the process table and shell
        // history, which is exactly the leak this store exists to prevent.
        [arg] if arg == "--set-credential" => set_credential_command(),
        [arg] if arg == "--clear-credential" => clear_credential_command(),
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
    println!("  aether-core --set-credential        store an LLM API key (read from stdin)");
    println!("  aether-core --clear-credential      delete the stored LLM API key");
    println!("  aether-core --version               print version");
    println!("  aether-core --help                  print this help");
    println!();
    println!("environment:");
    println!("  AETHER_DATA_DIR   override the Core data directory (default: %LOCALAPPDATA%\\AetherOS\\Core)");
    println!("  AETHER_LLM_PROVIDER   openai | deepseek | ollama");
    println!("  AETHER_LLM_MODEL      model identifier");
    println!("  AETHER_LLM_ENDPOINT   provider base URL (https, or loopback for ollama)");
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


/// P1-3A-5: build the DPAPI-backed credential provider for `data_root`.
///
/// Reading the store defensively: a missing or unreadable store is a normal
/// state, not a startup failure. The provider reports the problem when a key is
/// actually requested, so the Host still starts and every non-LLM feature keeps
/// working. Nothing here reads the key eagerly.
fn credential_provider(
    data_root: &std::path::Path,
) -> aether_host::credentials::DpapiCredentialProvider {
    aether_host::credentials::DpapiCredentialProvider::new(
        aether_host::credentials::CredentialStore::in_data_dir(data_root),
    )
}

/// P1-3A-5: resolve the configured LLM provider and model.
///
/// Returns `None` when no provider is configured, which keeps the deterministic
/// executor in place. Selection is explicit: nothing is chosen at random and no
/// provider is ever substituted for another.
///
/// The gateway built here already carries the DPAPI credential provider, so the
/// only remaining wiring step is handing the executor to the runtime. Reported
/// by `--self-check` so an operator can see whether the Host is configured for a
/// model without needing to read the source.
fn configured_llm(
    data_root: &std::path::Path,
) -> Option<(
    Arc<aether_llm::LlmGateway>,
    aether_llm::ProviderId,
    String,
)> {
    let provider_token = env::var("AETHER_LLM_PROVIDER").ok()?;
    let provider = aether_llm::ProviderId::parse(&provider_token)?;
    let model = env::var("AETHER_LLM_MODEL").ok().filter(|m| !m.trim().is_empty())?;
    let endpoint = env::var("AETHER_LLM_ENDPOINT").ok().filter(|e| !e.trim().is_empty())?;

    let config = aether_llm::ProviderConfig {
        provider,
        endpoint,
        model: model.clone(),
        enabled: true,
    };
    let gateway = aether_llm::LlmGateway::new(
        vec![config],
        Box::new(aether_llm::transport::UreqTransport::new()),
    )
    .with_credentials(Box::new(credential_provider(data_root)));
    Some((Arc::new(gateway), provider, model))
}

/// P1-3A-5: describe the LLM configuration without contacting anything.
///
/// Uses the real data root so the reported availability reflects what a run
/// would actually see. It only *builds* a provider and reads whether a store is
/// present; it never loads a key and never performs a request.
fn llm_status(data_root: &std::path::Path) -> serde_json::Value {
    let store = aether_host::credentials::CredentialStore::in_data_dir(data_root);
    match configured_llm(data_root) {
        Some((_gateway, provider, model)) => serde_json::json!({
            "configured": true,
            "provider": provider.as_str(),
            "model": model,
            "credential_present": store.exists(),
        }),
        None => serde_json::json!({
            "configured": false,
            "credential_present": store.exists(),
        }),
    }
}

/// P1-6B: a test-only agent strategy that completes with files.
///
/// Lives here rather than in the Core because reading a file is a filesystem
/// operation, and `aether-core` is a core-role crate that must not perform one.
/// This crate is the composition root: it already owns the artifact store, the
/// credential store and the data root, so a fixture read belongs here too.
///
/// Compiled only with the `agent-executor-injection` feature, and reachable only
/// from the injection startup path, so a production build contains none of it.
#[cfg(feature = "agent-executor-injection")]
mod testing_executor {
    use std::path::PathBuf;

    use aether_core::{
        AgentArtifact, AgentDelivery, AgentExecutionOutcome, AgentExecutionRecord,
        AgentExecutionRequest, AgentExecutor, AgentStage, AgentStageEvidence, DeliveryProvenance,
        ExecutionError, EXECUTOR_KIND_DETERMINISTIC,
    };

    /// Completes immediately with a fixed answer and the files named in the
    /// environment, so a harness can drive
    /// "an attempt produced files -> the conversation received them" against a
    /// real Host without a provider.
    ///
    /// The shape mirrors a real strategy: the record names stages, an outcome, a
    /// delivery and its provenance. Only the content is predetermined.
    pub(super) struct FileProducingExecutor {
        answer: String,
        files: Vec<(String, PathBuf)>,
    }

    /// Read the fixture description.
    ///
    /// Format: `AETHER_B2_5_FILES` names a text file with one entry per line,
    /// `NAME<TAB>PATH`. A line with no tab is ignored, and an empty list means
    /// "not configured" so startup keeps the previous behaviour.
    pub(super) fn configured() -> Option<FileProducingExecutor> {
        let spec = std::env::var_os("AETHER_B2_5_FILES")?;
        let text = std::fs::read_to_string(PathBuf::from(spec)).ok()?;
        let mut files = Vec::new();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            if let Some((name, path)) = line.split_once('\t') {
                files.push((name.to_owned(), PathBuf::from(path)));
            }
        }
        if files.is_empty() {
            return None;
        }
        let answer = std::env::var("AETHER_B2_5_ANSWER")
            .unwrap_or_else(|_| "files attached".to_owned());
        Some(FileProducingExecutor { answer, files })
    }

    impl AgentExecutor for FileProducingExecutor {
        fn executor_kind(&self) -> &'static str {
            // Nothing here called a model, and the token says so. Labelling it
            // `llm` would be the one false claim this field exists to prevent.
            EXECUTOR_KIND_DETERMINISTIC
        }

        fn execute_agent(
            &self,
            _request: &AgentExecutionRequest,
        ) -> Result<AgentExecutionRecord, ExecutionError> {
            let mut stages = Vec::with_capacity(AgentStage::ALL.len());
            for stage in AgentStage::ALL.iter().copied() {
                stages.push(AgentStageEvidence::new(stage, true, "ok"));
            }

            let mut artifacts = Vec::with_capacity(self.files.len());
            for (name, path) in &self.files {
                let bytes = std::fs::read(path).map_err(|error| ExecutionError {
                    reason: format!("cannot read fixture {}: {error}", path.display()),
                })?;
                // The same constructor a real strategy uses, so the same size
                // bound applies.
                artifacts.push(AgentArtifact::new(
                    name.clone(),
                    "application/octet-stream",
                    bytes,
                )?);
            }

            let mut record = AgentExecutionRecord::new(
                AgentExecutionOutcome::Completed,
                stages,
                format!("delivered {} file(s)", artifacts.len()),
            );
            record.delivery = Some(AgentDelivery {
                content_kind: "markdown",
                content: self.answer.clone(),
                artifacts,
                provenance: DeliveryProvenance::Deterministic {
                    provider_id: "aether-p16b-test-executor",
                },
            });
            Ok(record)
        }
    }
}

/// P1-3A-6: build the agent strategy the runtime should run.
///
/// Returns `None` when no provider is configured, which leaves the runtime on its
/// deterministic default — the behaviour every build had before this phase.
///
/// When a provider *is* configured the strategy is a real `LlmAgentExecutor`
/// wired to the DPAPI-backed credential provider. Two properties are deliberate:
///
/// * **The credential is resolved by the Host, not the Core.** `aether-llm` holds
///   the `CredentialProvider` trait and the network transport; the file and the
///   DPAPI call stay in this crate. Neither the Core nor the LLM crate gains
///   filesystem access.
/// * **A missing credential is not a startup failure.** The provider fails closed
///   when the key is requested, so the Host still starts, every non-LLM feature
///   works, and the run fails with a clear reason instead of a silent regression
///   to deterministic output.
fn configured_agent_executor(
    data_root: &std::path::Path,
) -> Option<Box<dyn aether_core::AgentExecutor>> {
    let (gateway, provider, model) = configured_llm(data_root)?;
    Some(Box::new(aether_llm::executor::LlmAgentExecutor::new(
        gateway,
        provider,
        model,
        aether_llm::GatewayLimits::default(),
    )))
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
            if let Some(diagnostics) = backup_diagnostics_json(&error) {
                eprintln!("backup_diagnostics={diagnostics}");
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
            if let Some(diagnostics) = backup_diagnostics_json(&error) {
                eprintln!("backup_diagnostics={diagnostics}");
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
    // P1-6B: the injected runtime is given the same artifact store the production
    // path has. Two strategies are offered, chosen by the environment alone:
    //   * `AETHER_B2_5_FILES` present -> an executor that completes with files,
    //     so a harness can drive "attempt produced files -> they were delivered";
    //   * otherwise -> the existing blocking executor, unchanged.
    let host = {
        let artifact_root = aether_host::artifact_fs::configured_artifact_root();
        let artifact_store: Arc<dyn aether_core::ArtifactStore> =
            match aether_host::artifact_fs::FileArtifactStore::open(&artifact_root).map(
                |store| Arc::new(store) as Arc<dyn aether_core::ArtifactStore>,
            ) {
                Ok(store) => store,
                Err(error) => {
                    eprintln!("startup_failed stage=artifact_store error={error}");
                    return ExitCode::from(EXIT_STARTUP_FAILED);
                }
            };
        let runtime = match testing_executor::configured() {
            Some(executor) => aether_core::persistent_core::
                start_application_runtime_with_agent_executor_and_store(
                    core,
                    Box::new(executor),
                    Arc::clone(&artifact_store),
                ),
            None => aether_core::persistent_core::
                start_application_runtime_with_blocking_agent_executor(core),
        };
        // AETHER-LOCAL-IDENTITY-2B: the auth routes need a handle on the
        // identity tables. Without this the Host starts with no identity store
        // and every `/api/v1/auth/*` call answers 503 -- which is exactly what
        // the first desktop run showed.
        let identity = aether_host::local_identity_host::IdentityStore::new(db_path.clone());
        match http_host::start_http_host_with_artifact_store_and_identity(
            runtime,
            identity,
            port,
        ) {
            Ok(host) => host,
            Err(error) => {
                eprintln!("startup_failed stage=http_listener error={error}");
                return ExitCode::from(EXIT_STARTUP_FAILED);
            }
        }
    };
    #[cfg(not(feature = "agent-executor-injection"))]
    // P1-3A-6: the production startup path.
    //
    // With `AETHER_LLM_PROVIDER` + `AETHER_LLM_MODEL` + `AETHER_LLM_ENDPOINT` set,
    // the runtime is started with a real `LlmAgentExecutor` built here; otherwise
    // it keeps the deterministic default, exactly as before.
    //
    // The strategy is installed through the Core's `AgentExecutor` seam, which is
    // the only thing it receives: no Store, no connection, no credential. The key
    // is resolved on this side, at call time, by `DpapiCredentialProvider`.
    let host = match configured_agent_executor(&root) {
        // P1-6B: a model-backed strategy can produce files, and the runtime loop
        // is what turns them into artifacts -- so the loop needs the store, not
        // just the API. Both are handed the same instance: the loop writes, the
        // download route reads, and one store means a file the loop stored is the
        // file the route serves.
        //
        // Without this the loop reports "no store" and an answer's files are
        // silently dropped while the text still arrives -- the one failure mode
        // that would look like success.
        Some(agent_executor) => {
            let artifact_root = aether_host::artifact_fs::configured_artifact_root();
            let artifact_store: Arc<dyn aether_core::ArtifactStore> =
                match aether_host::artifact_fs::FileArtifactStore::open(&artifact_root).map(
                    |store| Arc::new(store) as Arc<dyn aether_core::ArtifactStore>,
                ) {
                    Ok(store) => store,
                    Err(error) => {
                        eprintln!("startup_failed stage=artifact_store error={error}");
                        return ExitCode::from(EXIT_STARTUP_FAILED);
                    }
                };
            let identity = aether_host::local_identity_host::IdentityStore::new(db_path.clone());
            match http_host::start_http_host_with_artifact_store_and_identity(
                aether_core::persistent_core::
                    start_application_runtime_with_agent_executor_and_store(
                        core,
                        agent_executor,
                        Arc::clone(&artifact_store),
                    ),
                identity,
                port,
            ) {
                Ok(host) => host,
                Err(error) => {
                    eprintln!("startup_failed stage=http_listener error={error}");
                    return ExitCode::from(EXIT_STARTUP_FAILED);
                }
            }
        }
        None => {
            let identity =
                aether_host::local_identity_host::IdentityStore::new(db_path.clone());
            match http_host::start_http_host_from_core_with_identity(core, identity, port) {
            Ok(host) => host,
            Err(error) => {
                // A listener failure must fail startup, never run without the API.
                eprintln!("startup_failed stage=http_listener error={error}");
                return ExitCode::from(EXIT_STARTUP_FAILED);
            }
            }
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

/// A structurally tagged line describing a refused pre-migration backup.
///
/// AETHER-DB-BACKUP-ERROR-UX-1. The desktop shell reads Host stderr, and a
/// free-text `startup_failed ... error=backup failed: ...` line is not something
/// it can classify without guessing. This emits one extra line whose payload is
/// a small JSON object: the shell parses it, decides which guidance to show, and
/// never has to pattern-match prose.
///
/// # What is in it, and what is not
///
/// `detail` is the Core's diagnostic text verbatim. It names the backup
/// directory and the SQLite message, which is exactly what the person needs to
/// act on, and it never contains a password, a token or an API key — the backup
/// path has no credentials in it. The object is emitted only for
/// [`StartupError::BackupFailed`]; every other startup failure keeps its
/// existing output byte-for-byte.
fn backup_diagnostics_json(error: &StartupError) -> Option<String> {
    let StartupError::BackupFailed(detail) = error else {
        return None;
    };
    let payload = serde_json::json!({
        "kind": "backup_failed",
        "detail": detail,
        "backup_dir": backup_dir_for_diagnostics(),
    });
    serde_json::to_string(&payload).ok()
}

/// The directory a refused backup would have been written to, for the UI.
///
/// Mirrors `aether_core`'s layout without reaching into its private module: the
/// backups live in a `backups` directory beside the database, and the database
/// is `<data_root>/state.sqlite3`.
fn backup_dir_for_diagnostics() -> Option<String> {
    let root = data_root().ok()?;
    Some(root.join("backups").display().to_string())
}

/// P1-3A-7: store an LLM API key, read from stdin.
///
/// # Why stdin and not an argument
///
/// A key passed as `--credential sk-...` would be visible in the process table to
/// every user on the machine, and in shell history. Reading stdin keeps it out of
/// both. The value is never echoed back, and on success the only output is a
/// fixed line.
///
/// # What it writes
///
/// DPAPI ciphertext under `data_root()/credentials.bin`, through the same
/// `CredentialStore` the running Host uses. No plaintext file, no temporary copy.
fn set_credential_command() -> ExitCode {
    let root = match data_root() {
        Ok(root) => root,
        Err(error) => {
            eprintln!("aether-core: {error}");
            return ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };

    let key = match read_credential_stdin() {
        Ok(key) => key,
        Err(reason) => {
            eprintln!("aether-core: {reason}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    let store = aether_host::credentials::CredentialStore::in_data_dir(&root);
    match store.store(&key) {
        Ok(()) => {
            // Report the outcome only. Never the key, never its length.
            println!("credential stored");
            ExitCode::SUCCESS
        }
        Err(error) => {
            // `CredentialStoreError` carries only static labels and error kinds.
            eprintln!("aether-core: could not store the credential: {error}");
            ExitCode::from(EXIT_STARTUP_FAILED)
        }
    }
}

/// P1-3A-7: delete the stored LLM API key. Idempotent.
fn clear_credential_command() -> ExitCode {
    let root = match data_root() {
        Ok(root) => root,
        Err(error) => {
            eprintln!("aether-core: {error}");
            return ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };

    let store = aether_host::credentials::CredentialStore::in_data_dir(&root);
    match store.delete() {
        Ok(()) => {
            println!("credential removed");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("aether-core: could not remove the credential: {error}");
            ExitCode::from(EXIT_STARTUP_FAILED)
        }
    }
}

/// Read one line from stdin as an API key.
///
/// Trailing newline is stripped; the value is otherwise used verbatim (a key may
/// legitimately contain spaces or punctuation). An empty value is refused rather
/// than stored: an empty secret would silently become "authenticated with
/// nothing".
fn read_credential_stdin() -> Result<aether_llm::SecretKey, String> {
    use std::io::BufRead;

    let mut line = String::new();
    let stdin = std::io::stdin();
    stdin
        .lock()
        .read_line(&mut line)
        .map_err(|error| format!("could not read stdin: {}", error.kind()))?;

    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err("no credential supplied on stdin".to_owned());
    }
    Ok(aether_llm::SecretKey::new(trimmed.to_owned()))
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
    let credential_check = self_check_credentials();

    Ok(SelfCheckReport {
        ok: hello_accepted
            && ping_ok
            && snapshot_metadata_ok
            && serialization_ok
            && persistent_check.is_ok()
            && credential_check.is_ok(),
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
        llm: self_check_llm_status(),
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

/// P1-3A-5: prove the credential store works, entirely inside a temp directory.
///
/// Runs a full DPAPI round-trip through the real store: write, read back,
/// confirm the on-disk file carries no plaintext, then delete. It **never**
/// touches the real data directory — the directory is created under the OS temp
/// root and removed afterwards — so a self-check can never create a credential
/// file in a user's profile.
fn self_check_credentials() -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "aether-core-self-check-creds-{}-{nanos}-{suffix}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).map_err(|error| format!("credentials: {error}"))?;

    let result = (|| -> Result<(), String> {
        use aether_llm::{CredentialProvider, ProviderId, SecretKey};

        let provider = credential_provider(&dir);
        let store = provider.store();

        // Absent store must read as "no credential", never as an empty key.
        if store.load().is_ok() {
            return Err("credentials: empty store reported a usable key".to_owned());
        }

        let probe = "self-check-not-a-real-credential";
        store
            .store(&SecretKey::new(probe))
            .map_err(|error| error.to_string())?;

        // The store must hold ciphertext, never the probe in the clear.
        //
        // Explicit sliding comparison, not `.windows(n)`: the architecture checker
        // treats the identifier `windows` as a platform path segment, and a false
        // positive there would weaken a boundary check.
        let raw = std::fs::read(store.path()).map_err(|error| error.to_string())?;
        let needle = probe.as_bytes();
        let contains_plaintext = raw
            .len()
            .checked_sub(needle.len())
            .is_some_and(|last| (0..=last).any(|start| &raw[start..start + needle.len()] == needle));
        if contains_plaintext {
            return Err("credentials: plaintext found in the store file".to_owned());
        }

        let resolved = provider
            .resolve(ProviderId::OpenAi)
            .map_err(|error| error.to_string())?;
        if &*resolved != probe {
            return Err("credentials: round-trip returned a different value".to_owned());
        }

        store.delete().map_err(|error| error.to_string())?;
        if store.exists() {
            return Err("credentials: delete left the file behind".to_owned());
        }
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&dir);
    result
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

/// P1-3A-5: the LLM section of `--self-check`.
///
/// Deliberately side-effect free: it resolves the *configured* data root the same
/// way `run` would, then reports whether a provider is configured and whether a
/// credential file exists. It never loads the key, never decrypts, and never
/// performs a request — so running `--self-check` cannot create or modify a
/// credential file.
fn self_check_llm_status() -> serde_json::Value {
    match data_root() {
        Ok(root) => llm_status(&root),
        Err(reason) => serde_json::json!({
            "configured": false,
            "credential_present": false,
            "data_root_error": reason,
        }),
    }
}
