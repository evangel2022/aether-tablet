//! Headless Aether OS System Core foundation.
//!
//! B1/R2 deliberately implements only lifecycle-independent API calls:
//! `hello`, `ping` and `getSnapshot`. There is no IPC server, no scheduler and
//! no event bus. P1.3 adds a private SQLite persistence foundation under the
//! future Core Loop module tree; there is still no Core Loop, Event Journal,
//! Outbox or platform/UI access.

pub mod core_gate;
mod core_loop;
mod core_query;
/// CP2-B1 public Core Application API (the only supported application boundary).
pub mod host_api;

/// CP2-B1 application runtime composition: start an admitted Core and obtain an
/// opaque runtime owner exposing only [`host_api::CoreTaskApi`].
pub mod app_runtime;
pub mod persistent_core;

/// AETHER-LOCAL-IDENTITY: the local user's profile and credential types.
///
/// Exported by name rather than by opening `core_loop::persistence`: the Host
/// needs exactly these five things to answer the login endpoints, and handing it
/// the Store would also hand it the task tables.
pub mod local_identity_types {
    // The guard test `cl_06_no_public_store_or_production_core_loop_entry`
    // forbids re-exporting anything from `core_loop` in this file, because that
    // would make every persistence type reachable. These aliases name the five
    // identity types without re-exporting the module.
    pub type LocalIdentityState = crate::core_loop::persistence::LocalIdentityState;
    pub type LocalUserProfile = crate::core_loop::persistence::LocalUserProfile;
    pub type LocalUserCredential = crate::core_loop::persistence::LocalUserCredential;
    pub type LocalIdentityError = crate::core_loop::persistence::LocalIdentityError;
    pub const AVATAR_TONES: &[&str] = crate::core_loop::persistence::AVATAR_TONES;
}

/// Core runtime loop (P2.2.2).
pub use persistent_core::start_admitted_runtime;

/// # P1-1C-FIX: the external Executor extension point
///
/// These are deliberately the execution *contract* and nothing else:
///
/// * [`Executor`] — the trait a caller implements to supply an execution
///   strategy.
/// * [`ExecutionRequest`] — what the Runtime hands the executor.
/// * [`ExecutionOutcome`] / [`ExecutionError`] — what the executor reports.
/// * [`ExecutionRecord`] / [`ExecutionStepRecord`] — the step trail the Runtime
///   persists on the executor's behalf.
///
/// # P1-1C-FIX-R1: sourced from the `app_runtime` facade
///
/// The crate root deliberately does **not** name `core_loop`. The seven
/// execution types are re-exported out of [`app_runtime`], which is one of the
/// two sanctioned windows onto the private `core_loop` tree. `core_loop` itself
/// stays a private module (`mod core_loop;`).
///
/// What is deliberately **not** exported: `RuntimeLoop`, `Store`, the SQLite
/// connection, the Outbox mutation API, `RecoveryCoordinator`,
/// `RecoveryEvidenceCollector`, the Recovery Barrier internals, the read/write
/// transaction types, or the `core_loop` / `persistence` modules themselves. The
/// executor therefore has no path to commit Task state; it only returns a result
/// that the Runtime commits on its behalf after lease and revision checks.
///
/// Pair with [`persistent_core::start_application_runtime_with_executor`].
pub use app_runtime::{
    AgentArtifact, AgentDelivery, AgentExecutionOutcome, AgentExecutionRecord, AgentExecutionRequest,
    AgentExecutor, AgentStage, AgentStageEvidence, ArtifactStore, ArtifactStoreError,
    DeliveryProvenance, is_valid_storage_key, ExecutionError, ExecutionOutcome, ExecutionRecord, ExecutionRequest,
    ExecutionStepRecord, ExecutionStepStatus, Executor, StoredArtifact,
    ArtifactPayload, ConversationCommand, ConversationCommandError, ConversationCommandSuccess,
    ConversationDeleteReport,
    DeliveryDraft, DeliveryOutcome,
    api_is_safe_filename,
    EXECUTOR_KIND_DETERMINISTIC, EXECUTOR_KIND_LLM, MAX_ARTIFACT_BYTES,
};
pub mod startup;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aether_domain::UnixMillis;
use aether_platform_api::PlatformProvider;
use aether_protocol::{
    AgentSnapshot, AppManifest, CoreError, CoreErrorCode, HelloRequest, HelloResponse, PingRequest,
    PingResponse, SnapshotRequest, SnapshotResponse, TaskSnapshot, CORE_VERSION, PROTOCOL_VERSION,
};
use core_gate::{CoreGateError, CoreLifecycle, CoreQuarantineGate};
use startup::{StartupFence, StartupFenceError, StartupStage};

