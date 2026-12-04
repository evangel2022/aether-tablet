//! P1-3A-4: the unified LLM gateway.
//!
//! # Why this is its own crate
//!
//! The architecture policy keeps the Core crates at "no filesystem, network,
//! process or Windows-conditional code". A model gateway is unavoidably a
//! network client, so it cannot live in `aether-core` without relaxing that rule
//! for the most trusted crate in the tree.
//!
//! So the network lives here. The Core is handed an
//! [`aether_core::core_loop::execution::AgentExecutor`] trait object and never
//! learns where it came from; this crate has no dependency that could reach the
//! Store, SQLite or an AgentRun's lifecycle.
//!
//! # Layers
//!
//! ```text
//! LlmAgentExecutor  ->  LlmGateway  ->  adapter  ->  HttpTransport  ->  model
//! ```
//!
//! [`LlmGateway`] owns one request/response vocabulary, provider routing,
//! timeouts, bounded retries, cancellation and error classification.
//! [`adapter`] owns each vendor's wire format. [`transport`] moves bytes.
//!
//! # What this crate deliberately does NOT do
//!
//! * It never decides whether content is *verified*. It reports what the
//!   provider returned; the runtime gates delivery.
//! * It never executes anything a model asks for.
//! * It never touches an AgentRun's state.
//!
//! # Credentials
//!
//! Keys are resolved through [`CredentialProvider`] at call time and dropped when
//! the call returns. [`SecretKey`]'s `Debug` is redacted, and the default
//! provider, [`NoCredential`], refuses everything: without a real credential
//! backend this build fails closed rather than sending unauthenticated requests.

pub mod adapter;
pub mod executor;
pub mod transport;

#[cfg(test)]
mod llm_tests;

use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/* -------------------------------------------------------------------------- */
/*  Identifiers and configuration                                            */
/* -------------------------------------------------------------------------- */

/// Which vendor adapter serves a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    OpenAi,
    DeepSeek,
    Ollama,
}

impl ProviderId {
    /// Stable machine token, also used in logs and stored provenance.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::DeepSeek => "deepseek",
            Self::Ollama => "ollama",
        }
    }

    /// True when the provider runs on this machine.
    ///
    /// Used to decide whether "the network is untrusted" reasoning applies, and
    /// to keep a local result from ever being labelled as cloud inference.
    #[must_use]
    pub fn is_local(self) -> bool {
        matches!(self, Self::Ollama)
    }

    /// Parse a machine token.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "deepseek" => Some(Self::DeepSeek),
            "ollama" => Some(Self::Ollama),
            _ => None,
        }
    }
}

/// Limits applied to one call.
///
/// Every field has a conservative default, and the gateway clamps whatever a
/// caller passes, so a bad configuration cannot turn into an unbounded request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayLimits {
    /// TCP connect budget.
    pub connect_timeout: Duration,
    /// Whole-request budget, including connect and body read.
    pub request_timeout: Duration,
    /// Largest response body accepted, in bytes.
    pub max_response_bytes: usize,
    /// Largest output the provider is asked to produce.
    pub max_output_tokens: u32,
    /// How many additional attempts are allowed after the first.
    pub max_retries: u32,
    /// Delay before the first retry; doubles per attempt.
    pub retry_backoff: Duration,
}

impl Default for GatewayLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(60),
            max_response_bytes: 2 * 1024 * 1024,
            max_output_tokens: 2_048,
            max_retries: 1,
            retry_backoff: Duration::from_millis(500),
        }
    }
}

impl GatewayLimits {
    /// Clamp into a range the gateway is willing to honour.
    #[must_use]
    pub fn sanitised(self) -> Self {
        Self {
            connect_timeout: self.connect_timeout.clamp(
                Duration::from_millis(500),
                Duration::from_secs(60),
            ),
            request_timeout: self.request_timeout.clamp(
                Duration::from_secs(1),
                Duration::from_secs(300),
            ),
            max_response_bytes: self.max_response_bytes.clamp(1024, 16 * 1024 * 1024),
            max_output_tokens: self.max_output_tokens.clamp(1, 32_768),
            max_retries: self.max_retries.min(3),
            retry_backoff: self
                .retry_backoff
                .clamp(Duration::from_millis(50), Duration::from_secs(10)),
        }
    }
}

