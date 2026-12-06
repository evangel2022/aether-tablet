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

    /* --------------------------------------------------------------------- */
    /*  AETHER-LOCAL-IDENTITY-2A: identity surface on the runtime             */
    /* --------------------------------------------------------------------- */
    //
    // The HTTP layer must authenticate the local user, but it holds only this
    // runtime -- the `PersistentCore` was moved into the loop at startup and is
    // deliberately not reachable from outside `aether-core`. These delegations
    // are the minimum that lets the auth routes work without handing out the
    // Store: each one names exactly one identity operation.
    //
    // Read paths take `&self`; the two that write (`initialize`, `replace
    // password`) need `&mut` and therefore go through the loop's own mutable
    // Core handle, which is the same thread that owns the worker.

    /// The local identity state.
    pub fn local_identity_state(
        &self,
    ) -> crate::core_loop::persistence::Result<crate::local_identity_types::LocalIdentityState>
    {
        self.loop_.core().local_identity_state()
    }

    /// The credential row, if any.
    pub fn local_user_credential(
        &self,
    ) -> crate::core_loop::persistence::Result<
        Option<crate::local_identity_types::LocalUserCredential>,
    > {
        self.loop_.core().local_user_credential_value()
    }

    /// The profile row, if any.
    pub fn local_user_profile(
        &self,
    ) -> crate::core_loop::persistence::Result<
        Option<crate::local_identity_types::LocalUserProfile>,
    > {
        self.loop_.core().local_user_profile()
    }

    /// Increment the failed-login counter.
    pub fn record_failed_login(
        &mut self,
        now_ms: i64,
    ) -> crate::core_loop::persistence::Result<i64> {
        self.loop_.core_mut().record_failed_login(now_ms)
    }

    /// Clear the failed-login counter.
    pub fn clear_failed_logins(&mut self) -> crate::core_loop::persistence::Result<()> {
        self.loop_.core_mut().clear_failed_logins()
    }

    /// Create the local user.
    pub fn initialize_local_identity(
        &mut self,
        display_name: &str,
        avatar_tone: &str,
        password_hash: &str,
        now_ms: i64,
    ) -> crate::core_loop::persistence::Result<
        std::result::Result<(), crate::local_identity_types::LocalIdentityError>,
    > {
        self.loop_.core_mut().initialize_local_identity(
            display_name,
            avatar_tone,
            password_hash,
            now_ms,
        )
    }

    /// Replace the password hash, bumping the credential generation.
    pub fn replace_local_password(
        &mut self,
        password_hash: &str,
        now_ms: i64,
    ) -> crate::core_loop::persistence::Result<
        std::result::Result<i64, crate::local_identity_types::LocalIdentityError>,
    > {
        self.loop_
            .core_mut()
            .replace_local_password(password_hash, now_ms)
    }

    /// Edit the profile.
    pub fn update_local_profile(
        &mut self,
        display_name: &str,
        avatar_tone: &str,
        now_ms: i64,
    ) -> crate::core_loop::persistence::Result<
        std::result::Result<
            crate::local_identity_types::LocalUserProfile,
            crate::local_identity_types::LocalIdentityError,
        >,
    > {
        self.loop_
            .core_mut()
            .update_local_profile(display_name, avatar_tone, now_ms)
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