#[derive(Debug, Default)]
struct CoreState {
    agents: Vec<AgentSnapshot>,
    apps: Vec<AppManifest>,
    tasks: Vec<TaskSnapshot>,
}

/// The System Core foundation.
///
/// State is owned by the Core, never by a React context. The current state
/// intentionally starts empty; this stage only proves the boundary and
/// snapshot contract.
#[derive(Debug)]
pub struct Core {
    state: CoreState,
    platform: Option<Arc<dyn PlatformProvider>>,
    gate: Arc<CoreQuarantineGate>,
    startup: Arc<StartupFence>,
}

impl Core {
    /// Construct a Core without a platform provider.
    ///
    /// Production hosts must use [`Core::new_with_platform`] so platform
    /// services are injected at the composition root. This constructor exists
    /// for lifecycle-independent tests and does not open persistence.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: CoreState::default(),
            platform: None,
            gate: Arc::new(CoreQuarantineGate::new()),
            startup: Arc::new(StartupFence::new()),
        }
    }

    /// Construct a Core with injected platform services.
    #[must_use]
    pub fn new_with_platform(platform: Arc<dyn PlatformProvider>) -> Self {
        Self {
            state: CoreState::default(),
            platform: Some(platform),
            gate: Arc::new(CoreQuarantineGate::new()),
            startup: Arc::new(StartupFence::new()),
        }
    }

    /// Whether platform services were injected by the composition root.
    #[must_use]
    pub fn has_platform(&self) -> bool {
        self.platform.is_some()
    }

    /// Current irreversible Core lifecycle state.
    #[must_use]
    pub fn lifecycle(&self) -> CoreLifecycle {
        self.gate.lifecycle()
    }

    /// Enter Core-level quarantine. Irreversible for the process lifetime.
    pub fn quarantine(&self, reason: impl Into<String>) {
        self.gate.quarantine(reason);
    }

    /// Enter irreversible shutdown. The process-owned WriterLock is not released.
    pub fn begin_shutdown(&self) {
        self.gate.begin_shutdown();
    }

    /// Business operations require a RUNNING gate.
    pub fn ensure_business_allowed(&self) -> Result<(), CoreGateError> {
        self.gate.check_business()
    }

    /// Store creation requires a RUNNING gate (same-process recreation cannot
    /// bypass quarantine).
    pub fn ensure_store_open_allowed(&self) -> Result<(), CoreGateError> {
        self.gate.check_store_open()
    }

    /// Dispatch admission requires a RUNNING gate.
    pub fn ensure_dispatch_allowed(&self) -> Result<(), CoreGateError> {
        self.gate.check_dispatch()
    }

    /// Shared process gate for the Core-owned persistence component.
    #[must_use]
    pub fn gate(&self) -> Arc<CoreQuarantineGate> {
        Arc::clone(&self.gate)
    }

    /// Current startup admission stage (`None` once failed).
    #[must_use]
    pub fn startup_stage(&self) -> Option<StartupStage> {
        self.startup.stage()
    }

    /// Advance the ordered startup admission. Recovery Barrier is mandatory
    /// before `Running`; this only enforces the sequence, not recovery logic.
    pub fn advance_startup(&self, stage: StartupStage) -> Result<(), StartupFenceError> {
        self.startup.advance_to(stage)
    }

    /// Mark startup admission failed; subsequent advancement is denied.
    pub fn fail_startup(&self, reason: impl Into<String>) {
        self.startup.fail(reason);
    }

    /// Business readiness requires successful `Running` admission.
    #[must_use]
    pub fn startup_ready(&self) -> bool {
        self.startup.is_business_ready()
    }

    #[must_use]
    pub fn hello(&self, request: &HelloRequest) -> HelloResponse {
        let request_id = request.request_id.as_str().trim();
        let accepted = !request_id.is_empty() && request.protocol_version == PROTOCOL_VERSION;
        let error = if request_id.is_empty() {
            Some(CoreError {
                code: CoreErrorCode::InvalidRequest,
                message: "request_id must not be empty".to_owned(),
                retryable: false,
            })
        } else if request.protocol_version != PROTOCOL_VERSION {
            Some(CoreError {
                code: CoreErrorCode::UnsupportedProtocolVersion,
                message: format!(
                    "unsupported protocol version {}; expected {PROTOCOL_VERSION}",
                    request.protocol_version
                ),
                retryable: false,
            })
        } else {
            None
        };

        HelloResponse {
            request_id: request.request_id.clone(),
            accepted,
            protocol_version: PROTOCOL_VERSION,
            core_version: CORE_VERSION.to_owned(),
            capabilities: vec!["simulation".to_owned(), "snapshot".to_owned()],
            server_time_ms: now_ms(),
            error,
        }
    }

    #[must_use]
    pub fn ping(&self, request: &PingRequest) -> PingResponse {
        PingResponse {
            request_id: request.request_id.clone(),
            received_at_ms: now_ms(),
            core_version: CORE_VERSION.to_owned(),
        }
    }

    #[must_use]
    pub fn get_snapshot(&self, request: &SnapshotRequest) -> SnapshotResponse {
        SnapshotResponse {
            request_id: request.request_id.clone(),
            protocol_version: PROTOCOL_VERSION,
            core_version: CORE_VERSION.to_owned(),
            generated_at_ms: now_ms(),
            agents: self.state.agents.clone(),
            apps: self.state.apps.clone(),
            tasks: self.state.tasks.clone(),
        }
    }
}