/// One provider's endpoint and model choice, from explicit configuration.
///
/// Nothing here is discovered or guessed: an unconfigured provider is simply
/// unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub provider: ProviderId,
    /// Base endpoint, e.g. `https://api.openai.com` or `http://127.0.0.1:11434`.
    pub endpoint: String,
    /// The model to ask for.
    pub model: String,
    /// Whether the endpoint may be contacted at all.
    pub enabled: bool,
}

impl ProviderConfig {
    /// True for an endpoint this gateway is willing to talk to.
    ///
    /// Cloud providers must use HTTPS; the local provider must be an explicit
    /// loopback address. There is no discovery, no LAN scanning and no fallback
    /// to a different host.
    #[must_use]
    pub fn endpoint_is_acceptable(&self) -> bool {
        let endpoint = self.endpoint.trim();
        if endpoint.is_empty() {
            return false;
        }
        let lower = endpoint.to_ascii_lowercase();
        if self.provider.is_local() {
            lower.starts_with("http://127.0.0.1:")
                || lower.starts_with("http://localhost:")
                || lower.starts_with("http://[::1]:")
        } else {
            lower.starts_with("https://")
        }
    }
}

/* -------------------------------------------------------------------------- */
/*  Credentials                                                              */
/* -------------------------------------------------------------------------- */

/// A resolved API key.
///
/// `Debug` prints a redacted form so a stray `{:?}` in a log line cannot leak
/// the value. The inner string is dropped when this value goes out of scope.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKey(String);

impl SecretKey {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Length of the key, for diagnostics that must not reveal it.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when no key material is present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never render the secret, even in a Debug log line.
        formatter.write_str("SecretKey(<redacted>)")
    }
}

impl std::ops::Deref for SecretKey {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// Where a key comes from.
///
/// The trait exists so the transport code never has to know how credentials are
/// stored, and so a build without a secure backend can install a provider that
/// refuses instead of one that invents a key.
pub trait CredentialProvider: Send + Sync {
    /// Resolve the key for one provider.
    ///
    /// # Errors
    /// Returns [`LlmError::NoCredential`] when no key is available, and
    /// [`LlmError::CredentialUnavailable`] when the backing store failed. Both
    /// are terminal for the call: the gateway never retries a missing key.
    fn resolve(&self, provider: ProviderId) -> Result<SecretKey, LlmError>;
}

/// The default: no credential backend is configured, so nothing is sent.
///
/// This is the fail-closed choice required by the product's key-handling rules:
/// without a secure store there is no way to hold a real key, and a build must
/// not fall back to a plaintext file, a database column or an environment
/// variable.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCredential;

impl CredentialProvider for NoCredential {
    fn resolve(&self, _provider: ProviderId) -> Result<SecretKey, LlmError> {
        Err(LlmError::NoCredential)
    }
}

/* -------------------------------------------------------------------------- */
/*  Request                                                                  */
/* -------------------------------------------------------------------------- */

/// The bounded context a request may carry.
///
/// Deliberately a small explicit structure rather than "serialise the runtime".
/// Only what a task needs travels to a provider: the user's instruction, the
/// task title, and optional short excerpts the caller chose to include. There is
/// no field for a database handle, a filesystem path list or another run's
/// history, so none of those can leak by accident.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPackage {
    /// Title of the task being worked on.
    pub task_title: String,
    /// Short excerpts the caller explicitly attached. Each is clamped.
    pub excerpts: Vec<String>,
}

impl ContextPackage {
    /// Largest number of excerpts accepted.
    pub const MAX_EXCERPTS: usize = 4;
    /// Largest single excerpt, in bytes.
    pub const MAX_EXCERPT_BYTES: usize = 2_048;
    /// Largest **total** across all excerpts, in bytes (P1-3A-12 phase 2 fix).
    ///
    /// Without this the per-excerpt cap multiplied by the count: four excerpts
    /// could carry 8 KiB into a prompt. A single number is easier to reason about
    /// than "count times size", and it matches the whole-package budget the
    /// stored Task description already obeys, so no path can grow the context
    /// beyond what a Task row is allowed to hold.
    pub const MAX_TOTAL_EXCERPT_BYTES: usize = 2_048;
    /// Largest task title, in bytes.
    pub const MAX_TITLE_BYTES: usize = 512;

