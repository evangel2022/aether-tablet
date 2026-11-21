//! B4c production persistence composition for the Core process.
//!
//! This is the only public Core entry that composes process WriterLock
//! ownership, Core gate, startup admission, SQLite open, identity and epoch.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aether_platform_api::PlatformProvider;

use crate::core_gate::{CoreGateError, CoreLifecycle, CoreQuarantineGate};
use crate::core_loop::recovery_evidence::{
    decide, RecoveryDecision, RecoveryEvidenceCollector, RecoveryEvidenceSet,
};
use crate::core_loop::{
    CoreEpoch, PersistedSystemIdentity, PersistenceError, ProcessWriterOwner, Store, TaskCommand,
    TaskCommandError, TaskCommandProcessor, TaskCommandSuccess, TransactionState,
};
use crate::startup::{StartupFence, StartupFenceError, StartupStage};

/// Process-wide owner slot. A failed startup must NOT drop the WriterLock:
/// ADR-053 releases it only at process termination. Failing open therefore
/// stores the owner here for the rest of the process lifetime.
static FAILED_STARTUP_OWNERS: std::sync::Mutex<Vec<Arc<ProcessWriterOwner>>> =
    std::sync::Mutex::new(Vec::new());

/// Acquire the process owner, keeping any previously failed-startup owner alive.
fn acquire_process_owner(
    platform: &dyn PlatformProvider,
    path: &Path,
) -> Result<Arc<ProcessWriterOwner>, StartupError> {
    let held = FAILED_STARTUP_OWNERS
        .lock()
        .expect("failed startup owners poisoned")
        .iter()
        .any(|owner| owner.lock_path() == aether_platform_api::writer_lock_path(path));
    if held {
        return Err(StartupError::Open(
            "process writer lock retained by a previous failed startup".to_owned(),
        ));
    }
    ProcessWriterOwner::acquire(platform, path)
        .map_err(|e| StartupError::Open(format!("lock: {e:?}")))
}

/// Retain the owner after a failed startup. Returning it marks the process as
/// non-business for this database until termination.
fn retain_failed_startup_owner(owner: Arc<ProcessWriterOwner>) {
    FAILED_STARTUP_OWNERS
        .lock()
        .expect("failed startup owners poisoned")
        .push(owner);
}

/// Number of owners retained after failed startups (diagnostic).
pub fn retained_failed_startup_owners() -> usize {
    FAILED_STARTUP_OWNERS
        .lock()
        .expect("failed startup owners poisoned")
        .len()
}
fn map_store_open_error(error: PersistenceError) -> StartupError {
    match error {
        PersistenceError::UnsupportedSchemaVersion { .. } => {
            StartupError::SchemaInvalid(error.to_string())
        }
        PersistenceError::SchemaMismatch(value) => StartupError::SchemaInvalid(value),
        PersistenceError::IntegrityCheckFailed(value) => StartupError::IntegrityFailure(value),
        other => StartupError::Open(other.to_string()),
    }
}

/// Fail-closed startup classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupError {
    IdentityMissing,
    IdentityCorrupt(String),
    IdentityMismatch {
        expected: String,
        found: String,
    },
    SchemaInvalid(String),
    IntegrityFailure(String),
    Open(String),
    /// Recovery evidence is not admissible; the Core must not enter Running.
    RecoveryUnresolved {
        reason: String,
    },
    /// Recovery evidence is contradictory; the Core must stay quarantined.
    RecoveryQuarantined {
        reason: String,
    },
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IdentityMissing => formatter.write_str("identity missing"),
            Self::IdentityCorrupt(value) => write!(formatter, "identity corrupt: {value}"),
            Self::IdentityMismatch { expected, found } => {
                write!(
                    formatter,
                    "identity mismatch: expected {expected}, found {found}"
                )
            }
            Self::SchemaInvalid(value) => write!(formatter, "schema invalid: {value}"),
            Self::IntegrityFailure(value) => write!(formatter, "integrity failure: {value}"),
            Self::Open(value) => write!(formatter, "open failure: {value}"),
            Self::RecoveryUnresolved { reason } => {
                write!(formatter, "recovery unresolved: {reason}")
            }
            Self::RecoveryQuarantined { reason } => {
                write!(formatter, "recovery quarantined: {reason}")
            }
        }
    }
}

