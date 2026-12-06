//! P1-3A-4: the `ureq`-backed transport.
//!
//! One blocking HTTPS call, with the limits the gateway asked for. Nothing here
//! knows which provider it is talking to, what the key means, or what the body
//! says: it moves bytes and reports the status.
//!
//! # TLS
//!
//! `ureq` is built with its `tls` feature, which uses rustls and the platform
//! trust store. Certificate verification is never disabled and no builder here
//! offers a way to disable it, so a TLS failure surfaces as
//! [`LlmError::Transport`] rather than being smoothed over.
//!
//! # What cancellation can and cannot do (BATCH-3.1)
//!
//! `ureq` is a **blocking** client: once `send_bytes` is inside the socket read
//! there is no handle to close it from another thread. Cancellation is therefore
//! a set of checkpoints around the call, not an interrupt:
//!
//! | Point | Honoured |
//! | --- | --- |
//! | before the request is built | yes |
//! | after `send_bytes` returns | yes |
//! | before the body is read | yes |
//! | **while `send_bytes` is in flight** | **no** |
//!
//! The third row is what makes a slow *response* stoppable; the fourth is the
//! honest limit. An in-flight request runs to completion or to
//! `GatewayLimits::request_timeout`. What the caller gets is still safe: a
//! cancelled attempt never has its body read, never returns
//! `HttpReply`, and surfaces as [`LlmError::Cancelled`] -- so a late provider
//! response cannot become a success.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use super::{GatewayLimits, HttpReply, HttpTransport, LlmError};

/// The real transport.
#[derive(Debug, Default, Clone, Copy)]
pub struct UreqTransport;

impl UreqTransport {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl HttpTransport for UreqTransport {
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        limits: &GatewayLimits,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<HttpReply, LlmError> {
        if cancelled(cancel) {
            return Err(LlmError::Cancelled);
        }

        let agent = ureq::AgentBuilder::new()
            .timeout_connect(limits.connect_timeout)
            .timeout(limits.request_timeout)
            // Redirects would move the request to a host the configuration never
            // named; refuse them instead of following.
            .redirects(0)
            .build();

        let started = Instant::now();
        let mut request = agent.post(url);
        for (name, value) in headers {
            request = request.set(name, value);
        }

        let response = request.send_bytes(body);

        if cancelled(cancel) {
            return Err(LlmError::Cancelled);
        }

        let response = match response {
            Ok(response) => response,
            Err(ureq::Error::Status(status, response)) => {
                // ureq treats non-2xx as an error but still hands back the body;
                // the adapter needs it to classify the failure.
                let body = read_bounded(response, limits.max_response_bytes)?;
                return Ok(HttpReply { status, body });
            }
            Err(ureq::Error::Transport(error)) => {
                return Err(classify_transport(&error));
            }
        };

        if started.elapsed() > limits.request_timeout {
            return Err(LlmError::RequestTimeout);
        }

        let status = response.status();
        // BATCH-3.1 (H1): a response body can still be a long read (a slow or
        // dripping provider), so the cancellation signal is honoured once more
        // before the body is pulled in. Without this a cancelled attempt would
        // keep draining a response nobody wants.
        if cancelled(cancel) {
            return Err(LlmError::Cancelled);
        }
        let body = read_bounded(response, limits.max_response_bytes)?;
        Ok(HttpReply { status, body })
    }
}

/// Read at most `max` bytes, refusing anything larger.
///
/// Reading one byte past the limit is what tells us the body is too large; a
/// truncated body is never passed off as a complete one.
fn read_bounded(
    response: ureq::Response,
    max: usize,
) -> Result<Vec<u8>, LlmError> {
    let mut buffer = Vec::new();
    let mut reader = response.into_reader().take(u64::try_from(max + 1).unwrap_or(u64::MAX));
    reader
        .read_to_end(&mut buffer)
        .map_err(|error| LlmError::Transport(error.to_string()))?;
    if buffer.len() > max {
        return Err(LlmError::ResponseTooLarge);
    }
    Ok(buffer)
}

/// Map ureq's transport error onto the gateway vocabulary.
///
/// The message is reduced to a short, redacted excerpt: a transport error can
/// echo request context, and none of that belongs in a log line.
fn classify_transport(error: &ureq::Transport) -> LlmError {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        if lower.contains("connect") {
            LlmError::ConnectTimeout
        } else {
            LlmError::RequestTimeout
        }
    } else {
        LlmError::Transport(super::redact_excerpt(&text))
    }
}

fn cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
}