    /// Clamp every field into its limit.
    ///
    /// Excerpts are clamped twice: once individually (`MAX_EXCERPT_BYTES`) and
    /// once against a running total (`MAX_TOTAL_EXCERPT_BYTES`). The total pass
    /// walks the list in the caller's order and keeps filling until the budget
    /// runs out, so earlier excerpts are preferred and only the last one that
    /// still fits may be shortened. Anything after the budget is exhausted is
    /// dropped, which is what makes the bound hold no matter how many excerpts
    /// the caller supplied.
    ///
    /// Truncation always goes through [`truncate_on_char_boundary`], so a cut can
    /// never leave a partial UTF-8 sequence and no excerpt is ever split into
    /// invalid text.
    ///
    /// Empty excerpts are preserved rather than dropped: they are the caller's
    /// (odd) input, and silently deleting entries would change the shape of what
    /// they asked to attach. They cost zero bytes, so they never consume budget.
    #[must_use]
    pub fn sanitised(mut self) -> Self {
        self.task_title = truncate_on_char_boundary(&self.task_title, Self::MAX_TITLE_BYTES);
        self.excerpts.truncate(Self::MAX_EXCERPTS);

        let mut remaining = Self::MAX_TOTAL_EXCERPT_BYTES;
        let mut kept: Vec<String> = Vec::with_capacity(self.excerpts.len());
        for excerpt in self.excerpts {
            // Trim first, for the same reason the single-excerpt pass did: the
            // rendered prompt trims, so budget should be spent on content that
            // will actually appear.
            let trimmed = excerpt.trim().to_owned();
            let per_excerpt = truncate_on_char_boundary(&trimmed, Self::MAX_EXCERPT_BYTES);
            if per_excerpt.is_empty() {
                kept.push(per_excerpt);
                continue;
            }
            if remaining == 0 {
                // Budget exhausted: the rest cannot contribute anything, so they
                // are dropped rather than kept as empty entries that would render
                // an empty bullet.
                continue;
            }
            let bounded = truncate_on_char_boundary(&per_excerpt, remaining);
            remaining -= bounded.len();
            kept.push(bounded);
        }
        self.excerpts = kept;
        self
    }

    /// Render the package for a prompt, bounded by construction.
    #[must_use]
    pub fn render(&self) -> String {
        let mut rendered = format!("Task: {}\n", self.task_title.trim());
        if !self.excerpts.is_empty() {
            rendered.push_str("\nContext:\n");
            for excerpt in &self.excerpts {
                rendered.push_str("- ");
                rendered.push_str(excerpt.trim());
                rendered.push('\n');
            }
        }
        rendered
    }
}

/// One model call.
///
/// No `Eq`: it carries an `f32` temperature and an optional cancellation flag,
/// neither of which has a meaningful total equality.
#[derive(Debug, Clone)]
pub struct LlmRequest {
    /// Caller-supplied identifier, echoed in the response and used in logs.
    ///
    /// Never a secret: the gateway does not derive it from a key.
    pub request_id: String,
    pub provider: ProviderId,
    pub model: String,
    pub system_prompt: String,
    pub user_input: String,
    pub context_package: ContextPackage,
    pub max_output_tokens: u32,
    /// Only passed on when the adapter's provider supports it.
    pub temperature: Option<f32>,
    pub limits: GatewayLimits,
    /// Cooperative cancellation: when this flips, the call stops at the next
    /// checkpoint.
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// Largest accepted user input, in bytes.
pub const MAX_USER_INPUT_BYTES: usize = 16 * 1024;
/// Largest accepted system prompt, in bytes.
pub const MAX_SYSTEM_PROMPT_BYTES: usize = 8 * 1024;
/// Largest accepted caller request id, in bytes.
pub const MAX_REQUEST_ID_BYTES: usize = 128;

impl LlmRequest {
    /// Validate before any network activity.
    ///
    /// Empty or oversized inputs are refused here rather than after a round
    /// trip, so a malformed call never reaches a provider.
    ///
    /// # Errors
    /// Returns [`LlmError::InvalidRequest`] describing the first problem.
    pub fn validate(&self) -> Result<(), LlmError> {
        if self.request_id.trim().is_empty() {
            return Err(LlmError::InvalidRequest("request_id is empty".to_owned()));
        }
        if self.request_id.len() > MAX_REQUEST_ID_BYTES {
            return Err(LlmError::InvalidRequest("request_id is too long".to_owned()));
        }
        if self.model.trim().is_empty() {
            return Err(LlmError::InvalidRequest("model is empty".to_owned()));
        }
        if self.system_prompt.len() > MAX_SYSTEM_PROMPT_BYTES {
            return Err(LlmError::InvalidRequest(
                "system_prompt is too long".to_owned(),
            ));
        }
        if self.user_input.trim().is_empty() {
            return Err(LlmError::InvalidRequest("user_input is empty".to_owned()));
        }
        if self.user_input.len() > MAX_USER_INPUT_BYTES {
            return Err(LlmError::InvalidRequest("user_input is too long".to_owned()));
        }
        Ok(())
    }
}

/* -------------------------------------------------------------------------- */
/*  Response                                                                 */
/* -------------------------------------------------------------------------- */

/// Why generation stopped, normalised across providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// The model finished on its own.
    Stop,
    /// The model hit the output limit; the content is incomplete.
    Length,
    /// The provider refused to answer.
    Refusal,
    /// Anything the adapter could not map.
    Other(String),
}