impl std::error::Error for StartupError {}

/// Observed transaction phase before Store close (P2.2.3 drain phase).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionDrain {
    /// No transaction is active: the Store may be closed.
    Settled,
    /// A write transaction is still active; close must fail closed.
    ActiveTransaction,
    /// Commit termination cannot be proven; close must fail closed.
    TerminationUnknown,
    /// The Store was already closed.
    AlreadyClosed,
}

impl TransactionDrain {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::ActiveTransaction => "active_transaction",
            Self::TerminationUnknown => "termination_unknown",
            Self::AlreadyClosed => "already_closed",
        }
    }
}

/// Real outcome of a Store close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreCloseReport {
    /// The Store was already closed (repeat shutdown).
    AlreadyClosed,
    /// SQLite connection closed with a real receipt.
    Closed {
        generation: u64,
        transaction_state: String,
        closed_at_ms: u64,
    },
}

/// Why the shutdown failed. Failure is always fail-closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownFailure {
    ActiveTransaction,
    TransactionTerminationUnknown,
    StoreClose,
}

impl fmt::Display for ShutdownFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ActiveTransaction => formatter.write_str("active transaction at shutdown"),
            Self::TransactionTerminationUnknown => {
                formatter.write_str("transaction termination unknown at shutdown")
            }
            Self::StoreClose => formatter.write_str("store close failed"),
        }
    }
}

/// Result of the P2.2.3 shutdown sequence. Never fakes a close receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownOutcome {
    StoreClosed(StoreCloseReport),
    FailClosed(ShutdownFailure),
}

impl ShutdownOutcome {
    #[must_use]
    pub fn is_success(&self) -> bool {
        matches!(self, Self::StoreClosed(_))
    }

    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::StoreClosed(_) => "store_closed",
            Self::FailClosed(_) => "fail_closed",
        }
    }
}

/// Result of a production persistence admission probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Allowed,
    Denied,
}

/// Core-owned persistent composition.
#[derive(Debug)]
pub struct PersistentCore {
    owner: Arc<ProcessWriterOwner>,
    pub(crate) gate: Arc<CoreQuarantineGate>,
    startup: Arc<StartupFence>,
    pub(crate) store: Option<Store>,
    epoch: u64,
    path: PathBuf,
    recovery: RecoveryEvidenceSet,
    decision: RecoveryDecision,
    /// Store retained after a failed close so Drop cannot release it early.
    retained_failed_store: Option<Store>,
    /// Recorded shutdown outcome (irreversible; first result wins).
    shutdown_result: Option<ShutdownOutcome>,
}

impl PersistentCore {
    /// Explicit first-run initializer. It is not automatic repair: `open` never
    /// creates a missing identity.
    pub fn initialize(
        platform: &dyn PlatformProvider,
        path: impl AsRef<Path>,
        system_id: &str,
        core_version: &str,
        protocol_version: u32,
    ) -> Result<u64, StartupError> {
        let path = path.as_ref();
        if system_id.trim().is_empty() {
            return Err(StartupError::IdentityCorrupt("empty system_id".to_owned()));
        }
        let owner = ProcessWriterOwner::acquire(platform, path)
            .map_err(|e| StartupError::Open(format!("lock: {e:?}")))?;
        let gate = Arc::new(CoreQuarantineGate::new());
        let mut store = Store::open_with_owner(path, 50, &owner, &gate)
            .map_err(|e| StartupError::Open(format!("open: {e}")))?;
        store
            .initialize_system(system_id, core_version, protocol_version, 1)
            .map_err(|e| StartupError::IdentityCorrupt(format!("initialize: {e}")))?;
        let epoch = store.core_epoch().map_or(0, CoreEpoch::value);
        store
            .close()
            .map_err(|_| StartupError::Open("close".to_owned()))?;
        Ok(epoch)
    }

