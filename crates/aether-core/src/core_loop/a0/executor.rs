//! Test-only single-threaded Core Loop executor.
//!
//! One `CoreLoop` owns the writable Store and a bounded FIFO queue. Commands are
//! validated and transitioned only by `process_next`/`shutdown`; no other path
//! mutates business state.

use std::collections::VecDeque;
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{SystemTime, UNIX_EPOCH};

use super::command::{CommandLifecycle, CoreCommand, TransitionPlan, AGGREGATE_TYPE};
use super::identity::TestPrincipal;
use crate::core_loop::persistence::{PersistenceError, Store};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum A0Error {
    MissingIdentity,
    InvalidCommand(String),
}

impl fmt::Display for A0Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingIdentity => formatter.write_str("missing test identity"),
            Self::InvalidCommand(message) => write!(formatter, "invalid command: {message}"),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct CoreLoopConfig {
    pub capacity: usize,
    pub admission_wait_ms: u64,
    pub max_processing_ms: u64,
    pub shutdown_grace_ms: u64,
}

impl Default for CoreLoopConfig {
    fn default() -> Self {
        Self {
            capacity: 256,
            admission_wait_ms: 2_000,
            max_processing_ms: 5_000,
            shutdown_grace_ms: 10_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CommandResult {
    Queued {
        command_id: String,
    },
    Accepted {
        command_id: String,
        committed_revision: u64,
        replayed: bool,
        response_json: String,
    },
    Rejected {
        command_id: String,
        code: &'static str,
        message: String,
    },
    CommitOutcomeUnknown {
        command_id: String,
        reason: String,
    },
    Quarantined {
        command_id: String,
        reason: String,
    },
    MissingIdentity,
    QueueFull,
    ShuttingDown,
    ExecutorPoisoned,
}

impl CommandResult {
    pub(super) fn lifecycle(&self) -> CommandLifecycle {
        match self {
            Self::Queued { .. } => CommandLifecycle::Queued,
            Self::Accepted { .. } => CommandLifecycle::Committed,
            Self::Rejected { .. } => CommandLifecycle::Rejected,
            Self::CommitOutcomeUnknown { .. } => CommandLifecycle::CommitOutcomeUnknown,
            Self::Quarantined { .. } => CommandLifecycle::Quarantined,
            Self::MissingIdentity | Self::QueueFull | Self::ShuttingDown => {
                CommandLifecycle::Rejected
            }
            Self::ExecutorPoisoned => CommandLifecycle::FailedBeforeCommit,
        }
    }
}

#[derive(Debug, Clone)]
struct QueuedCommand {
    principal: TestPrincipal,
    command: CoreCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PanicPoint {
    BeforeTransaction,
    DuringPlanning,
    DuringTransaction,
    AfterCommitBeforeResponse,
}

#[derive(Debug, Clone)]
pub(super) struct ShutdownReport {
    pub processed: usize,
    pub results: Vec<CommandResult>,
}

/// The only A0 business-state executor. It is intentionally not a background
/// thread in A0: one object owns the Store and processes queued commands
/// synchronously, making serialization explicit and deterministic.
pub(super) struct CoreLoop {
    store: Store,
    config: CoreLoopConfig,
    queue: VecDeque<QueuedCommand>,
    accepting: bool,
    poisoned: bool,
    panic_point: Option<PanicPoint>,
}

impl CoreLoop {
    pub(super) fn new(store: Store, config: CoreLoopConfig) -> Self {
        Self {
            store,
            config,
            queue: VecDeque::new(),
            accepting: true,
            poisoned: false,
            panic_point: None,
        }
    }

    pub(super) fn store(&self) -> &Store {
        &self.store
    }

    pub(super) fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub(super) fn queued_len(&self) -> usize {
        self.queue.len()
    }

    pub(super) fn queued_command_ids(&self) -> Vec<String> {
        self.queue
            .iter()
            .map(|queued| queued.command.command_id.as_str().to_owned())
            .collect()
    }

    pub(super) fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    pub(super) fn enqueue(
        &mut self,
        principal: &TestPrincipal,
        command: CoreCommand,
    ) -> CommandResult {
        if self.poisoned {
            return CommandResult::ExecutorPoisoned;
        }
        if self.store.is_quarantined() {
            return CommandResult::Quarantined {
                command_id: command.command_id.as_str().to_owned(),
                reason: self
                    .store
                    .quarantine_reason()
                    .unwrap_or("store quarantined")
                    .to_owned(),
            };
        }
        if !self.accepting {
            return CommandResult::ShuttingDown;
        }
        if self.queue.len() >= self.config.capacity {
            return CommandResult::QueueFull;
        }
        let command_id = command.command_id.as_str().to_owned();
        self.queue.push_back(QueuedCommand {
            principal: principal.clone(),
            command,
        });
        CommandResult::Queued { command_id }
    }

    pub(super) fn process_next(&mut self) -> Option<CommandResult> {
        if self.poisoned {
            return Some(CommandResult::ExecutorPoisoned);
        }
        let queued = self.queue.pop_front()?;
        let panic_point = self.panic_point.take();
        let execution = catch_unwind(AssertUnwindSafe(|| {
            execute_one(
                &mut self.store,
                &queued.principal,
                &queued.command,
                panic_point,
            )
        }));
        match execution {
            Ok(result) => Some(result),
            Err(_) => {
                self.poisoned = true;
                self.store
                    .quarantine("executor panic; transaction outcome unknown");
                Some(CommandResult::Rejected {
                    command_id: queued.command.command_id.as_str().to_owned(),
                    code: "ExecutorPanicked",
                    message: "executor panic poisoned the Core Loop".to_owned(),
                })
            }
        }
    }

    pub(super) fn run_until_idle(&mut self) -> Vec<CommandResult> {
        if self.poisoned {
            return Vec::new();
        }
        let mut results = Vec::new();
        while let Some(result) = self.process_next() {
            results.push(result);
            if self.poisoned {
                break;
            }
        }
        results
    }

    pub(super) fn shutdown(&mut self) -> ShutdownReport {
        self.accepting = false;
        let results = self.run_until_idle();
        ShutdownReport {
            processed: results.len(),
            results,
        }
    }

    pub(super) fn inject_panic_on_next(&mut self) {
        self.panic_point = Some(PanicPoint::BeforeTransaction);
    }

    pub(super) fn inject_panic_at(&mut self, point: PanicPoint) {
        self.panic_point = Some(point);
    }

    /// Test-only missing-identity path: no fallback identity is created.
    pub(super) fn execute_with_optional_identity(
        &mut self,
        principal: Option<&TestPrincipal>,
        command: CoreCommand,
    ) -> CommandResult {
        let Some(principal) = principal else {
            return CommandResult::MissingIdentity;
        };
        execute_one(&mut self.store, principal, &command, None)
    }
}

fn execute_one(
    store: &mut Store,
    principal: &TestPrincipal,
    command: &CoreCommand,
    panic_point: Option<PanicPoint>,
) -> CommandResult {
    if panic_point == Some(PanicPoint::BeforeTransaction) {
        panic!("injected panic before transaction");
    }
    if store.is_quarantined() {
        return CommandResult::Quarantined {
            command_id: command.command_id.as_str().to_owned(),
            reason: store
                .quarantine_reason()
                .unwrap_or("store quarantined")
                .to_owned(),
        };
    }
    if principal.scope() != command.context.principal_scope {
        return CommandResult::Rejected {
            command_id: command.command_id.as_str().to_owned(),
            code: "IdentityMismatch",
            message: "command context does not match the supplied identity".to_owned(),
        };
    }
    let now_ms = now_ms();
    let current_system_revision = match store.system_revision() {
        Ok(revision) => revision,
        Err(error) => {
            return CommandResult::Rejected {
                command_id: command.command_id.as_str().to_owned(),
                code: "StateLoadFailed",
                message: error.to_string(),
            };
        }
    };
    let current_aggregate_revision =
        match store.aggregate_revision(AGGREGATE_TYPE, command.session_id.as_str()) {
            Ok(revision) => revision,
            Err(error) => {
                return CommandResult::Rejected {
                    command_id: command.command_id.as_str().to_owned(),
                    code: "StateLoadFailed",
                    message: error.to_string(),
                };
            }
        };
    let transition = match TransitionPlan::build(
        command,
        current_system_revision,
        current_aggregate_revision,
        now_ms,
    ) {
        Ok(transition) => transition,
        Err(error) => {
            return CommandResult::Rejected {
                command_id: command.command_id.as_str().to_owned(),
                code: "TransitionRejected",
                message: error.to_string(),
            };
        }
    };
    if panic_point == Some(PanicPoint::DuringPlanning) {
        panic!("injected panic during planning");
    }
    if panic_point == Some(PanicPoint::DuringTransaction) {
        store.set_panic_after_mutations(true);
    }
    let idempotent = transition.to_idempotent_command(now_ms);
    match store.execute_idempotent(&idempotent, now_ms) {
        Ok(outcome) => {
            if panic_point == Some(PanicPoint::AfterCommitBeforeResponse) {
                panic!("injected panic after commit before response");
            }
            CommandResult::Accepted {
                command_id: command.command_id.as_str().to_owned(),
                committed_revision: outcome.committed_revision,
                replayed: outcome.replayed,
                response_json: outcome.response_json,
            }
        }
        Err(PersistenceError::CommitOutcomeUnknown(reason)) => {
            CommandResult::CommitOutcomeUnknown {
                command_id: command.command_id.as_str().to_owned(),
                reason,
            }
        }
        Err(PersistenceError::Quarantined) => CommandResult::Quarantined {
            command_id: command.command_id.as_str().to_owned(),
            reason: store
                .quarantine_reason()
                .unwrap_or("store quarantined")
                .to_owned(),
        },
        Err(
            error @ (PersistenceError::StaleRevision { .. }
            | PersistenceError::StaleAggregateRevision { .. }
            | PersistenceError::IdempotencyConflict { .. }
            | PersistenceError::IdempotencyVersionMismatch(_)
            | PersistenceError::InvalidArgument(_)),
        ) => CommandResult::Rejected {
            command_id: command.command_id.as_str().to_owned(),
            code: "CommandRejected",
            message: error.to_string(),
        },
        Err(error) => CommandResult::Rejected {
            command_id: command.command_id.as_str().to_owned(),
            code: "FailedBeforeCommit",
            message: error.to_string(),
        },
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}