/// A successful, normalised answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmResponse {
    pub provider: ProviderId,
    pub provider_model: String,
    pub content: String,
    pub finish_reason: FinishReason,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub request_id: String,
    pub latency_ms: u64,
}

impl LlmResponse {
    /// True when the content arrived whole.
    ///
    /// A `Length` finish means the text was cut off at the token cap, which the
    /// runtime must present as partial rather than complete.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        matches!(self.finish_reason, FinishReason::Length)
    }

    /// True when the provider explicitly refused.
    #[must_use]
    pub fn is_refusal(&self) -> bool {
        matches!(self.finish_reason, FinishReason::Refusal)
    }

    /// True when there is no usable content at all.
    #[must_use]
    pub fn is_empty_content(&self) -> bool {
        self.content.trim().is_empty()
    }
}

/* -------------------------------------------------------------------------- */
/*  Errors                                                                   */
/* -------------------------------------------------------------------------- */

/// Why a call did not produce a usable response.
///
/// Every variant is safe to log: none carries a key, a header or a raw response
/// body. Provider text is reduced to a short, bounded, redacted excerpt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmError {
    /// The request was malformed before any network activity.
    InvalidRequest(String),
    /// No credential backend is configured for this provider.
    NoCredential,
    /// The credential backend failed to produce a key.
    CredentialUnavailable(String),
    /// The provider is not configured, disabled, or its endpoint is unacceptable.
    ProviderUnavailable(String),
    /// The connection never opened.
    ConnectTimeout,
    /// The request as a whole exceeded its budget.
    RequestTimeout,
    /// The caller cancelled.
    Cancelled,
    /// The response body exceeded the accepted size.
    ResponseTooLarge,
    /// The response was not the JSON shape the adapter expected.
    MalformedResponse(String),
    /// The provider answered with a non-success status.
    ///
    /// `status` is the HTTP status; `detail` is a bounded, redacted excerpt of
    /// the provider's own error text.
    ProviderError { status: u16, detail: String },
    /// A transport failure that is not a timeout.
    Transport(String),
}

impl LlmError {
    /// Stable machine token, safe for logs and UI.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "invalid_request",
            Self::NoCredential => "no_credential",
            Self::CredentialUnavailable(_) => "credential_unavailable",
            Self::ProviderUnavailable(_) => "provider_unavailable",
            Self::ConnectTimeout => "connect_timeout",
            Self::RequestTimeout => "request_timeout",
            Self::Cancelled => "cancelled",
            Self::ResponseTooLarge => "response_too_large",
            Self::MalformedResponse(_) => "malformed_response",
            Self::ProviderError { .. } => "provider_error",
            Self::Transport(_) => "transport_error",
        }
    }

    /// True when retrying the same request could plausibly succeed.
    ///
    /// A missing key, a bad request or a cancellation is never retried.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::ConnectTimeout | Self::RequestTimeout | Self::Transport(_) => true,
            Self::ProviderError { status, .. } => {
                // 4xx means the request itself is wrong; 429 and 5xx may pass.
                *status == 429 || (500..600).contains(status)
            }
            _ => false,
        }
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(detail) => write!(formatter, "invalid request: {detail}"),
            Self::NoCredential => write!(formatter, "no credential configured"),
            Self::CredentialUnavailable(detail) => {
                write!(formatter, "credential unavailable: {detail}")
            }
            Self::ProviderUnavailable(detail) => {
                write!(formatter, "provider unavailable: {detail}")
            }
            Self::ConnectTimeout => write!(formatter, "connect timed out"),
            Self::RequestTimeout => write!(formatter, "request timed out"),
            Self::Cancelled => write!(formatter, "cancelled"),
            Self::ResponseTooLarge => write!(formatter, "response exceeded the size limit"),
            Self::MalformedResponse(detail) => write!(formatter, "malformed response: {detail}"),
            Self::ProviderError { status, detail } => {
                write!(formatter, "provider returned {status}: {detail}")
            }
            Self::Transport(detail) => write!(formatter, "transport error: {detail}"),
        }
    }
}

