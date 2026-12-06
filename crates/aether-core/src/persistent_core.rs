//! B4c production persistence composition for the Core process.
//!
//! This is the only public Core entry that composes process WriterLock
//! ownership, Core gate, startup admission, SQLite open, identity and epoch.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aether_platform_api::PlatformProvider;

use crate::core_gate::{CoreGateError, CoreLifecycle, CoreQuarantineGate};
use crate::core_loop::recovery_coordinator;
use crate::core_loop::persistence::{
    LocalIdentityError, LocalIdentityState, LocalUserCredential, LocalUserProfile,
};
use crate::core_loop::recovery_diagnostics::{
    RecoveryDiagnostics, RecoveryDiagnosticsCollector,
};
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

/// Build the refusal error, attaching diagnostics when they are available.
///
/// This is the **only** place that chooses between
/// [`StartupError::RecoveryUnresolved`] and
/// [`StartupError::RecoveryUnresolvedWithDiagnostics`]. Both variants mean
/// exactly the same thing and render identical `Display` text, so a `None`
/// fallback is semantically indistinguishable to callers.
fn unresolved_error(
    reason: String,
    diagnostics: Option<RecoveryDiagnostics>,
) -> StartupError {
    match diagnostics {
        Some(diagnostics) => StartupError::RecoveryUnresolvedWithDiagnostics {
            reason,
            diagnostics: Box::new(diagnostics),
        },
        None => StartupError::RecoveryUnresolved { reason },
    }
}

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

/// P1-1B-R: wall clock for startup recovery convergence.
fn startup_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

fn map_store_open_error(error: PersistenceError) -> StartupError {
    match error {
        PersistenceError::UnsupportedSchemaVersion { .. } => {
            StartupError::SchemaInvalid(error.to_string())
        }
        PersistenceError::SchemaMismatch(value) => StartupError::SchemaInvalid(value),
        PersistenceError::IntegrityCheckFailed(value) => StartupError::IntegrityFailure(value),
        // AETHER-DB-BACKUP-ERROR-UX-1: a refused pre-migration backup is not a
        // generic admission failure. It is a deliberate stop that has to reach
        // the person in front of the screen, so it gets its own variant.
        PersistenceError::BackupFailed(value) => StartupError::BackupFailed(value),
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
    /// The pre-migration backup could not be taken or verified, so no schema
    /// change was attempted. AETHER-DB-BACKUP-ERROR-UX-1.
    ///
    /// Split out of [`StartupError::Open`] so the desktop shell can tell the
    /// person that the *upgrade* was refused for their protection, rather than
    /// showing the generic admission failure. The payload is the Core's own
    /// diagnostic text (already redacted of paths the user does not need and
    /// never containing credentials); it is what the shell classifies.
    BackupFailed(String),
    Open(String),
    /// Recovery evidence is not admissible; the Core must not enter Running.
    RecoveryUnresolved {
        reason: String,
    },
    /// Identical meaning to [`StartupError::RecoveryUnresolved`], carrying
    /// additionally a structured, **non-authoritative** description of the
    /// blocking rows for operator diagnostics.
    ///
    /// Invariants:
    /// - `Display` output is byte-identical to `RecoveryUnresolved { reason }`.
    /// - The diagnostic payload never participates in admission; it is produced
    ///   only *after* the refusal has already been decided.
    /// - It never contains payloads, tokens or filesystem paths.
    RecoveryUnresolvedWithDiagnostics {
        reason: String,
        diagnostics: Box<crate::core_loop::recovery_diagnostics::RecoveryDiagnostics>,
    },
    /// Recovery evidence is contradictory; the Core must stay quarantined.
    RecoveryQuarantined {
        reason: String,
    },
    /// P1-1B-R: startup recovery convergence failed.
    ///
    /// Fail-closed: the Core must not be admitted. Leaving stranded Outbox rows
    /// behind would either block the Barrier forever, or admit a database whose
    /// delivery obligations are still in flight.
    RecoveryCoordinatorFailed(String),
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
            // AETHER-DB-BACKUP-ERROR-UX-1A: keep the `open failure:` prefix the
            // text had before `BackupFailed` existed as its own variant. The
            // variant is new, but the message a `startup_failed ... error=` line
            // carries must not change under a reader that already parses it, so
            // the rendered text stays exactly `open failure: backup failed: ...`.
            // The structured `backup_diagnostics=` line is what the shell keys
            // on; this string is for humans and for anything older.
            Self::BackupFailed(value) => write!(formatter, "open failure: backup failed: {value}"),
            Self::Open(value) => write!(formatter, "open failure: {value}"),
            Self::RecoveryUnresolved { reason } => {
                write!(formatter, "recovery unresolved: {reason}")
            }
            // Deliberately identical text: diagnostics must not change what an
            // operator or an existing log parser sees in the error line.
            Self::RecoveryUnresolvedWithDiagnostics { reason, .. } => {
                write!(formatter, "recovery unresolved: {reason}")
            }
            Self::RecoveryQuarantined { reason } => {
                write!(formatter, "recovery quarantined: {reason}")
            }
            Self::RecoveryCoordinatorFailed(reason) => {
                write!(formatter, "recovery coordinator failed: {reason}")
            }
        }
    }


}

/// P1-2A: read-side failures for the AgentRun API.
///
/// Deliberately separate from [`StartupError`]: a read that fails on a running
/// Core is an operational error, not a startup rejection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRunApiError {
    /// The Core is shut down or has no usable Store.
    Unavailable(String),
    /// Persistence or decoding failed.
    Persistence(String),
}

impl std::fmt::Display for AgentRunApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(formatter, "agent run api unavailable: {reason}"),
            Self::Persistence(reason) => write!(formatter, "agent run persistence failure: {reason}"),
        }
    }
}

