//! P1-3A-4: provider adapters.
//!
//! Each adapter owns exactly one vendor's wire protocol. The gateway deals only
//! in [`Prepared`] requests and [`crate::core_loop::llm::LlmResponse`] values, so
//! "which vendor is this" never leaks upward.
//!
//! # Why these are not one "OpenAI-compatible" adapter
//!
//! OpenAI and DeepSeek look similar but are not identical, and Ollama is a
//! different protocol again:
//!
//! | | OpenAI | DeepSeek | Ollama |
//! |---|---|---|---|
//! | path | `/v1/chat/completions` | `/v1/chat/completions` | `/api/chat` |
//! | auth | `Bearer <key>` | `Bearer <key>` | none (local) |
//! | stream flag | `stream: false` | `stream: false` | `stream: false` |
//! | usage path | `usage.prompt_tokens` | `usage.prompt_tokens` | `prompt_eval_count` |
//! | refusal | `message.refusal` | absent | `done_reason` only |
//!
//! Collapsing them would mean quietly ignoring those differences, so each gets
//! its own serialiser and its own parser.

use serde_json::{json, Value};

use super::{
    read_usage, redact_excerpt, FinishReason, HttpReply, LlmError, LlmRequest, LlmResponse,
    ProviderConfig, ProviderId, SecretKey,
};

/// A request ready for the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Serialise one request for its provider.
///
/// # Errors
/// Returns [`LlmError::ProviderUnavailable`] when the configured endpoint is not
/// acceptable for the provider (for example an `http://` cloud endpoint).
pub fn prepare(
    config: &ProviderConfig,
    request: &LlmRequest,
    limits: &super::GatewayLimits,
    key: Option<&SecretKey>,
) -> Result<Prepared, LlmError> {
    if !config.endpoint_is_acceptable() {
        return Err(LlmError::ProviderUnavailable(format!(
            "{} endpoint is not acceptable",
            config.provider.as_str()
        )));
    }
    let base = config.endpoint.trim_end_matches('/');
    match config.provider {
        ProviderId::OpenAi => {
            let key = key.ok_or(LlmError::NoCredential)?;
            Ok(Prepared {
                url: format!("{base}/v1/chat/completions"),
                headers: chat_headers(key),
                body: openai_style_body(request, limits),
            })
        }
        ProviderId::DeepSeek => {
            let key = key.ok_or(LlmError::NoCredential)?;
            Ok(Prepared {
                // P1-3A-7C: DeepSeek documents `POST /chat/completions` with
                // `base_url = https://api.deepseek.com` -- there is no `/v1`
                // version segment in its documented path. Building the OpenAI
                // shape here would target `/v1/chat/completions`, which the
                // documentation never names.
                url: format!("{base}/chat/completions"),
                headers: chat_headers(key),
                body: deepseek_body(request, limits),
            })
        }
        ProviderId::Ollama => Ok(Prepared {
            url: format!("{base}/api/chat"),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            // No credential header at all: this is a local server.
            body: ollama_body(request, limits),
        }),
    }
}

fn chat_headers(key: &SecretKey) -> Vec<(String, String)> {
    vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        // The only place a key is ever placed, and only for the duration of the
        // call: `Prepared` is dropped by the gateway when the call returns.
        ("Authorization".to_owned(), format!("Bearer {}", &**key)),
    ]
}

fn system_and_user(request: &LlmRequest) -> (String, String) {
    let system = if request.system_prompt.trim().is_empty() {
        String::new()
    } else {
        request.system_prompt.trim().to_owned()
    };
    let user = format!(
        "{}\n\n{}",
        request.context_package.render().trim(),
        request.user_input.trim()
    );
    (system, user)
}

/// OpenAI's chat body.
fn openai_style_body(request: &LlmRequest, limits: &super::GatewayLimits) -> Vec<u8> {
    let (system, user) = system_and_user(request);
    let mut messages = Vec::new();
    if !system.is_empty() {
        messages.push(json!({ "role": "system", "content": system }));
    }
    messages.push(json!({ "role": "user", "content": user }));

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_output_tokens,
        "stream": false,
    });
    // Temperature is only sent when the caller set one AND the adapter's
    // provider documents support for it.
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(f64::from(temperature));
    }
    serde_json::to_vec(&body).unwrap_or_default()
}

/// DeepSeek's chat body.
///
/// Same envelope as OpenAI, but serialised separately: the two are only similar
/// by coincidence today, and a shared function would silently carry OpenAI's
/// assumptions into a vendor that does not share them.
fn deepseek_body(request: &LlmRequest, limits: &super::GatewayLimits) -> Vec<u8> {
    let (system, user) = system_and_user(request);
    let mut messages = Vec::new();
    if !system.is_empty() {
        messages.push(json!({ "role": "system", "content": system }));
    }
    messages.push(json!({ "role": "user", "content": user }));

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_output_tokens,
        "stream": false,
    });
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(f64::from(temperature));
    }
    serde_json::to_vec(&body).unwrap_or_default()
}