impl std::error::Error for LlmError {}

/* -------------------------------------------------------------------------- */
/*  Redaction helpers                                                        */
/* -------------------------------------------------------------------------- */

/// Shorten a string to `max` bytes on a char boundary.
#[must_use]
pub fn truncate_on_char_boundary(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }
    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// Produce a bounded, redacted excerpt of provider-controlled text.
///
/// Any long run of key-shaped characters is masked, so an inadvertently echoed
/// credential cannot survive into a log line or an error surfaced to the UI.
#[must_use]
pub fn redact_excerpt(raw: &str) -> String {
    const MAX: usize = 200;
    let mut masked = String::with_capacity(raw.len().min(MAX));
    let mut run = 0_usize;
    for character in raw.chars() {
        if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
            run += 1;
            if run > 24 {
                // Collapse the tail of a suspicious run once.
                continue;
            }
        } else {
            run = 0;
        }
        masked.push(if character.is_control() { ' ' } else { character });
    }
    let collapsed = masked.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_on_char_boundary(&collapsed, MAX)
}

/* -------------------------------------------------------------------------- */
/*  Transport seam                                                           */
/* -------------------------------------------------------------------------- */

/// What one adapter needs from the transport.
///
/// Splitting this out keeps every adapter testable without a socket, and keeps
/// the "no real network in tests" rule structural rather than a convention.
pub trait HttpTransport: Send + Sync {
    /// Perform one HTTPS request and return the status and body.
    ///
    /// # Errors
    /// Returns [`LlmError`] for timeouts, size violations and transport faults.
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        limits: &GatewayLimits,
        cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<HttpReply, LlmError>;
}

/// A transport response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: Vec<u8>,
}

/* -------------------------------------------------------------------------- */
/*  Gateway                                                                  */
/* -------------------------------------------------------------------------- */

/// Routes a request to exactly one configured adapter and normalises the reply.
pub struct LlmGateway {
    configs: Vec<ProviderConfig>,
    credentials: Box<dyn CredentialProvider>,
    transport: Box<dyn HttpTransport>,
}

impl LlmGateway {
    /// Build a gateway.
    ///
    /// Defaults to [`NoCredential`], so a gateway constructed without an
    /// explicit credential backend cannot send anything.
    #[must_use]
    pub fn new(configs: Vec<ProviderConfig>, transport: Box<dyn HttpTransport>) -> Self {
        Self {
            configs,
            credentials: Box::new(NoCredential),
            transport,
        }
    }

    /// Install a credential backend.
    #[must_use]
    pub fn with_credentials(mut self, credentials: Box<dyn CredentialProvider>) -> Self {
        self.credentials = credentials;
        self
    }

    /// The configured entry for one provider, if any.
    #[must_use]
    pub fn config_for(&self, provider: ProviderId) -> Option<&ProviderConfig> {
        self.configs
            .iter()
            .find(|config| config.provider == provider)
    }

    /// Providers that are configured AND enabled AND have an acceptable endpoint.
    #[must_use]
    pub fn available_providers(&self) -> Vec<ProviderId> {
        self.configs
            .iter()
            .filter(|config| config.enabled && config.endpoint_is_acceptable())
            .map(|config| config.provider)
            .collect()
    }

