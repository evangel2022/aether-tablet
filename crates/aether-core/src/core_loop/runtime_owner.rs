//! CP2-B1 opaque application runtime owner.
//!
//! `CoreRuntime` owns the Core's private `RuntimeLoop` and exposes only:
//!
//! - an application API handle ([`crate::host_api::CoreTaskApi`])
//! - a way to run the loop on the caller's thread
//! - the existing shutdown request and report behaviour
//!
//! It does not expose `RuntimeLoop`, `RuntimeHandle`, `Store` or any
//! persistence type. Ownership of `PersistentCore`, the single `Store` and the
//! process-level WriterLock is unchanged: the loop still owns the Core and the
//! loop still runs on the host thread.

use crate::core_loop::runtime_loop::{RuntimeHandle, RuntimeLoop};
use crate::host_api::CoreTaskApi;

/// Opaque owner of the Core runtime loop.
///
/// Obtained once from [`crate::persistent_core::start_application_runtime`].
pub struct CoreRuntime {
    loop_: RuntimeLoop,
    handle: RuntimeHandle,
    api: CoreTaskApi,
}

impl std::fmt::Debug for CoreRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreRuntime").finish_non_exhaustive()
    }
}

impl CoreRuntime {
    pub(crate) fn new_owned(loop_: RuntimeLoop) -> Self {
        let handle = loop_.handle();
        let api = CoreTaskApi::from_handle(handle.clone());
        Self { loop_, handle, api }
    }

    /// Obtain a cloneable application API handle.
    #[must_use]
    pub fn api(&self) -> CoreTaskApi {
        self.api.clone()
    }

    /// Request a controlled graceful shutdown.
    ///
    /// Returns the same admission-rejection semantics as the existing host
    /// shutdown path. Does not itself run the loop.
    pub fn request_shutdown(&self, reason: impl Into<String>) -> Result<(), ShutdownRejected> {
        self.handle
            .request_shutdown(reason)
            .map_err(|rejection| ShutdownRejected(format!("{rejection:?}")))
    }

    /// Run the runtime loop on the calling thread until shutdown completes.
    ///
    /// Consumes the owner: the loop keeps exclusive ownership of the Core for
    /// its whole lifetime, preserving ADR-053 WriterLock semantics.
    #[must_use]
    pub fn run(self) -> RuntimeReportView {
        let report = self.loop_.run_with_report();
        RuntimeReportView {
            terminal_state: format!("{:?}", report.state),
            accepted: report.drain.accepted,
            processed: report.drain.processed,
            rejected: report.drain.rejected,
            incomplete: report.drain.incomplete,
            shutdown_ok: report
                .drain
                .shutdown
                .as_ref()
                .is_some_and(|outcome| outcome.is_success()),
        }
    }
}

/// Shutdown was refused by the runtime (already closing or already stopped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownRejected(pub String);

impl std::fmt::Display for ShutdownRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "shutdown rejected: {}", self.0)
    }
}

impl std::error::Error for ShutdownRejected {}

/// Application-level view of the terminal runtime report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeReportView {
    pub terminal_state: String,
    pub accepted: u64,
    pub processed: u64,
    pub rejected: u64,
    pub incomplete: bool,
    pub shutdown_ok: bool,
}