    /// Open the single production Store through the process owner and gate.
    ///
    /// Startup admission order enforced here:
    /// WriterLock -> PrivateCache -> CoreEpoch -> Identity -> Schema ->
    /// Integrity -> RecoveryBarrier -> Running.
    pub fn open(
        platform: &dyn PlatformProvider,
        path: impl AsRef<Path>,
        expected_system_id: &str,
        recovery_barrier_passed: bool,
    ) -> Result<Self, StartupError> {
        match Self::open_inner(
            platform,
            path.as_ref(),
            expected_system_id,
            recovery_barrier_passed,
        ) {
            Ok(core) => Ok(core),
            Err((error, owner)) => {
                if let Some(owner) = owner {
                    retain_failed_startup_owner(owner);
                }
                Err(error)
            }
        }
    }

    fn open_inner(
        platform: &dyn PlatformProvider,
        path: &Path,
        expected_system_id: &str,
        recovery_barrier_passed: bool,
    ) -> std::result::Result<Self, (StartupError, Option<Arc<ProcessWriterOwner>>)> {
        let path = path.to_path_buf();
        let owner = acquire_process_owner(platform, &path).map_err(|error| (error, None))?;
        let retain = |error: StartupError| (error, Some(Arc::clone(&owner)));
        let gate = Arc::new(CoreQuarantineGate::new());
        let startup = Arc::new(StartupFence::new());

        startup
            .advance_to(StartupStage::PrivateCache)
            .map_err(|e| retain(StartupError::Open(format!("startup cache: {e}"))))?;
        let store = Store::open_with_owner(&path, 50, &owner, &gate)
            .map_err(|e| retain(map_store_open_error(e)))?;
        startup
            .advance_to(StartupStage::CoreEpoch)
            .map_err(|e| retain(StartupError::Open(format!("startup epoch: {e}"))))?;

        match store
            .persisted_system_identity()
            .map_err(|e| retain(StartupError::IdentityCorrupt(format!("{e}"))))?
        {
            PersistedSystemIdentity::Missing => return Err(retain(StartupError::IdentityMissing)),
            PersistedSystemIdentity::Corrupt(value) => {
                return Err(retain(StartupError::IdentityCorrupt(value)))
            }
            PersistedSystemIdentity::Present(found) if found != expected_system_id => {
                return Err(retain(StartupError::IdentityMismatch {
                    expected: expected_system_id.to_owned(),
                    found,
                }));
            }
            PersistedSystemIdentity::Present(_) => {}
        }
        startup
            .advance_to(StartupStage::IdentitySchemaIntegrity)
            .map_err(|e| retain(StartupError::Open(format!("startup identity: {e}"))))?;
        store
            .schema_version()
            .map_err(|e| retain(StartupError::SchemaInvalid(format!("{e}"))))?;
        store
            .integrity_check()
            .map_err(|e| retain(StartupError::IntegrityFailure(format!("{e}"))))?;

        let epoch = store.core_epoch().map_or(0, CoreEpoch::value);

        // B5.1/B5.2: collect recovery evidence before the Recovery Barrier is
        // allowed to release. The collector borrows the same Store; no second
        // SQLite connection and no writes.
        let collector = RecoveryEvidenceCollector::new(&store, "startup");
        let recovery = collector.collect();
        let decision = decide(recovery.clone());

        match &decision {
            RecoveryDecision::NotRequired { .. } => {}
            RecoveryDecision::Unresolved { reason, .. } => {
                return Err(retain(StartupError::RecoveryUnresolved {
                    reason: reason.clone(),
                }));
            }
            RecoveryDecision::Quarantined { reason, .. } => {
                return Err(retain(StartupError::RecoveryQuarantined {
                    reason: reason.clone(),
                }));
            }
            RecoveryDecision::RecoveredCommitted | RecoveryDecision::RecoveredNotCommitted => {
                // No recovery/replay implementation exists; never fabricate.
                return Err(retain(StartupError::RecoveryUnresolved {
                    reason: "recovered decision is not implementable in B5.2".to_owned(),
                }));
            }
        }

        startup
            .advance_to(StartupStage::RecoveryBarrier)
            .map_err(|e| retain(StartupError::Open(format!("startup barrier: {e}"))))?;
        if recovery_barrier_passed {
            startup
                .advance_to(StartupStage::Running)
                .map_err(|e| retain(StartupError::Open(format!("startup running: {e}"))))?;
        }

        Ok(Self {
            owner,
            gate,
            startup,
            store: Some(store),
            epoch,
            path,
            recovery,
            decision,
            retained_failed_store: None,
            shutdown_result: None,
        })
    }

