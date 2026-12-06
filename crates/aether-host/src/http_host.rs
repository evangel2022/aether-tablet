//! CP2-B2 loopback HTTP host composition.
//!
//! Wires the existing Core lifecycle to the HTTP adapter without changing the
//! P2.2.2 host path:
//!
//! ```text
//! PersistentCore ::open  ->  recovery admission  ->  start_application_runtime
//!     -> HTTP listener bound  ->  loop running  ->  shutdown
//! ```

use std::time::{Duration, Instant};

use aether_core::app_runtime::CoreRuntime;
use aether_core::host_api::CoreTaskApi;
use aether_core::persistent_core::start_application_runtime;

use crate::http_api::{HttpServer, HttpServerBuilder, DEFAULT_PORT};

/// Runtime used by the HTTP host.
#[derive(Debug)]
pub enum HttpHostError {
    /// The listener could not be bound (for example, port already in use).
    Http(String),
    /// The Core runtime never became available.
    NotReady,
}

impl std::fmt::Display for HttpHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(m) => write!(f, "http host failed: {m}"),
            Self::NotReady => write!(f, "core runtime did not become ready"),
        }
    }
}

impl std::error::Error for HttpHostError {}

/// A running HTTP host: owned HTTP listener plus the Core runtime thread.
pub struct RunningHttpHost {
    server: HttpServer,
    runner: std::thread::JoinHandle<aether_core::app_runtime::RuntimeReportView>,
    api: CoreTaskApi,
}

impl RunningHttpHost {
    /// The bound loopback port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.server.port()
    }

    /// The exact `Host` authority clients must send.
    #[must_use]
    pub fn authority(&self) -> &str {
        self.server.authority()
    }

    /// Live access to the HTTP server (for tests and diagnostics).
    #[must_use]
    pub fn server(&self) -> &HttpServer {
        &self.server
    }

    /// Perform an orderly shutdown.
    ///
    /// Order matters: HTTP admission closes first so no new business request can
    /// enter the Core, then in-flight requests finish, then the Core runtime is
    /// asked to stop. The process WriterLock is released only when the host
    /// process exits.
    pub fn shutdown(self) -> Result<aether_core::app_runtime::RuntimeReportView, HttpHostError> {
        let Self {
            server,
            runner,
            api,
        } = self;
        server
            .shutdown()
            .map_err(|error| HttpHostError::Http(error.to_string()))?;
        let _ = api.request_shutdown("http_host_stop");
        let report = runner.join().map_err(|_| HttpHostError::NotReady)?;
        Ok(report)
    }
}

/// Start the HTTP host around an already admitted Core runtime.
///
/// The Core must be admitted and the runtime must have reached `Running` before
/// the HTTP listener announces readiness.
pub fn start_http_host(runtime: CoreRuntime, port: u16) -> Result<RunningHttpHost, HttpHostError> {
    // A Host composed from an already-built runtime has no delivery store: the only
    // place that can install one is `start_http_host_from_core`, because the loop
    // needs it too and the loop has already been built by this point. The delivery
    // command therefore reports that honestly instead of writing metadata that
    // points at nothing.
    let api = runtime.api();
    start_serving(runtime, api, port)
}

/// Bind the listener around `runtime` and serve with `api`.
///
/// Split out so the audit path (`from_core`) can supply an API that carries the
/// artifact store while the plain path keeps the historical behaviour.
fn start_serving(
    runtime: CoreRuntime,
    api: aether_core::host_api::CoreTaskApi,
    port: u16,
) -> Result<RunningHttpHost, HttpHostError> {
    start_serving_with_identity(runtime, api, port, None)
}