impl Default for Core {
    fn default() -> Self {
        Self::new()
    }
}

fn now_ms() -> UnixMillis {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    UnixMillis::from_millis(millis).unwrap_or(UnixMillis::MAX)
}

#[cfg(test)]
mod b4c_core_lifecycle_tests {
    use super::*;

    #[test]
    fn b4c_t04_core_shutdown_is_irreversible() {
        let core = Core::new();
        assert_eq!(core.lifecycle(), CoreLifecycle::Running);
        assert!(core.ensure_business_allowed().is_ok());
        core.quarantine("test");
        assert_eq!(core.lifecycle(), CoreLifecycle::Quarantined);
        assert!(core.ensure_business_allowed().is_err());
        core.begin_shutdown();
        assert_eq!(core.lifecycle(), CoreLifecycle::ShuttingDown);
        core.quarantine("late");
        assert_eq!(core.lifecycle(), CoreLifecycle::ShuttingDown);
        assert!(core.ensure_store_open_allowed().is_err());
        assert!(core.ensure_dispatch_allowed().is_err());
    }

    #[test]
    fn b4c_t08_core_startup_fence_requires_recovery_barrier() {
        let core = Core::new();
        assert!(!core.startup_ready());
        assert!(core
            .advance_startup(startup::StartupStage::PrivateCache)
            .is_ok());
        assert!(core
            .advance_startup(startup::StartupStage::CoreEpoch)
            .is_ok());
        assert!(core
            .advance_startup(startup::StartupStage::IdentitySchemaIntegrity)
            .is_ok());
        assert!(!core.startup_ready());
        assert!(core
            .advance_startup(startup::StartupStage::Running)
            .is_err());
        assert!(core
            .advance_startup(startup::StartupStage::RecoveryBarrier)
            .is_ok());
        assert!(core.advance_startup(startup::StartupStage::Running).is_ok());
        assert!(core.startup_ready());
    }
}