impl std::error::Error for AgentRunApiError {}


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
        let mut store = Store::open_with_owner(&path, 50, &owner, &gate)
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

        // P1-1B-R: converge stranded Outbox rows BEFORE the Barrier looks at
        // them.
        //
        // Placement is deliberate. Process ownership, identity, schema and
        // integrity checks have all passed above, so this can neither bypass
        // them nor race another writer. The Barrier then judges a genuinely
        // terminal database instead of refusing to start because of residue no
        // production code could ever clear.
        //
        // Failure is fail-closed: if convergence cannot be completed the Core
        // must not be admitted.
        let recovery_now_ms = startup_now_ms();
        let recovery_report =
            recovery_coordinator::reconcile(&mut store, recovery_now_ms).map_err(|error| {
                retain(StartupError::RecoveryCoordinatorFailed(format!("{error}")))
            })?;
        if !recovery_report.reconciled.is_empty() || recovery_report.deferred > 0 {
            eprintln!(
                "[core] recovery_converged={} recovery_deferred={}",
                recovery_report.reconciled.len(),
                recovery_report.deferred
            );
        }

        // B5.1/B5.2: collect recovery evidence before the Recovery Barrier is
        // allowed to release. The collector borrows the same Store; no second
        // SQLite connection and no writes.
        let collector = RecoveryEvidenceCollector::new(&store, "startup");
        let recovery = collector.collect();
        let decision = decide(recovery.clone());

        match &decision {
            RecoveryDecision::NotRequired { .. } => {}
            RecoveryDecision::Unresolved { reason, .. } => {
                // P0-4C-B2-C0-A1: best-effort diagnostics, attached AFTER the
                // refusal is decided. `collect` returns `Option`, so a failed
                // diagnostic read degrades to the classic error and can never
                // influence admission.
                let diagnostics = RecoveryDiagnosticsCollector::new(&store)
                    .collect(decision.label(), reason);
                return Err(retain(unresolved_error(reason.clone(), diagnostics)));
            }
            RecoveryDecision::Quarantined { reason, .. } => {
                return Err(retain(StartupError::RecoveryQuarantined {
                    reason: reason.clone(),
                }));
            }
            RecoveryDecision::RecoveredCommitted | RecoveryDecision::RecoveredNotCommitted => {
                // No recovery/replay implementation exists; never fabricate.
                let diagnostics = RecoveryDiagnosticsCollector::new(&store)
                    .collect(decision.label(), "recovered decision is not implementable in B5.2");
                return Err(retain(unresolved_error(
                    "recovered decision is not implementable in B5.2".to_owned(),
                    diagnostics,
                )));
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


    /// P1-2B test helper: mutable access to the loop's own Store.
    #[cfg(test)]
    pub(crate) fn store_mut_for_test(&mut self) -> &mut crate::core_loop::Store {
        self.store.as_mut().expect("store is open")
    }
    /// P1-2B test helper: read-only access to the loop's own Store.
    #[cfg(test)]
    pub(crate) fn store_for_test(&self) -> &crate::core_loop::Store {
        self.store.as_ref().expect("store is open")
    }
    /// P1-2A: read one AgentRun.
    ///
    /// This is the only read path an external caller has. There is deliberately
    /// no "write an AgentRun row" method here: mutations go through
    /// [`execute_agent_run_command`](Self::execute_agent_run_command) so the
    /// lifecycle rules, the revision fence and the journal event can never be
    /// applied separately.
    pub fn agent_run(
        &self,
        agent_run_id: &str,
    ) -> std::result::Result<Option<aether_agent::AgentRun>, AgentRunApiError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| AgentRunApiError::Unavailable("store is closed".to_owned()))?;
        store.agent_run(agent_run_id).map_err(AgentRunApiError::from)
    }

    /// P1-2E-B2-2: read the recovery marker of one AgentRun.
    ///
    /// Mirrors [`agent_run`](Self::agent_run): a read-only projection of the
    /// recovery columns, which the domain `AgentRun` type deliberately does not
    /// carry.
    pub fn agent_run_recovery_state(
        &self,
        agent_run_id: &str,
    ) -> std::result::Result<Option<String>, AgentRunApiError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| AgentRunApiError::Unavailable("store is closed".to_owned()))?;
        store
            .agent_run_recovery_state(agent_run_id)
            .map_err(AgentRunApiError::from)
    }

    /// P1-2B: read the AgentRuns in one status, oldest first.
    ///
    /// This is what the scheduler uses to find the next eligible `ready` run; it
    /// is exposed so a Host can show the same queue without a second query path.
    pub fn agent_runs_by_status(
        &self,
        status: aether_agent::AgentRunStatus,
    ) -> std::result::Result<Vec<aether_agent::AgentRun>, AgentRunApiError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| AgentRunApiError::Unavailable("store is closed".to_owned()))?;
        store
            .agent_runs_by_status(status.as_str())
            .map_err(AgentRunApiError::from)
    }

    /// P1-2B: the active AgentRun for one Task, if any.
    pub fn active_agent_run_for_task(
        &self,
        task_id: &str,
    ) -> std::result::Result<Option<aether_agent::AgentRun>, AgentRunApiError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| AgentRunApiError::Unavailable("store is closed".to_owned()))?;
        let Some(active_id) = store
            .active_agent_run_id_for_task(task_id)
            .map_err(AgentRunApiError::from)?
        else {
            return Ok(None);
        };
        store.agent_run(&active_id).map_err(AgentRunApiError::from)
    }

    /// P1-2A: every AgentRun belonging to one Task, oldest first.
    pub fn agent_runs_for_task(
        &self,
        task_id: &str,
    ) -> std::result::Result<Vec<aether_agent::AgentRun>, AgentRunApiError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| AgentRunApiError::Unavailable("store is closed".to_owned()))?;
        store
            .agent_runs_for_task(task_id)
            .map_err(AgentRunApiError::from)
    }

    /// P1-2A: apply one AgentRun command.
    ///
    /// Fails closed on a revision conflict, an illegal transition, a missing
    /// Task or a second active run. The AgentRun can never move the Task's own
    /// status: this method does not touch `task_state`.
    pub fn execute_agent_run_command(
        &mut self,
        processor: &crate::core_loop::agent_run::AgentRunProcessor,
        command: &crate::core_loop::agent_run::AgentRunCommand,
    ) -> std::result::Result<
        crate::core_loop::agent_run::AgentRunCommandSuccess,
        crate::core_loop::agent_run::AgentRunCommandError,
    > {
        if let Err(error) = self.gate.check_business() {
            return Err(crate::core_loop::agent_run::AgentRunCommandError::Persistence(
                format!("business admission denied: {error}"),
            ));
        }
        let store = self.store.as_mut().ok_or_else(|| {
            crate::core_loop::agent_run::AgentRunCommandError::Persistence(
                "store is closed".to_owned(),
            )
        })?;
        processor.execute(store, command)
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

    /* --------------------------------------------------------------------- */
    /*  AETHER-LOCAL-IDENTITY: public identity surface                       */
    /* --------------------------------------------------------------------- */
    //
    // The identity tables are the one part of the Store the Host is meant to
    // reach: the HTTP layer authenticates the local user, and it cannot do that
    // through the Core Loop. These methods are the whole of that surface --
    // deliberately a named list, not a `&mut Store`, so the Host cannot start
    // writing tasks with it by accident.
    //
    // Every one of them fails closed when the store is closed: a Host that lost
    // its store cannot report "nobody is set up", it must report unusable.

    /// The local identity state, for the login page's first decision.
    pub fn local_identity_state(&self) -> crate::core_loop::persistence::Result<LocalIdentityState> {
        match self.store.as_ref() {
            Some(store) => store.local_identity_state(),
            None => Err(PersistenceError::IdentityUnbound(
                "the store is closed".to_owned(),
            )),
        }
    }

    /// Create the local user. Refuses when one already exists.
    pub fn initialize_local_identity(
        &mut self,
        display_name: &str,
        avatar_tone: &str,
        password_hash: &str,
        now_ms: i64,
    ) -> crate::core_loop::persistence::Result<std::result::Result<(), LocalIdentityError>> {
        match self.store.as_mut() {
            Some(store) => store.initialize_local_identity(
                display_name,
                avatar_tone,
                password_hash,
                now_ms,
            ),
            None => Err(PersistenceError::IdentityUnbound(
                "the store is closed".to_owned(),
            )),
        }
    }

    /// The credential row, for verifying a presented password.
    pub fn local_user_credential_value(&self) -> crate::core_loop::persistence::Result<Option<LocalUserCredential>> {
        match self.store.as_ref() {
            Some(store) => store.local_user_credential(),
            None => Err(PersistenceError::IdentityUnbound(
                "the store is closed".to_owned(),
            )),
        }
    }

    /// The editable profile row.
    pub fn local_user_profile(&self) -> crate::core_loop::persistence::Result<Option<LocalUserProfile>> {
        match self.store.as_ref() {
            Some(store) => store.local_user_profile(),
            None => Err(PersistenceError::IdentityUnbound(
                "the store is closed".to_owned(),
            )),
        }
    }

    /// Replace the password hash and bump the credential generation.
    pub fn replace_local_password(
        &mut self,
        password_hash: &str,
        now_ms: i64,
    ) -> crate::core_loop::persistence::Result<std::result::Result<i64, LocalIdentityError>> {
        match self.store.as_mut() {
            Some(store) => store.replace_local_password(password_hash, now_ms),
            None => Err(PersistenceError::IdentityUnbound(
                "the store is closed".to_owned(),
            )),
        }
    }

    /// Edit the profile without touching the credential.
    pub fn update_local_profile(
        &mut self,
        display_name: &str,
        avatar_tone: &str,
        now_ms: i64,
    ) -> crate::core_loop::persistence::Result<std::result::Result<LocalUserProfile, LocalIdentityError>> {
        match self.store.as_mut() {
            Some(store) => store.update_local_profile(display_name, avatar_tone, now_ms),
            None => Err(PersistenceError::IdentityUnbound(
                "the store is closed".to_owned(),
            )),
        }
    }

    /// Increment the failed-login counter.
    pub fn record_failed_login(&mut self, now_ms: i64) -> crate::core_loop::persistence::Result<i64> {
        match self.store.as_mut() {
            Some(store) => store.record_failed_login(now_ms),
            None => Err(PersistenceError::IdentityUnbound(
                "the store is closed".to_owned(),
            )),
        }
    }

    /// Reset the failed-login counter.
    pub fn clear_failed_logins(&mut self) -> crate::core_loop::persistence::Result<()> {
        match self.store.as_mut() {
            Some(store) => store.clear_failed_logins(),
            None => Err(PersistenceError::IdentityUnbound(
                "the store is closed".to_owned(),
            )),
        }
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

    /// P1-1F-R3: the owner handle the execution worker thread must hold.
    ///
    /// Returns a strong reference to the **same** owner this Core already
    /// acquired - it does not take a new lock. The Runtime Loop turns this into
    /// a worker-held lifetime guard, so the OS writer lock cannot be released
    /// while an executor is still working, even after this `PersistentCore` and
    /// its owning `RuntimeLoop` are gone.
    ///
    /// Crate-internal only. It exposes no `Store`, no `Connection` and no write
    /// API: the returned value is a plain `Arc` over the writer-lock owner.
    pub(crate) fn execution_worker_lifetime_owner(&self) -> Arc<ProcessWriterOwner> {
        Arc::clone(&self.owner)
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
///
/// # P1-1G: the production runtime executes on the single worker thread
///
/// This is the entry the Windows Desktop Host uses
/// (`aether_host::http_host::start_http_host_from_core`). Before the loop is
/// handed out it is switched to the execution worker, so a long executor call
/// (a model request, a slow tool) no longer freezes the command loop: commands,
/// the queued-Task scheduler and `Shutdown` keep flowing while it runs.
///
/// Enabling happens **before** the loop is returned, so no command can be
/// accepted in between and there is no window in which an attempt could be
/// executed by both the worker and the inline synchronous path. The two are
/// mutually exclusive by construction: `RuntimeLoop::dispatch_execution` routes
/// to the worker whenever one is installed and never falls through to
/// `dispatch_pending`.
///
/// Fail-closed: the production runtime must never silently fall back to inline
/// synchronous execution, because removing that behaviour is the entire point of
/// this call. `enable_execution_worker` reports nothing, so the observed state is
/// verified with [`RuntimeLoop::execution_worker_enabled`]; a freshly built loop
/// always has an executor and no worker, so enabling cannot legitimately fail.
/// If it somehow does, that is a broken invariant and the composition root
/// refuses to hand out a runtime that would block the loop.
pub fn start_application_runtime(core: PersistentCore) -> crate::app_runtime::CoreRuntime {
    let mut runtime = crate::core_loop::RuntimeLoop::new(core);
    // P1-2E-B2-3: reconcile unsettled AgentRuns BEFORE the worker exists.
    //
    // The scheduler refuses to dispatch while `worker` is `None` (see
    // `RuntimeLoop::dispatch_agent_run`), so no AgentRun can enter execution
    // until this pass has decided about every run the previous process left
    // behind. Recovery is fail-closed: if it cannot run, this function panics
    // rather than starting a host that would silently skip reconciliation.
    run_startup_agent_run_recovery(&mut runtime);
    runtime.enable_execution_worker();
    assert!(
        runtime.execution_worker_enabled(),
        "P1-1G: the production runtime must not run without the execution worker; \
         refusing to hand out a loop that would block on inline execution"
    );
    crate::app_runtime::CoreRuntime::from_loop(runtime)
}

/// P1-5C: the same startup sequence, with an artifact store installed on the loop.
///
/// `Deliver` is applied by the runtime loop (it is the only writer), so the loop
/// itself needs the store -- not just the application API. Without this the
/// command would report that delivery is unavailable, which is exactly what a
/// Host that only configured the API would do.
///
/// The store is handed in rather than built here because `aether-core` is a
/// `core` role crate: it may name and verify a payload but must not open a file.
/// The composition root supplies the implementation.
///
/// Everything after the injection is identical to
/// [`start_application_runtime`], in the same order:
///  1. build the loop and install the store;
///  2. reconcile unsettled AgentRuns before the worker exists;
///  3. enable the single execution worker;
///  4. verify it is enabled, failing closed if not.
pub fn start_application_runtime_with_artifact_store(
    core: PersistentCore,
    artifact_store: std::sync::Arc<dyn crate::core_loop::artifact_store::ArtifactStore>,
) -> crate::app_runtime::CoreRuntime {
    let mut runtime = crate::core_loop::RuntimeLoop::new(core).with_artifact_store(artifact_store);
    run_startup_agent_run_recovery(&mut runtime);
    runtime.enable_execution_worker();
    assert!(
        runtime.execution_worker_enabled(),
        "P1-1G: the production runtime must not run without the execution worker; \
         refusing to hand out a loop that would block on inline execution"
    );
    crate::app_runtime::CoreRuntime::from_loop(runtime)
}

/// P1-2E-B2-3: run one AgentRun startup recovery pass, failing closed.
///
/// A per-run failure is already contained by the coordinator (it reports and
/// continues). What is fatal here is the pass being unable to run at all, or the
/// store being unavailable: starting a host in that state would leave unsettled
/// runs unreconciled while claiming a healthy startup.
fn run_startup_agent_run_recovery(runtime: &mut crate::core_loop::RuntimeLoop) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        });
    let Some(store) = runtime.core_mut().store_mut() else {
        panic!("P1-2E-B2-3: AgentRun recovery cannot run with a closed store");
    };
    let report =
        crate::core_loop::agent_run_recovery::recover_unsettled_agent_runs(store, now_ms)
            .unwrap_or_else(|error| {
                panic!("P1-2E-B2-3: AgentRun startup recovery failed: {error}");
            });
    if !report.failures.is_empty() {
        // Individual runs are left for the next startup; the pass itself
        // completed, so startup continues and the failures are surfaced.
        for (agent_run_id, reason) in &report.failures {
            eprintln!("agent_run_recovery_failed agent_run_id={agent_run_id} reason={reason}");
        }
    }
    if report.scanned > 0 {
        eprintln!(
            "agent_run_recovery scanned={} parked={} reverified={} audits={} settled={} failed={}",
            report.scanned,
            report.parked,
            report.reverified,
            report.audits_written,
            report.already_settled,
            report.failures.len()
        );
    }
    // BATCH-3 (R3): a run that already reached a terminal status still may not
    // have settled its Task -- the process can die between the run's terminal
    // commit and the Task write. `recover_unsettled_agent_runs` deliberately only
    // scans `running`/`verifying`/`paused`, so those pairs are invisible to it.
    //
    // This pass closes that gap. It only settles Tasks whose run is *terminal*,
    // so it can never turn an uncertain execution into a success, and the settle
    // itself is idempotent.
    reconcile_orphan_settles(runtime, now_ms);
    // BATCH-3.1 (H2): the complementary window -- a Task that reached `cancelled`
    // before its runs were told. Ordered after the settle pass so a run whose
    // terminal status was already persisted is settled (never re-cancelled).
    reconcile_cancelled_tasks(runtime, now_ms);
    // BATCH-4.1 (H1): the last gap -- a run that finished but whose answer never
    // reached the chat. Ordered last so the terminal runs it reads are the ones
    // the passes above already settled, and so a run cancelled by the pass above
    // is delivered as a cancellation rather than as a stale success.
    reconcile_undelivered_for_runtime(runtime, now_ms);
}