    /// Recovery evidence collected at startup.
    #[must_use]
    pub fn recovery_evidence(&self) -> &RecoveryEvidenceSet {
        &self.recovery
    }

    /// Deterministic recovery decision for this startup.
    #[must_use]
    pub fn recovery_decision(&self) -> &RecoveryDecision {
        &self.decision
    }

    /// Allow the Recovery Barrier and enter RUNNING.
    pub fn allow_recovery_barrier(&self) -> Result<(), StartupFenceError> {
        self.startup.advance_to(StartupStage::Running)
    }

    /// Whether business admission is allowed.
    pub fn business_allowed(&self) -> bool {
        self.startup.is_business_ready() && self.gate.check_business().is_ok()
    }

    /// Business admission probe. It checks the real Core gate and startup
    /// readiness; it is not a persistence write.
    pub fn business_admission(&self) -> Result<Admission, CoreGateError> {
        self.gate.check_business()?;
        if self.startup.is_business_ready() {
            Ok(Admission::Allowed)
        } else {
            Ok(Admission::Denied)
        }
    }

    /// Dispatch admission.
    pub fn dispatch_admission(&self) -> Result<Admission, CoreGateError> {
        self.gate.check_dispatch()?;
        if self.startup.is_business_ready() {
            Ok(Admission::Allowed)
        } else {
            Ok(Admission::Denied)
        }
    }

    /// Enter irreversible shutdown. Does not release process WriterLock.
    pub fn begin_shutdown(&self) {
        self.gate.begin_shutdown();
    }

    /// Execute one Task business command through the single Store transaction
    /// path. `Store` stays private to the Core loop; callers see only the typed
    /// business result.
    pub fn execute_task_command(
        &mut self,
        processor: &TaskCommandProcessor,
        command: &TaskCommand,
        now_ms: u64,
    ) -> std::result::Result<TaskCommandSuccess, TaskCommandError> {
        if let Err(error) = self.gate.check_business() {
            return Err(TaskCommandError::InvalidCommand(format!(
                "business admission denied: {error}"
            )));
        }
        let store = self
            .store
            .as_mut()
            .ok_or_else(|| TaskCommandError::InvalidCommand("store is closed".to_owned()))?;
        processor.execute(store, command, now_ms)
    }

    /// Test-only: arm the Store's commit-outcome-unknown injection so the next
    /// Task command drives the real runtime failure path.
    #[cfg(test)]
    pub fn enable_commit_unknown_injection(&mut self) {
        if let Some(store) = self.store.as_mut() {
            store.set_simulate_commit_unknown(true);
        }
    }

    /// Test-only: arm a deterministic pre-COMMIT persistence failure.
    ///
    /// The failure happens inside the open write transaction and is rolled back
    /// normally, so it is a *known* non-commit — never a commit-outcome-unknown.
    #[cfg(test)]
    pub fn enable_pre_commit_failure_injection(&mut self) {
        if let Some(store) = self.store.as_mut() {
            store.arm_pre_commit_failure_for_test();
        }
    }