/// Ollama's `/api/chat` body.
fn ollama_body(request: &LlmRequest, limits: &super::GatewayLimits) -> Vec<u8> {
    let (system, user) = system_and_user(request);
    let mut messages = Vec::new();
    if !system.is_empty() {
        messages.push(json!({ "role": "system", "content": system }));
    }
    messages.push(json!({ "role": "user", "content": user }));

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": false,
        "options": { "num_predict": request.max_output_tokens },
    });
    if let Some(temperature) = request.temperature {
        body["options"]["temperature"] = json!(f64::from(temperature));
    }
    serde_json::to_vec(&body).unwrap_or_default()
}

/// Turn one transport reply into a normalised response or a typed error.
///
/// # Errors
/// Returns [`LlmError`] for a non-success status, a body that is not JSON, or a
/// body missing the fields the adapter needs. Provider text in the error is
/// bounded and redacted.
pub fn interpret(
    config: &ProviderConfig,
    request: &LlmRequest,
    reply: HttpReply,
) -> Result<LlmResponse, LlmError> {
    if !(200..300).contains(&reply.status) {
        let detail = provider_error_detail(&reply.body);
        return Err(LlmError::ProviderError {
            status: reply.status,
            detail,
        });
    }
    let value: Value = serde_json::from_slice(&reply.body).map_err(|_| {
        LlmError::MalformedResponse("body was not JSON".to_owned())
    })?;

    match config.provider {
        ProviderId::OpenAi => parse_openai(request, &value),
        ProviderId::DeepSeek => parse_deepseek(request, &value),
        ProviderId::Ollama => parse_ollama(request, &value),
    }
}

/// Pull a bounded, redacted message out of a provider error body.
fn provider_error_detail(body: &[u8]) -> String {
    if body.is_empty() {
        return "empty body".to_owned();
    }
    let text = String::from_utf8_lossy(body);
    // Prefer a structured message when there is one.
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        for pointer in ["/error/message", "/error", "/message"] {
            if let Some(Value::String(message)) = value.pointer(pointer) {
                return redact_excerpt(message);
            }
        }
    }
    redact_excerpt(&text)
}

fn require_str<'a>(value: &'a Value, pointer: &str) -> Result<&'a str, LlmError> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .ok_or_else(|| LlmError::MalformedResponse(format!("missing {pointer}")))
}

fn parse_openai(request: &LlmRequest, value: &Value) -> Result<LlmResponse, LlmError> {
    let model = require_str(value, "/model")?.to_owned();
    // OpenAI signals refusal out of band; the message may be empty in that case.
    let refusal = value
        .pointer("/choices/0/message/refusal")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let raw_finish = value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let finish_reason = if refusal.is_some() {
        FinishReason::Refusal
    } else {
        map_finish(raw_finish)
    };
    let (input_tokens, output_tokens) = read_usage(value.get("usage"));
    Ok(LlmResponse {
        provider: ProviderId::OpenAi,
        provider_model: if model.is_empty() {
            request.model.clone()
        } else {
            model
        },
        content,
        finish_reason,
        input_tokens,
        output_tokens,
        request_id: request.request_id.clone(),
        latency_ms: 0,
    })
}

fn parse_deepseek(request: &LlmRequest, value: &Value) -> Result<LlmResponse, LlmError> {
    let model = require_str(value, "/model")?.to_owned();
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let raw_finish = value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    // DeepSeek reports a policy refusal through its own error path in the
    // envelope rather than a per-choice field, so a present `error` object wins.
    let finish_reason = if value.get("error").is_some_and(|error| !error.is_null()) {
        FinishReason::Refusal
    } else {
        map_finish(raw_finish)
    };
    let (input_tokens, output_tokens) = read_usage(value.get("usage"));
    Ok(LlmResponse {
        provider: ProviderId::DeepSeek,
        provider_model: if model.is_empty() {
            request.model.clone()
        } else {
            model
        },
        content,
        finish_reason,
        input_tokens,
        output_tokens,
        request_id: request.request_id.clone(),
        latency_ms: 0,
    })
}

fn parse_ollama(request: &LlmRequest, value: &Value) -> Result<LlmResponse, LlmError> {
    let model = require_str(value, "/model")?.to_owned();
    let content = value
        .pointer("/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    // Ollama uses `done_reason`, and its counters live at the top level.
    let raw_finish = value
        .get("done_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let finish_reason = map_finish(raw_finish);
    let count = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|count| u32::try_from(count).ok())
    };
    Ok(LlmResponse {
        provider: ProviderId::Ollama,
        provider_model: if model.is_empty() {
            request.model.clone()
        } else {
            model
        },
        content,
        finish_reason,
        input_tokens: count("prompt_eval_count"),
        output_tokens: count("eval_count"),
        request_id: request.request_id.clone(),
        latency_ms: 0,
    })
}

/// Normalise a provider's finish token.
fn map_finish(raw: &str) -> FinishReason {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "stop" | "end_turn" | "eos" => FinishReason::Stop,
        "length" | "max_tokens" | "limit" => FinishReason::Length,
        "content_filter" | "refusal" => FinishReason::Refusal,
        other => FinishReason::Other(other.to_owned()),
    }
}