/// BATCH-4.1 (H1): the delivery-recovery pass, against the runtime's own store.
fn reconcile_undelivered_for_runtime(
    runtime: &mut crate::core_loop::RuntimeLoop,
    now_ms: u64,
) {
    let Some(artifact_store) = runtime.artifact_store_handle() else {
        return;
    };
    let Some(store) = runtime.core_mut().store_mut() else {
        return;
    };
    reconcile_undelivered_results(store, artifact_store.as_ref(), now_ms);
}

/// BATCH-3 (R3): settle Tasks whose AgentRun is already terminal but whose Task
/// never left a non-terminal status.
///
/// Reads every terminal run, then for each Task that is still
/// `queued`/`running`/`review` settles it from that run's recorded outcome.
/// Three properties make this safe to run on every startup:
///
/// * a Task that is already terminal is skipped, so a repeated pass is a no-op;
/// * the provenance comes from the run's own stored result, so a restart cannot
///   manufacture a model claim that the run did not make;
/// * nothing here re-executes anything -- the run is terminal, so the Provider is
///   never called again.
fn reconcile_orphan_settles(runtime: &mut crate::core_loop::RuntimeLoop, now_ms: u64) {
    let Some(store) = runtime.core_mut().store_mut() else {
        return;
    };
    // Terminal runs, oldest first, with the Task status they would settle.
    let mut candidates: Vec<(String, String, String)> = Vec::new();
    for status in ["completed", "failed", "cancelled"] {
        let Ok(runs) = store.agent_runs_by_status(status) else {
            continue;
        };
        for run in runs {
            match store.task_state(&run.task_id) {
                Ok(Some(state))
                    if !matches!(
                        state.status.as_str(),
                        "completed" | "failed" | "cancelled"
                    ) =>
                {
                    candidates.push((
                        run.agent_run_id.clone(),
                        run.task_id.clone(),
                        run.status.as_str().to_owned(),
                    ));
                }
                _ => {}
            }
        }
    }
    if candidates.is_empty() {
        return;
    }
    let reconciled = candidates.len();
    // BATCH-3.1 (H3): the provenance comes from the run's own stored result.
    //
    // Batch 3 passed `None` here, which meant a real model run settled after a
    // restart was recorded on its Task as `simulated` -- the Task then disagreed
    // with `agent_results` about whether a model answered. That was conservative
    // but wrong: the evidence had been persisted all along.
    //
    // The reconstruction is still evidence-based, not configuration-based: it
    // reads `agent_results` for *this* run, requires `result_status == complete`
    // and a recorded `model_id`, and copies the token counts verbatim. A run with
    // no such row (a failure, a cancellation, or a run that never produced a
    // result) settles with `None`, which keeps the simulated default. Nothing is
    // inferred from the configured provider, and no number is invented.
    // Collect the provenance for every candidate first: the read borrows the
    // store, the settle borrows the runtime, and the two cannot overlap.
    let work: Vec<(
        String,
        String,
        aether_domain::TaskStatus,
        Option<crate::core_loop::execution::DeliveryProvenance>,
    )> = candidates
        .into_iter()
        .map(|(agent_run_id, task_id, run_status)| {
            let target = match run_status.as_str() {
                "completed" => aether_domain::TaskStatus::Completed,
                "failed" => aether_domain::TaskStatus::Failed,
                _ => aether_domain::TaskStatus::Cancelled,
            };
            // Only a `completed` run can have model evidence; a failed or
            // cancelled one has nothing to claim and must not be dressed up as a
            // model answer.
            let delivery = if run_status == "completed" {
                store
                    .agent_result_for_run(&agent_run_id)
                    .ok()
                    .flatten()
                    .as_ref()
                    .and_then(crate::core_loop::provenance_from_stored_result)
            } else {
                None
            };
            (agent_run_id, task_id, target, delivery)
        })
        .collect();
    for (agent_run_id, task_id, target, delivery) in work {
        runtime.settle_task_from_agent_run_for(
            Some(&agent_run_id),
            &task_id,
            target,
            delivery.as_ref(),
            now_ms,
        );
    }
    eprintln!("task_settle_reconciliation reconciled={reconciled}");
}