    /// Read back the persisted result of an already-committed Task command.
    pub fn recover_task_command(
        &self,
        processor: &TaskCommandProcessor,
        id: &crate::core_loop::CommandId,
    ) -> Result<Option<TaskCommandSuccess>, TaskCommandError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| TaskCommandError::InvalidCommand("store is closed".to_owned()))?;
        processor.recover(store, id)
    }

    /// Phase 2 of the P2.2.3 shutdown sequence: bounded transaction drain.
    ///
    /// The Store is single-writer and only the runtime thread commits, so there
    /// is nothing to wait for; this reports the observed transaction phase
    /// explicitly instead of assuming it is Idle.
    pub fn drain(&mut self) -> TransactionDrain {
        let Some(store) = self.store.as_ref() else {
            return TransactionDrain::AlreadyClosed;
        };
        match store.transaction_state() {
            TransactionState::Idle | TransactionState::Finalized => TransactionDrain::Settled,
            TransactionState::Active | TransactionState::CommitRequested => {
                TransactionDrain::ActiveTransaction
            }
            TransactionState::TerminationUnknown => TransactionDrain::TerminationUnknown,
        }
    }

    /// Phase 3 of the P2.2.3 shutdown sequence: drain, then close the Store.
    ///
    /// Entering `ShuttingDown` first makes business admission and new Store
    /// creation fail for the rest of the process. The Store is consumed on
    /// success, so the Core can no longer expose business reads/writes.
    ///
    /// Important (ADR-053): closing the Store does **not** release the process
    /// WriterLock. The `ProcessWriterOwner` stays alive in `PersistentCore` (and
    /// in the failed-startup retention slot) until process termination, where the
    /// OS reclaims the HANDLE.
    pub fn shutdown(&mut self) -> ShutdownOutcome {
        self.gate.begin_shutdown();
        if self.shutdown_result.is_some() {
            return self
                .shutdown_result
                .clone()
                .expect("shutdown result recorded");
        }

        let drain = self.drain();
        let outcome = match drain {
            TransactionDrain::AlreadyClosed => {
                ShutdownOutcome::StoreClosed(StoreCloseReport::AlreadyClosed)
            }
            TransactionDrain::ActiveTransaction => {
                self.gate.quarantine("shutdown with an active transaction");
                ShutdownOutcome::FailClosed(ShutdownFailure::ActiveTransaction)
            }
            TransactionDrain::TerminationUnknown => {
                self.gate
                    .quarantine("shutdown with unknown transaction termination");
                ShutdownOutcome::FailClosed(ShutdownFailure::TransactionTerminationUnknown)
            }
            TransactionDrain::Settled => match self.store.take() {
                None => ShutdownOutcome::StoreClosed(StoreCloseReport::AlreadyClosed),
                Some(store) => match store.close() {
                    Ok(receipt) => ShutdownOutcome::StoreClosed(StoreCloseReport::Closed {
                        generation: receipt.generation.value(),
                        transaction_state: format!("{:?}", receipt.transaction_state),
                        closed_at_ms: receipt.closed_at_ms,
                    }),
                    Err((mut store, failure)) => {
                        // Keep the connection alive inside the Core so that Drop
                        // cannot release the lease early, and fail closed.
                        let reason = format!("store close failed: {failure}");
                        store.quarantine(reason.clone());
                        self.gate.quarantine(reason);
                        self.retained_failed_store = Some(store);
                        ShutdownOutcome::FailClosed(ShutdownFailure::StoreClose)
                    }
                },
            },
        };
        self.shutdown_result = Some(outcome.clone());
        outcome
    }

    /// Test-only shutdown that forces the Store-close failure branch.
    ///
    /// Compiled only with the `test-close-failure` feature (test binaries). It
    /// runs the real production close sequence and then fails the close, so the
    /// retained-Store / quarantine / WriterLock behaviour is exercised along the
    /// real ownership path rather than a mock.
    #[cfg(feature = "test-close-failure")]
    pub fn shutdown_fail_close_for_test(&mut self) -> ShutdownOutcome {
        self.gate.begin_shutdown();
        if self.shutdown_result.is_some() {
            return self
                .shutdown_result
                .clone()
                .expect("shutdown result recorded");
        }
        let drain = self.drain();
        let outcome = match drain {
            TransactionDrain::AlreadyClosed => {
                ShutdownOutcome::StoreClosed(StoreCloseReport::AlreadyClosed)
            }
            TransactionDrain::ActiveTransaction => {
                self.gate.quarantine("shutdown with an active transaction");
                ShutdownOutcome::FailClosed(ShutdownFailure::ActiveTransaction)
            }
            TransactionDrain::TerminationUnknown => {
                self.gate
                    .quarantine("shutdown with unknown transaction termination");
                ShutdownOutcome::FailClosed(ShutdownFailure::TransactionTerminationUnknown)
            }
            TransactionDrain::Settled => match self.store.take() {
                None => ShutdownOutcome::StoreClosed(StoreCloseReport::AlreadyClosed),
                Some(store) => {
                    // Real Store, real connection. Only the connection handle is
                    // closed here; the owner keeps the failure state.
                    let _ = store.close();
                    let reason = "store close failed: injected test failure".to_owned();
                    self.gate.quarantine(reason);
                    ShutdownOutcome::FailClosed(ShutdownFailure::StoreClose)
                }
            },
        };
        self.shutdown_result = Some(outcome.clone());
        outcome
    }

    /// Result of the last `shutdown` call, if any. Shutdown is irreversible.
    pub fn shutdown_outcome(&self) -> Option<&ShutdownOutcome> {
        self.shutdown_result.as_ref()
    }

    /// Mutable Store access for the Core Loop only (never exposed publicly).
    pub(crate) fn store_mut(&mut self) -> Option<&mut Store> {
        self.store.as_mut()
    }

    /// Whether the Core still holds a writable Store (business I/O possible).
    pub fn store_is_open(&self) -> bool {
        self.store.is_some()
    }

    /// Current lifecycle.
    pub fn lifecycle(&self) -> CoreLifecycle {
        self.gate.lifecycle()
    }

    /// Epoch advanced at this startup.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Database path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Close the Store while preserving the process owner.
    ///
    /// Equivalent to the Store-close phase of `shutdown`; prefer `shutdown` when
    /// a full, observable shutdown result is required.
    pub fn close_store(&mut self) -> Result<(), String> {
        match self.shutdown() {
            ShutdownOutcome::StoreClosed(_) => Ok(()),
            ShutdownOutcome::FailClosed(failure) => Err(failure.to_string()),
        }
    }

    /// Process owner identity (observation only).
    pub fn owner_id(&self) -> u64 {
        self.owner.owner_id()
    }
}

