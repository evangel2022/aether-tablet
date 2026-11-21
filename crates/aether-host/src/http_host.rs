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
    let api = runtime.api();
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
    let server = match HttpServerBuilder::new(api.clone(), port).start() {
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

/// Compose from an admitted `PersistentCore`.
pub fn start_http_host_from_core(
    core: aether_core::persistent_core::PersistentCore,
    port: u16,
) -> Result<RunningHttpHost, HttpHostError> {
    start_http_host(start_application_runtime(core), port)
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