/// BATCH-3.1 (H2): finish a cancellation that a crash interrupted.
///
/// Batch 3 writes `RequestCancellation` on every run attached to a Task the
/// moment that Task commits as `cancelled`. If the process dies between the Task
/// commit and that write, the database is left in a shape nothing else repairs:
///
/// ```text
/// task_state.status = cancelled
/// agent_runs.status = running  (or created / ready)
/// agent_runs.cancel_requested = 0
/// ```
///
/// `recover_unsettled_agent_runs` does not look at it (the run is not
/// `running`/`verifying`/`paused` in the sense it means), and
/// `reconcile_orphan_settles` does not either (the run is not terminal). So the
/// run keeps its slot and the Task looks cancelled while work continues.
///
/// This pass closes that window. It is deliberately narrow:
///
/// * it only reads Tasks that are `cancelled` and runs that are NOT terminal —
///   a finished run is never touched, so nothing is resurrected or overwritten;
/// * it only writes the cancellation *intent*, the same command Batch 3 uses, so
///   a second startup re-running this is an idempotent no-op
///   (`cancel_requested` already set -> the command is skipped);
/// * it never dispatches, never executes, never calls a provider. An in-flight
///   attempt notices the flag through the existing `observe_agent_cancellation`
///   path once the loop is running.
fn reconcile_cancelled_tasks(runtime: &mut crate::core_loop::RuntimeLoop, now_ms: u64) {
    let Some(store) = runtime.core_mut().store_mut() else {
        return;
    };
    reconcile_cancelled_tasks_on(store, now_ms);
}

/// The pass itself, over one Store.
fn reconcile_cancelled_tasks_on(store: &mut crate::core_loop::Store, now_ms: u64) {
    // Walk the live runs and ask about *their* Tasks, rather than enumerating
    // cancelled Tasks and asking about their runs. Both directions are correct,
    // but this one is complete: a Task whose page of cancelled rows happens to be
    // past the page bound would otherwise be skipped, and the run is what actually
    // needs repairing.
    let mut live_runs: Vec<(String, String, u64)> = Vec::new();
    for status in ["created", "planning", "ready", "running", "verifying", "paused"] {
        let Ok(runs) = store.agent_runs_by_status(status) else {
            continue;
        };
        for run in runs {
            if run.cancel_requested {
                continue;
            }
            live_runs.push((run.agent_run_id.clone(), run.task_id.clone(), run.revision));
        }
    }
    if live_runs.is_empty() {
        return;
    }
    // Keep only those whose Task is already cancelled.
    let cancelled_tasks: Vec<(String, String, u64)> = live_runs
        .into_iter()
        .filter(|(_, task_id, _)| {
            matches!(
                store.task_state(task_id),
                Ok(Some(ref state)) if state.status == "cancelled"
            )
        })
        .collect();
    if cancelled_tasks.is_empty() {
        return;
    }

    let mut reissued = 0usize;
    for (agent_run_id, task_id, revision) in cancelled_tasks {
        let command = crate::core_loop::agent_run::AgentRunCommand::RequestCancellation {
            agent_run_id: agent_run_id.clone(),
            expected_revision: revision,
            now_ms,
            provenance_json: agent_provenance_for_recovery(),
        };
        match crate::core_loop::agent_run::AgentRunProcessor.execute(store, &command) {
            Ok(_) => reissued += 1,
            Err(error) => {
                // A revision race means someone else already moved it; that is the
                // outcome we wanted, so it is reported and not retried.
                eprintln!(
                    "cancel_recovery_reissued_failed task_id={} agent_run_id={} error={:?}",
                    task_id, agent_run_id, error
                );
            }
        }
    }
    if reissued > 0 {
        eprintln!("cancel_recovery reissued={reissued}");
    }
}