    /// Send one request.
    ///
    /// The provider is chosen by `request.provider` and nothing else: there is
    /// no load balancing and no silent switch to a different model. A retry
    /// repeats the *same* provider and model.
    ///
    /// # Errors
    /// Returns [`LlmError`] with a stable [`LlmError::code`]. Provider text in
    /// the error is bounded and redacted.
    pub fn complete(&self, request: &LlmRequest) -> Result<LlmResponse, LlmError> {
        request.validate()?;
        let limits = request.limits.sanitised();

        let config = self.config_for(request.provider).ok_or_else(|| {
            LlmError::ProviderUnavailable(format!(
                "{} is not configured",
                request.provider.as_str()
            ))
        })?;
        if !config.enabled {
            return Err(LlmError::ProviderUnavailable(format!(
                "{} is disabled",
                request.provider.as_str()
            )));
        }
        if !config.endpoint_is_acceptable() {
            return Err(LlmError::ProviderUnavailable(format!(
                "{} endpoint is not acceptable",
                request.provider.as_str()
            )));
        }
        // The request names the model; a mismatch with configuration is a bug in
        // the caller, not something to paper over by silently using the other.
        if request.model != config.model {
            return Err(LlmError::InvalidRequest(format!(
                "model {} is not the configured model for {}",
                request.model,
                config.provider.as_str()
            )));
        }

        let started = Instant::now();
        let mut attempt = 0_u32;
        loop {
            if cancelled(request) {
                return Err(LlmError::Cancelled);
            }
            let outcome = self.attempt(request, config, &limits, started);
            match outcome {
                Ok(mut response) => {
                    response.latency_ms = elapsed_ms(started);
                    return Ok(response);
                }
                Err(error) => {
                    if attempt >= limits.max_retries || !error.is_retryable() {
                        return Err(error);
                    }
                    attempt += 1;
                    let backoff = limits.retry_backoff.saturating_mul(1 << (attempt - 1));
                    if !sleep_cancellable(backoff, request) {
                        return Err(LlmError::Cancelled);
                    }
                }
            }
        }
    }

    fn attempt(
        &self,
        request: &LlmRequest,
        config: &ProviderConfig,
        limits: &GatewayLimits,
        started: Instant,
    ) -> Result<LlmResponse, LlmError> {
        // A key is resolved per attempt and dropped when this call returns.
        let key = match request.provider {
            // A local model server has no notion of an API key.
            ProviderId::Ollama => None,
            _ => Some(self.credentials.resolve(request.provider)?),
        };

        let prepared = adapter::prepare(config, request, limits, key.as_ref())?;

        if started.elapsed() > limits.request_timeout {
            return Err(LlmError::RequestTimeout);
        }

        let reply = self.transport.post_json(
            &prepared.url,
            &prepared.headers,
            &prepared.body,
            limits,
            request.cancel.as_ref(),
        )?;

        if started.elapsed() > limits.request_timeout {
            return Err(LlmError::RequestTimeout);
        }

        // P1-3A-7B: a response that arrived while the user was cancelling is
        // discarded, not committed.
        //
        // The call could not be interrupted (see the transport note), so this is
        // the last point at which cancellation can still win. Returning the text
        // here would tell the user the request succeeded after they asked it to
        // stop, and would produce a delivery for a run they cancelled.
        if cancelled(request) {
            return Err(LlmError::Cancelled);
        }

        adapter::interpret(config, request, reply)
    }
}

fn cancelled(request: &LlmRequest) -> bool {
    request
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
}

/// Sleep, but wake early when the caller cancels.
///
/// Returns `false` when the cancellation flag was observed.
fn sleep_cancellable(duration: Duration, request: &LlmRequest) -> bool {
    let step = Duration::from_millis(25);
    let mut slept = Duration::ZERO;
    while slept < duration {
        if cancelled(request) {
            return false;
        }
        let chunk = step.min(duration - slept);
        std::thread::sleep(chunk);
        slept += chunk;
    }
    !cancelled(request)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Parse a provider's `usage` object without assuming it is present.
#[must_use]
pub fn read_usage(value: Option<&Value>) -> (Option<u32>, Option<u32>) {
    let Some(usage) = value else {
        return (None, None);
    };
    let read = |name: &str| {
        usage
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|count| u32::try_from(count).ok())
    };
    (read("prompt_tokens"), read("completion_tokens"))
}