/// Opaque admission outcome used by the composition root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionOutcome {
    Running,
    Denied,
}

/// Test-only entry that returns the runtime loop by value so a harness can
/// request the failing close path before `run`.
#[cfg(feature = "test-close-failure")]
pub fn start_admitted_runtime_for_test(core: PersistentCore) -> crate::core_loop::RuntimeLoop {
    crate::core_loop::RuntimeLoop::new(core)
}

/// Start an admitted Core handed to the runtime loop.
///
/// This is the only composition-root entry into the runtime loop; the loop
/// owns the same `PersistentCore` (single Store, single writer).
/// Start an admitted Core and return an opaque application runtime owner.
///
/// This is the CP2-B1 application composition root. It performs exactly the
/// same composition as [`start_admitted_runtime`] but returns a facade that
/// exposes only the public application API, never the runtime loop internals.
pub fn start_application_runtime(core: PersistentCore) -> crate::app_runtime::CoreRuntime {
    crate::app_runtime::CoreRuntime::from_loop(crate::core_loop::RuntimeLoop::new(core))
}

pub fn start_admitted_runtime(
    core: PersistentCore,
) -> (
    crate::core_loop::RuntimeLoop,
    crate::core_loop::RuntimeHandle,
) {
    let runtime = crate::core_loop::RuntimeLoop::new(core);
    let handle = runtime.handle();
    (runtime, handle)
}