/// Provenance for a recovery-issued cancellation.
///
/// A recovery pass is not a model, so this says so rather than borrowing the
/// attempt's provenance from somewhere else.
fn agent_provenance_for_recovery() -> String {
    r#"{"kind":"simulated","provider_id":"aether-core-recovery"}"#.to_owned()
}

/// BATCH-3.1 test seam: the cancellation-recovery pass over a bare Store.
#[cfg(test)]
pub(crate) fn reconcile_cancelled_tasks_on_for_test(
    store: &mut crate::core_loop::Store,
    now_ms: u64,
) {
    reconcile_cancelled_tasks_on(store, now_ms);
}

/// BATCH-4.1 (H1): deliver the results a crash left behind.
///
/// Batch 4 made a terminal AgentRun write its answer into the chat inside
/// `finish_agent_attempt`. That call sits *after* the run's terminal commit, so a
/// process that dies in between leaves a run that is finished and a chat that
/// never heard about it:
///
/// ```text
/// agent_runs.status   = completed | failed | cancelled
/// messages (by run)   = absent
/// ```
///
/// Nothing else repairs this: `reconcile_orphan_settles` settles the Task and
/// `reconcile_cancelled_tasks` reissues cancellations, but neither writes a
/// message. So the Task reads "completed" and the chat stays empty.
///
/// # How it decides
///
/// The question "was this delivered?" is answered by the schema, not by a flag:
/// `messages.agent_run_id` carries `messages_one_delivery_per_run`, so a run has
/// either exactly one assistant message or none. `delivered_message` reads that.
///
/// The text is rebuilt from what the run itself recorded, never invented:
///
/// * `completed` -> the row in `agent_results` (its `content`, with the same
///   truncation prefix the live path applies), or the deterministic template when
///   the run had no result row;
/// * `failed` -> the stored `failure_code`;
/// * `cancelled` -> the cancellation notice.
///
/// Nothing here re-executes anything: a terminal run's provider call is over, and
/// this pass only reads.
///
/// # What it refuses to do
///
/// A run that was never attached to a conversation has nowhere to go, and a
/// conversation deleted between the crash and this pass must not be resurrected --
/// both are skipped. `deliver_run_result` independently re-checks that the run
/// belongs to the conversation it is asked to write into, so a stale association
/// is refused rather than honoured.
fn reconcile_undelivered_results(
    store: &mut crate::core_loop::Store,
    artifact_store: &dyn crate::ArtifactStore,
    now_ms: u64,
) {
    use crate::core_loop::conversation::{DeliveryDraft, ArtifactPayload};

    let mut delivered = 0usize;
    for status in ["completed", "failed", "cancelled"] {
        let Ok(runs) = store.agent_runs_by_status(status) else {
            continue;
        };
        for run in runs {
            // Already delivered? Then there is nothing to repair.
            if matches!(store.delivered_message(&run.agent_run_id), Ok(Some(_))) {
                continue;
            }
            // A run with no chat cannot be delivered into one, and a run whose
            // conversation was deleted must not bring it back.
            let Ok(Some((Some(conversation_id), _origin))) =
                store.agent_run_conversation(&run.agent_run_id)
            else {
                continue;
            };
            // The conversation itself must still exist. `deliver_run_result`
            // refuses a missing one, but checking here keeps the skip explicit in
            // the log instead of surfacing as a delivery error per startup.
            if !matches!(store.conversation(&conversation_id), Ok(Some(_))) {
                continue;
            }

            let (mut content, artifacts): (String, Vec<ArtifactPayload>) = match status {
                "completed" => match store.agent_result_for_run(&run.agent_run_id) {
                    Ok(Some(result)) => {
                        let truncated = result.result_status == "partial";
                        let body = if truncated {
                            format!(
                                "> This answer was cut off at the model's output limit. It is not complete.\n\n{}",
                                result.content
                            )
                        } else {
                            result.content
                        };
                        (body, Vec::new())
                    }
                    // A completed run with no stored result still finished; the
                    // deterministic template is what the live path would have
                    // written in the same situation.
                    _ => (
                        crate::core_loop::deterministic_delivery::deterministic_short_article(
                            &run.task_id,
                        )
                        .content,
                        Vec::new(),
                    ),
                },
                "failed" => (
                    format!(
                        "The agent could not finish this request.\n\nReason: {}",
                        run.failure_code.as_deref().unwrap_or("unknown")
                    ),
                    Vec::new(),
                ),
                _ => (
                    "The agent stopped because the task was cancelled.".to_owned(),
                    Vec::new(),
                ),
            };
            if content.trim().is_empty() {
                content = "The agent finished without producing any text.".to_owned();
            }

            // The same deterministic message id the live path uses, so a later
            // retry of this pass (or of the live path) lands on the same row.
            let draft = DeliveryDraft {
                message_id: format!("msg-run-{}", run.agent_run_id),
                conversation_id,
                agent_run_id: run.agent_run_id.clone(),
                content,
                artifacts,
            };
            match store.deliver_run_result(artifact_store, &draft) {
                Ok(_) => delivered += 1,
                Err(error) => {
                    eprintln!(
                        "undelivered_result_reconcile_failed agent_run_id={} error={error}",
                        run.agent_run_id
                    );
                }
            }
        }
    }
    let _ = now_ms;
    if delivered > 0 {
        eprintln!("undelivered_result_reconciliation delivered={delivered}");
    }
}