/// AETHER-LOCAL-IDENTITY-2A: start serving with an identity store installed.
///
/// The store is installed on the server before the worker threads start, so the
/// auth routes are live on the first request rather than after a race with the
/// first login.
fn start_serving_with_identity(
    runtime: CoreRuntime,
    api: aether_core::host_api::CoreTaskApi,
    port: u16,
    identity: Option<crate::local_identity_host::IdentityStore>,
) -> Result<RunningHttpHost, HttpHostError> {
    let runner = std::thread::Builder::new()
        .name("aether-core-loop".to_owned())
        .spawn(move || runtime.run())
        .map_err(|error| HttpHostError::Http(error.to_string()))?;

    // The listener must not announce readiness before the Core is running.
    let started = Instant::now();
    while !api.is_available() {
        if started.elapsed() > Duration::from_secs(20) {
            let _ = api.request_shutdown("startup_timeout");
            let _ = runner.join();
            return Err(HttpHostError::NotReady);
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // A bind failure must fail startup, never silently fall back to another
    // port: the browser knows only the configured one.
    let mut builder = HttpServerBuilder::new(api.clone(), port);
    if let Some(store) = identity {
        builder = builder.with_identity_store(store);
    }
    let server = match builder.start() {
        Ok(server) => server,
        Err(error) => {
            let _ = api.request_shutdown("http_bind_failed");
            let _ = runner.join();
            return Err(HttpHostError::Http(error.to_string()));
        }
    };

    Ok(RunningHttpHost {
        server,
        runner,
        api,
    })
}

/// AETHER-LOCAL-IDENTITY-2A: the `from_core` path with an identity store.
///
/// Tests that need artifact delivery *and* the login gate use this: it builds
/// the same artifact-backed API `start_http_host_from_core` does, then installs
/// the identity connection before the workers start.
pub fn start_http_host_from_core_with_identity(
    core: aether_core::persistent_core::PersistentCore,
    identity: crate::local_identity_host::IdentityStore,
    port: u16,
) -> Result<RunningHttpHost, HttpHostError> {
    let artifact_root = crate::artifact_fs::configured_artifact_root();
    let artifact_store: std::sync::Arc<dyn aether_core::ArtifactStore> =
        std::sync::Arc::new(crate::artifact_fs::FileArtifactStore::open(&artifact_root).map_err(
            |error| HttpHostError::Http(format!("artifact store unavailable: {error}")),
        )?);
    let runtime = aether_core::persistent_core::start_application_runtime_with_artifact_store(
        core,
        std::sync::Arc::clone(&artifact_store),
    );
    let api = runtime.api().with_artifact_store(artifact_store);
    start_serving_with_identity(runtime, api, port, Some(identity))
}

/// AETHER-LOCAL-IDENTITY-2B: the artifact-store path with an identity store.
///
/// Production `serve` with a configured agent executor needs all three: the
/// delivery store the loop writes through, the API that reads it, and the
/// identity connection the auth routes answer from. Omitting the last one is
/// what made the first desktop run answer 503 on `/api/v1/auth/*`.
pub fn start_http_host_with_artifact_store_and_identity(
    runtime: CoreRuntime,
    identity: crate::local_identity_host::IdentityStore,
    port: u16,
) -> Result<RunningHttpHost, HttpHostError> {
    let artifact_root = crate::artifact_fs::configured_artifact_root();
    let artifact_store: std::sync::Arc<dyn aether_core::ArtifactStore> =
        std::sync::Arc::new(crate::artifact_fs::FileArtifactStore::open(&artifact_root).map_err(
            |error| HttpHostError::Http(format!("artifact store unavailable: {error}")),
        )?);
    let api = runtime.api().with_artifact_store(artifact_store);
    start_serving_with_identity(runtime, api, port, Some(identity))
}

/// AETHER-LOCAL-IDENTITY-2A: compose a Host that can authenticate the local user.
///
/// Production `serve` uses this: the identity store is a second SQLite
/// connection to the same database (see `local_identity_host`), installed before
/// the workers start so `/api/v1/auth/*` answers immediately.
pub fn start_http_host_with_identity(
    runtime: CoreRuntime,
    identity: crate::local_identity_host::IdentityStore,
    port: u16,
) -> Result<RunningHttpHost, HttpHostError> {
    let api = runtime.api();
    start_serving_with_identity(runtime, api, port, Some(identity))
}

/// Compose from an admitted `PersistentCore`.
pub fn start_http_host_from_core(
    core: aether_core::persistent_core::PersistentCore,
    port: u16,
) -> Result<RunningHttpHost, HttpHostError> {
    // Build the one artifact store this installation uses, then hand the same
    // instance to both halves that need it:
    //   * the runtime loop, because `Deliver` is applied there (it is the only
    //     writer), and
    //   * the application API, because the download path reads bytes through it.
    //
    // The root is `AETHER_ARTIFACT_DIR` when set, so an isolated test never
    // touches a real user's files.
    let artifact_root = crate::artifact_fs::configured_artifact_root();
    let artifact_store: std::sync::Arc<dyn aether_core::ArtifactStore> =
        std::sync::Arc::new(crate::artifact_fs::FileArtifactStore::open(&artifact_root).map_err(
            |error| HttpHostError::Http(format!("artifact store unavailable: {error}")),
        )?);
    let runtime = aether_core::persistent_core::start_application_runtime_with_artifact_store(
        core,
        std::sync::Arc::clone(&artifact_store),
    );
    start_http_host_with_store(runtime, artifact_store, port)
}

/// Compose an HTTP host around a runtime that already exists.
///
/// The artifact store is built here and handed to the API, because the download
/// and delivery routes read through it. The *loop* has already been built by the
/// caller, so it must have been given the same store -- which is why this
/// function takes the runtime rather than the Core: an injection path that builds
/// its own loop has to install the store on it, and `start_http_host_with_store`
/// is what the caller then wraps around.
///
/// Exists so the `agent-executor-injection` startup path can serve a Host with a
/// real delivery store. That path builds its runtime through a Core helper that
/// takes an executor, and previously fell through to `start_http_host`, which has
/// no store at all -- so a file an injected executor produced could never be
/// delivered.
pub fn start_http_host_with_artifact_store(
    runtime: CoreRuntime,
    port: u16,
) -> Result<RunningHttpHost, HttpHostError> {
    let artifact_root = crate::artifact_fs::configured_artifact_root();
    let artifact_store: std::sync::Arc<dyn aether_core::ArtifactStore> =
        std::sync::Arc::new(crate::artifact_fs::FileArtifactStore::open(&artifact_root).map_err(
            |error| HttpHostError::Http(format!("artifact store unavailable: {error}")),
        )?);
    start_http_host_with_store(runtime, artifact_store, port)
}

/// Compose an HTTP host from a runtime whose delivery store is already installed.
fn start_http_host_with_store(
    runtime: CoreRuntime,
    artifact_store: std::sync::Arc<dyn aether_core::ArtifactStore>,
    port: u16,
) -> Result<RunningHttpHost, HttpHostError> {
    let api = runtime.api().with_artifact_store(artifact_store);
    start_serving(runtime, api, port)
}

/// The port to use, honouring `AETHER_HTTP_PORT` when set to a valid value.
#[must_use]
pub fn configured_port() -> u16 {
    std::env::var("AETHER_HTTP_PORT")
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .filter(|port| *port != 0)
        .unwrap_or(DEFAULT_PORT)
}