/// BATCH-4.1 test seam: the delivery-recovery pass over a bare Store.
#[cfg(test)]
pub(crate) fn reconcile_undelivered_results_for_test(
    store: &mut crate::core_loop::Store,
    artifact_store: &dyn crate::ArtifactStore,
    now_ms: u64,
) {
    reconcile_undelivered_results(store, artifact_store, now_ms);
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

/// Start an admitted Core with a caller-supplied execution strategy, returning
/// the opaque application runtime owner.
///
/// # P1-1C-FIX: the single supported executor injection point
///
/// An external crate supplies an [`Executor`](crate::Executor) — an execution
/// *strategy*, not a database client — and the Core keeps every capability that
/// matters:
///
/// * `core` must already be admitted. This function only wraps an existing
///   [`PersistentCore`]; it cannot open a second Store, re-run admission, or
///   start before the Recovery Barrier released.
/// * The single-writer process owner stays with the `PersistentCore`, so the
///   single-writer guarantee (ADR-053) is unchanged.
/// * Exactly one `RuntimeLoop` is created and it owns the Core exclusively.
/// * The executor is only ever *invoked* through
///   [`Executor::execute_with_steps`](crate::Executor::execute_with_steps). Its
///   result is paired with the Outbox claim, validated against the Task
///   revision, and committed by the Runtime via
///   `Store::commit_execution_result_with_steps`. It never receives the Store, a
///   SQLite connection, an Outbox row or a Task revision, so it cannot commit
///   Task state itself.
///
/// The returned value is the same opaque [`CoreRuntime`](crate::CoreRuntime)
/// facade as [`start_application_runtime`], exposing only
/// `api()` / `request_shutdown()` / `run()`.
pub fn start_application_runtime_with_executor(
    core: PersistentCore,
    executor: Box<dyn crate::Executor>,
) -> crate::app_runtime::CoreRuntime {
    crate::app_runtime::CoreRuntime::from_loop(crate::core_loop::RuntimeLoop::with_executor(
        core, executor,
    ))
}

/// Start a runtime with both an agent strategy and a delivery store.
///
/// The two injections that make a file-producing agent usable are separate
/// concerns -- which strategy runs an attempt, and where a produced file is
/// stored -- and each has its own entry point. A caller that needs both had no
/// way to combine them: the executor entry point installs no store, and the store
/// entry point keeps the built-in strategy.
///
/// Ordering matches the production entry point exactly: reconcile unsettled runs
/// before the worker exists, install the strategy, install the store, then enable
/// the worker and verify it. Installing the store before the worker starts
/// guarantees the worker never observes a delivery with nowhere to put it.
///
/// Used by the `agent-executor-injection` startup path so an injected strategy
/// that produces files can actually deliver them; the production path keeps its
/// own entry point, and nothing here changes what that path does.
pub fn start_application_runtime_with_agent_executor_and_store(
    core: PersistentCore,
    agent_executor: Box<dyn crate::AgentExecutor>,
    artifact_store: std::sync::Arc<
        dyn crate::core_loop::artifact_store::ArtifactStore,
    >,
) -> crate::app_runtime::CoreRuntime {
    let mut runtime =
        crate::core_loop::RuntimeLoop::new(core).with_artifact_store(artifact_store);
    run_startup_agent_run_recovery(&mut runtime);
    runtime.install_agent_executor(agent_executor);
    runtime.enable_execution_worker();
    assert!(
        runtime.execution_worker_enabled(),
        "P1-1G: the production runtime must not run without the execution worker; \
         refusing to hand out a loop that would block on inline execution"
    );
    crate::app_runtime::CoreRuntime::from_loop(runtime)
}

/// P1-3A-6: start the production runtime with a caller-supplied **agent**
/// strategy.
///
/// This is the sibling of [`start_application_runtime_with_executor`], for the
/// other half of execution: that one replaces the Task `Executor`, this one
/// replaces the `AgentExecutor` that runs an AgentRun attempt.
///
/// # Why it exists
///
/// An LLM executor must be a real network client, and the Core crates are kept
/// network-free. So the executor lives in `aether-llm` and the composition root
/// (`aether-host`) builds it; the Core only ever sees the trait. Without this
/// entry point a host could construct a gateway and never run anything with it.
///
/// # What it deliberately does not expose
///
/// The caller passes one boxed [`crate::AgentExecutor`]. It does **not** receive
/// the [`RuntimeLoop`](crate::core_loop::RuntimeLoop), the Store, a SQLite
/// connection, the Outbox mutation API or a write transaction, and no new type
/// becomes public. The executor is invoked exactly as the in-crate deterministic
/// one is: it is handed a bounded request and hands back a record that the
/// Runtime commits after lease and revision checks. It cannot commit state.
///
/// # Ordering invariants preserved
///
/// Same sequence as [`start_application_runtime`], which is why this is a sibling
/// rather than a flag on it:
///
/// 1. the loop is created,
/// 2. **startup AgentRun recovery runs before any worker exists** — the
///    scheduler refuses to dispatch while the worker is `None`, so no attempt can
///    start until every run left by the previous process has been decided,
/// 3. only then is the strategy installed and the worker started.
///
/// A panic in step 2 is intentional: starting a host that skipped reconciliation
/// would be worse than refusing to start.
///
/// # Errors
///
/// None. Like [`start_application_runtime`] this fails closed by panicking when
/// startup recovery cannot run, because there is no coherent state to return.
pub fn start_application_runtime_with_agent_executor(
    core: PersistentCore,
    agent_executor: Box<dyn crate::AgentExecutor>,
) -> crate::app_runtime::CoreRuntime {
    let mut runtime = crate::core_loop::RuntimeLoop::new(core);
    // Step 3 of the sequence above: reconcile before the worker exists.
    run_startup_agent_run_recovery(&mut runtime);
    // Installed before the worker starts; `enable_execution_worker` then moves it
    // into the worker thread instead of replacing it.
    runtime.install_agent_executor(agent_executor);
    runtime.enable_execution_worker();
    assert!(
        runtime.execution_worker_enabled(),
        "P1-1G: the production runtime must not run without the execution worker; \
         refusing to hand out a loop that would block on inline execution"
    );
    crate::app_runtime::CoreRuntime::from_loop(runtime)
}

// ---------------------------------------------------------------------------
// P1-2E-B2-5: test-only blocking agent executor injection
// ---------------------------------------------------------------------------
//
// Compiled only with the `agent-executor-injection` feature, which no production
// profile enables. The production host keeps its deterministic executor and this
// module is not part of its binary.
//
// Why it exists: a deterministic agent attempt finishes in single-digit
// milliseconds, so no poller can reliably observe it in flight. A harness that
// must test "what happens if the process crashes mid-attempt" needs the attempt
// to *stay* running until the harness says otherwise, and it needs that entry to
// be a synchronisation signal rather than a sleep.

/// Test-only agent executor that blocks inside the worker thread.
///
/// When the Core hands it an attempt it first prints a flushed
/// `b2-5_agent_entered` line naming the run and the attempt revision, then blocks
/// until the harness releases it or the bounded timeout expires.
///
/// The timeout is what keeps a crashed or abandoned harness from wedging the
/// worker forever: after it elapses the attempt reports a determinate failure, so
/// even a runaway test leaves the Host in a comprehensible state.
#[cfg(feature = "agent-executor-injection")]
struct BlockingAgentExecutor {
    /// How long one attempt may block before it gives up. Bounded on purpose.
    hold: std::time::Duration,
}

#[cfg(feature = "agent-executor-injection")]
impl BlockingAgentExecutor {
    /// Default hold: long enough to drive a crash test, short enough to bound it.
    const DEFAULT_HOLD_SECONDS: u64 = 120;

    /// Release file whose appearance ends the block.
    fn release_path() -> std::path::PathBuf {
        match std::env::var_os("AETHER_B2_5_RELEASE_FILE") {
            Some(path) => std::path::PathBuf::from(path),
            // A path that can never exist still yields a bounded wait.
            None => std::path::PathBuf::from("\u{0}no-release-file-configured"),
        }
    }
}

#[cfg(feature = "agent-executor-injection")]
impl crate::core_loop::execution::AgentExecutor for BlockingAgentExecutor {
    fn executor_kind(&self) -> &'static str {
        crate::core_loop::execution::EXECUTOR_KIND_DETERMINISTIC
    }

    fn execute_agent(
        &self,
        request: &crate::core_loop::execution::AgentExecutionRequest,
    ) -> std::result::Result<
        crate::core_loop::execution::AgentExecutionRecord,
        crate::core_loop::execution::ExecutionError,
    > {
        use crate::core_loop::execution::{
            AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence,
        };
        use std::io::Write as _;

        // The attempt identity the Core fenced this execution on. `running` was
        // committed at revision `expected_revision + 1`, which is the attempt the
        // row names, so report exactly that.
        let attempt_id = format!(
            "{}:{}",
            request.agent_run_id,
            request.expected_agent_run_revision + 1
        );

        // Advisory signal only: it names the run and attempt so a harness can
        // verify it against SQLite before doing anything destructive.
        println!(
            "b2-5_agent_entered run_id={} attempt_id={} revision={}",
            request.agent_run_id, attempt_id, request.expected_agent_run_revision
        );
        let _ = std::io::stdout().flush();

        // Block until released, cancelled, or the bounded timeout expires.
        //
        // Both are synchronisation checks, not timing assumptions: the attempt
        // stays in flight for as long as the release file is absent *and* the
        // runtime has not flipped the cancel flag.
        //
        // P1-3A-22: the cancel flag is honoured here. Without this the executor
        // always reported `Failed`, which meant a cancellation requested while
        // the attempt was parked could never be observed: the runtime would try
        // to move the run to `failed` while `cancel_requested` was true, the
        // `CancellationNotCancelled` invariant would refuse it, and the run
        // stayed `running` forever. A real executor reports `Cancelled` when it
        // observes the signal; this one now behaves the same way, which is what
        // makes a cooperative cancellation testable over HTTP.
        let release = Self::release_path();
        let deadline = std::time::Instant::now() + self.hold;
        let mut cancelled = false;
        while std::time::Instant::now() < deadline {
            if request.is_cancelled() {
                cancelled = true;
                break;
            }
            if release.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let detail = if cancelled {
            "blocked attempt observed cancellation"
        } else {
            "blocked attempt released"
        };
        let stages: Vec<AgentStageEvidence> = AgentStage::ALL
            .iter()
            .map(|stage| AgentStageEvidence::new(*stage, false, detail))
            .collect();
        let outcome = if cancelled {
            AgentExecutionOutcome::Cancelled
        } else {
            AgentExecutionOutcome::Failed {
                failure_code: "agent.b2_5_blocked_attempt".to_owned(),
            }
        };
        Ok(AgentExecutionRecord::new(outcome, stages, "b2-5:blocked"))
    }
}

/// Start the production runtime with the test-only blocking agent executor.
///
/// Same composition as [`start_application_runtime`] — recovery pass, then the
/// worker — but the blocking strategy is installed before the worker starts, so
/// the harness can observe a genuinely in-flight attempt.
///
/// The returned runtime is the *same* runtime the HTTP host serves: `main.rs`
/// hands this value straight to `start_http_host_from_core`, which never builds a
/// second loop. There is exactly one Core, one worker and one HTTP adapter.
#[cfg(feature = "agent-executor-injection")]
pub fn start_application_runtime_with_blocking_agent_executor(
    core: PersistentCore,
) -> crate::app_runtime::CoreRuntime {
    let mut runtime = crate::core_loop::RuntimeLoop::new(core);
    // Same ordering as the production entry: reconcile unsettled runs first.
    run_startup_agent_run_recovery(&mut runtime);
    runtime.set_agent_executor_for_test(Box::new(BlockingAgentExecutor {
        hold: std::time::Duration::from_secs(BlockingAgentExecutor::DEFAULT_HOLD_SECONDS),
    }));
    runtime.enable_execution_worker();
    crate::app_runtime::CoreRuntime::from_loop(runtime)
}


#[cfg(test)]
mod executor_extension_point_tests {
    //! P1-1C-FIX: external Executor extension point.
    //!
    //! These tests drive the Core through its **public API** — the same surface
    //! an external crate sees (`CoreRuntime::api()`, `Executor`, and
    //! `start_application_runtime_with_executor`). They deliberately never touch
    //! a `Store` or a SQLite handle; that absence *is* the property under test:
    //! an outside implementation can plug in an execution strategy while the Core
    //! keeps sole ownership of Task state.

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::Mutex;

    use aether_platform_api::{
        PlatformCapabilities, PlatformError, PlatformProvider, WriterLockGuard,
    };

    use crate::app_runtime::CoreRuntime;
    use crate::host_api::{TaskCreateRequest, TaskStatusView};
    use crate::persistent_core::PersistentCore;
    use crate::{
        ExecutionError, ExecutionOutcome, ExecutionRecord, ExecutionRequest, ExecutionStepRecord,
        ExecutionStepStatus, Executor,
    };

    fn unique_db_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("aether-xp-{tag}-{nanos}.sqlite"))
    }

    /// What the scripted external executor should report.
    #[derive(Debug, Clone)]
    enum Scripted {
        Succeed,
        Fail(String),
        Timeout,
        Error(String),
    }

    /// An executor defined entirely outside the Core's internals.
    ///
    /// It counts its own invocations but has no way to persist anything: the
    /// Core commits on its behalf.
    #[derive(Debug)]
    struct ScriptedExecutor {
        scripted: Scripted,
        calls: AtomicUsize,
    }

    /// Adapter letting the test keep an `Arc` handle while the Core owns the box.
    #[derive(Debug)]
    struct SharedExecutor(Arc<ScriptedExecutor>);

    impl Executor for SharedExecutor {
        fn execute(&self, _request: &ExecutionRequest) -> Result<ExecutionOutcome, ExecutionError> {
            self.0.calls.fetch_add(1, Ordering::SeqCst);
            match &self.0.scripted {
                Scripted::Succeed => Ok(ExecutionOutcome::Succeeded),
                Scripted::Fail(reason) => Ok(ExecutionOutcome::Failed {
                    reason: reason.clone(),
                }),
                Scripted::Timeout => Ok(ExecutionOutcome::TimedOut),
                Scripted::Error(reason) => Err(ExecutionError {
                    reason: reason.clone(),
                }),
            }
        }

        fn execute_with_steps(
            &self,
            request: &ExecutionRequest,
        ) -> Result<ExecutionRecord, ExecutionError> {
            let outcome = self.execute(request)?;
            let (label, status) = match &outcome {
                ExecutionOutcome::Succeeded => ("succeeded", ExecutionStepStatus::Succeeded),
                ExecutionOutcome::Failed { .. } => ("failed", ExecutionStepStatus::Failed),
                ExecutionOutcome::TimedOut => ("timed_out", ExecutionStepStatus::Failed),
            };
            Ok(ExecutionRecord {
                outcome,
                result_summary: format!("external:{label}"),
                steps: vec![
                    ExecutionStepRecord {
                        step_id: format!("{}-0", request.task_id),
                        task_id: request.task_id.clone(),
                        step_order: 1,
                        step_name: "external-prepare".to_owned(),
                        status: ExecutionStepStatus::Succeeded,
                        input_summary: "prepared by the external executor".to_owned(),
                        output_summary: String::new(),
                        error: None,
                        started_at_ms: request.started_at_ms,
                        completed_at_ms: Some(request.started_at_ms),
                    },
                    ExecutionStepRecord {
                        step_id: format!("{}-1", request.task_id),
                        task_id: request.task_id.clone(),
                        step_order: 2,
                        step_name: format!("external-{label}"),
                        status,
                        input_summary: "external execution".to_owned(),
                        output_summary: format!("external:{label}"),
                        error: None,
                        started_at_ms: request.started_at_ms + 1,
                        completed_at_ms: Some(request.started_at_ms + 2),
                    },
                ],
            })
        }
    }

    /// Minimal in-process platform provider.
    ///
    /// The crate's own `test_platform` lives inside a private module, so this
    /// test module defines its own: external callers only ever see
    /// `PlatformProvider` anyway.
    #[derive(Debug, Default)]
    struct LocalPlatform {
        held: Arc<Mutex<HashSet<PathBuf>>>,
    }

    #[derive(Debug)]
    struct LocalWriterLock {
        held: Arc<Mutex<HashSet<PathBuf>>>,
        lock_path: PathBuf,
    }

    impl WriterLockGuard for LocalWriterLock {
        fn lock_path(&self) -> &Path {
            &self.lock_path
        }
    }

    impl Drop for LocalWriterLock {
        fn drop(&mut self) {
            self.held
                .lock()
                .expect("local platform lock")
                .remove(&self.lock_path);
        }
    }

    impl PlatformProvider for LocalPlatform {
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities::writer_lock_only()
        }

        fn acquire_writer_lock(
            &self,
            database_path: &Path,
        ) -> Result<Box<dyn WriterLockGuard>, PlatformError> {
            let lock_path = aether_platform_api::writer_lock_path(database_path);
            let mut held = self.held.lock().expect("local platform lock");
            if !held.insert(lock_path.clone()) {
                return Err(PlatformError::AlreadyHeld { os_code: None });
            }
            drop(held);
            Ok(Box::new(LocalWriterLock {
                held: Arc::clone(&self.held),
                lock_path,
            }))
        }
    }

    fn admit(path: &PathBuf) -> PersistentCore {
        let platform = LocalPlatform::default();
        PersistentCore::initialize(&platform, path, "system-a", "0.1.0", 1).expect("initialize");
        PersistentCore::open(&platform, path, "system-a", true).expect("admit")
    }

    fn create_and_start_api(api: &crate::host_api::CoreTaskApi, task_id: &str) {
        api.create_task(TaskCreateRequest {
            task_id: task_id.to_owned(),
            run_id: "run-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            title: format!("title-{task_id}"),
            description: String::new(),
            idempotency_key: format!("key-{task_id}"),
            request_id: format!("req-{task_id}"),
        })
        .expect("create task");
        api.start_task(
            task_id,
            1,
            &format!("start-{task_id}"),
            &format!("req-start-{task_id}"),
        )
        .expect("start task");
    }

    /// Spawn the runtime loop on a worker thread.
    ///
    /// The loop advances `Starting -> Running` inside `run()`, so commands may
    /// only be submitted once it reports Running.
    fn spawn_loop(runtime: CoreRuntime) -> (
        crate::host_api::CoreTaskApi,
        std::thread::JoinHandle<crate::app_runtime::RuntimeReportView>,
    ) {
        let api = runtime.api();
        let runner = std::thread::spawn(move || runtime.run());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !api.is_available() {
            if Instant::now() > deadline {
                panic!("runtime loop did not reach Running");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        (api, runner)
    }

    /// Submit a Task, start it, and reap the loop once it is terminal.
    fn run_task_to_terminal(
        api: &crate::host_api::CoreTaskApi,
        runner: std::thread::JoinHandle<crate::app_runtime::RuntimeReportView>,
        task_id: &str,
    ) -> TaskStatusView {
        create_and_start_api(api, task_id);
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Ok(view) = api.get_task(task_id) {
                if let Some(status) = view.status {
                    if status.is_terminal() {
                        break status;
                    }
                }
            }
            if Instant::now() > deadline {
                let _ = api.request_shutdown("test-timeout");
                let _ = runner.join();
                panic!("task {task_id} did not reach a terminal state in time");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let _ = api.request_shutdown("test-done");
        let _ = runner.join();
        status
    }

    /// Re-open the database, run it briefly, and read a Task's event page.
    ///
    /// Reading requires a running runtime, so the loop is driven on a worker
    /// thread for the duration of the query.
    fn read_api_events(path: &PathBuf, task_id: &str) -> crate::host_api::TaskEventPage {
        let core = admit(path);
        let runtime = crate::persistent_core::start_application_runtime(core);
        let api = runtime.api();
        let runner = std::thread::spawn(move || runtime.run());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !api.is_available() {
            if Instant::now() > deadline {
                panic!("reopened runtime never became available");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // The committed Task state must be readable on a fresh process.
        let view = api.get_task(task_id).expect("read back after reopen");
        assert_eq!(
            view.status,
            Some(TaskStatusView::Completed),
            "the committed result must survive a restart"
        );
        let page = api.get_task_events(task_id, None).expect("event page");
        let _ = api.request_shutdown("read-done");
        let _ = runner.join();
        page
    }

    /// T1: an externally-defined executor is injectable through the public API.
    #[test]
    fn t1_external_executor_is_injectable() {
        let path = unique_db_path("t1");
        let core = admit(&path);
        let scripted = Arc::new(ScriptedExecutor {
            scripted: Scripted::Succeed,
            calls: AtomicUsize::new(0),
        });
        let probe = Arc::clone(&scripted);

        let runtime = crate::persistent_core::start_application_runtime_with_executor(
            core,
            Box::new(SharedExecutor(scripted)),
        );
        let (api, runner) = spawn_loop(runtime);
        let status = run_task_to_terminal(&api, runner, "task-t1");

        assert_eq!(status, TaskStatusView::Completed);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1, "external executor must run");
    }

    /// T2: a successful external result is committed by the Core and survives
    /// a restart.
    #[test]
    fn t2_successful_external_result_is_committed_by_the_core() {
        let path = unique_db_path("t2");
        let core = admit(&path);
        let scripted = Arc::new(ScriptedExecutor {
            scripted: Scripted::Succeed,
            calls: AtomicUsize::new(0),
        });
        let runtime = crate::persistent_core::start_application_runtime_with_executor(
            core,
            Box::new(SharedExecutor(scripted)),
        );
        let (api, runner) = spawn_loop(runtime);
        assert_eq!(
            run_task_to_terminal(&api, runner, "task-t2"),
            TaskStatusView::Completed
        );

        // The commit is durable: the event journal records the transition and
        // the step trail is queryable through the public API.
        let events = read_api_events(&path, "task-t2");
        assert!(
            !events.events.is_empty(),
            "the committed transition must be in the durable journal"
        );
    }

    /// T3: an external failure is committed as `failed`, never as success.
    #[test]
    fn t3_external_failure_is_committed_as_failed() {
        let path = unique_db_path("t3");
        let core = admit(&path);
        let scripted = Arc::new(ScriptedExecutor {
            scripted: Scripted::Fail("external boom".to_owned()),
            calls: AtomicUsize::new(0),
        });
        let runtime = crate::persistent_core::start_application_runtime_with_executor(
            core,
            Box::new(SharedExecutor(scripted)),
        );
        let (api, runner) = spawn_loop(runtime);
        assert_eq!(
            run_task_to_terminal(&api, runner, "task-t3"),
            TaskStatusView::Failed
        );
    }

    /// T4: the existing timeout semantics are preserved for external executors.
    #[test]
    fn t4_external_timeout_uses_existing_semantics() {
        let path = unique_db_path("t4");
        let core = admit(&path);
        let scripted = Arc::new(ScriptedExecutor {
            scripted: Scripted::Timeout,
            calls: AtomicUsize::new(0),
        });
        let runtime = crate::persistent_core::start_application_runtime_with_executor(
            core,
            Box::new(SharedExecutor(scripted)),
        );
        let (api, runner) = spawn_loop(runtime);
        let status = run_task_to_terminal(&api, runner, "task-t4");
        assert!(
            status.is_terminal() && status != TaskStatusView::Completed,
            "a timeout must not become success; got {status:?}"
        );
    }

    /// T5: an executor error never fabricates a success.
    #[test]
    fn t5_executor_error_does_not_produce_a_success() {
        let path = unique_db_path("t5");
        let core = admit(&path);
        let scripted = Arc::new(ScriptedExecutor {
            scripted: Scripted::Error("transport down".to_owned()),
            calls: AtomicUsize::new(0),
        });
        let runtime = crate::persistent_core::start_application_runtime_with_executor(
            core,
            Box::new(SharedExecutor(scripted)),
        );
        let (api, runner) = spawn_loop(runtime);
        let status = run_task_to_terminal(&api, runner, "task-t5");
        assert_ne!(status, TaskStatusView::Completed, "never fabricate success");
    }

    /// T7: the default executor is unaffected (regression guard).
    #[test]
    fn t7_default_executor_still_works() {
        let path = unique_db_path("t7");
        let core = admit(&path);
        let runtime = crate::persistent_core::start_application_runtime(core);
        let (api, runner) = spawn_loop(runtime);
        let status = run_task_to_terminal(&api, runner, "task-t7");
        assert!(
            status.is_terminal(),
            "the default executor must still drive a Task to a terminal state, got {status:?}"
        );
    }
}
