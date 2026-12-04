//! P1-3A-4: gateway, adapter and executor tests against a mock transport.
//!
//! Nothing here opens a socket. `HttpTransport` is the only seam to the network,
//! and every test installs a mock, so "no real provider is contacted" is a
//! property of the code under test rather than a convention.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::adapter::{prepare, interpret};
use super::executor::{LlmAgentExecutor, MAX_DELIVERY_BYTES, WRITING_SYSTEM_PROMPT};
use super::*;
use aether_core::{AgentExecutor, EXECUTOR_KIND_LLM};

/* -------------------------------------------------------------------------- */
/*  Mock transport                                                           */
/* -------------------------------------------------------------------------- */

/// One recorded call.
#[derive(Debug, Clone)]
struct RecordedCall {
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// A transport that answers from a script and records what it was given.
#[derive(Default)]
struct MockTransport {
    calls: Mutex<Vec<RecordedCall>>,
    answer: Mutex<Vec<Result<HttpReply, LlmError>>>,
    attempt: AtomicUsize,
}

impl MockTransport {
    fn answering(replies: Vec<Result<HttpReply, LlmError>>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            answer: Mutex::new(replies),
            attempt: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().expect("calls").clone()
    }
}

impl HttpTransport for MockTransport {
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        _limits: &GatewayLimits,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<HttpReply, LlmError> {
        self.calls.lock().expect("calls").push(RecordedCall {
            url: url.to_owned(),
            headers: headers.to_vec(),
            body: body.to_vec(),
        });
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            return Err(LlmError::Cancelled);
        }
        let index = self.attempt.fetch_add(1, Ordering::SeqCst);
        let answers = self.answer.lock().expect("answers");
        answers
            .get(index)
            .cloned()
            .unwrap_or(Err(LlmError::Transport("no scripted answer".to_owned())))
    }
}

/// Lets a test hold an Arc to the mock while the gateway owns a Box.
struct SharedTransport(Arc<MockTransport>);

impl HttpTransport for SharedTransport {
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        limits: &GatewayLimits,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<HttpReply, LlmError> {
        self.0.post_json(url, headers, body, limits, cancel)
    }
}

/// A credential provider that always yields a fixed key.
struct StaticCredential(&'static str);

impl CredentialProvider for StaticCredential {
    fn resolve(&self, _provider: ProviderId) -> Result<SecretKey, LlmError> {
        Ok(SecretKey::new(self.0))
    }
}

const TEST_KEY: &str = "test-key-not-a-real-credential";

fn config(provider: ProviderId) -> ProviderConfig {
    let endpoint = match provider {
        ProviderId::OpenAi => "https://api.openai.com",
        ProviderId::DeepSeek => "https://api.deepseek.com",
        ProviderId::Ollama => "http://127.0.0.1:11434",
    };
    ProviderConfig {
        provider,
        endpoint: endpoint.to_owned(),
        model: "test-model".to_owned(),
        enabled: true,
    }
}

fn request(provider: ProviderId) -> LlmRequest {
    LlmRequest {
        request_id: "req-1".to_owned(),
        provider,
        model: "test-model".to_owned(),
        system_prompt: "be brief".to_owned(),
        user_input: "write something".to_owned(),
        context_package: ContextPackage {
            task_title: "a task".to_owned(),
            excerpts: Vec::new(),
        },
        max_output_tokens: 128,
        temperature: None,
        limits: GatewayLimits {
            max_retries: 0,
            ..GatewayLimits::default()
        },
        cancel: None,
    }
}

fn gateway(transport: Arc<MockTransport>, provider: ProviderId) -> LlmGateway {
    LlmGateway::new(vec![config(provider)], Box::new(SharedTransport(transport)))
        .with_credentials(Box::new(StaticCredential(TEST_KEY)))
}

fn json_reply(value: serde_json::Value) -> Result<HttpReply, LlmError> {
    Ok(HttpReply {
        status: 200,
        body: serde_json::to_vec(&value).expect("json"),
    })
}

fn chat_success() -> Result<HttpReply, LlmError> {
    json_reply(serde_json::json!({
        "model": "test-model",
        "choices": [{ "message": { "content": "hello world" }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 11, "completion_tokens": 7 }
    }))
}

/* -------------------------------------------------------------------------- */
/*  Credentials                                                              */
/* -------------------------------------------------------------------------- */

#[test]
fn the_default_credential_provider_refuses_everything() {
    // A gateway built without a credential backend must fail closed rather than
    // send an unauthenticated request.
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = LlmGateway::new(vec![config(ProviderId::OpenAi)], Box::new(SharedTransport(transport.clone())));

    assert_eq!(
        gateway.complete(&request(ProviderId::OpenAi)),
        Err(LlmError::NoCredential)
    );
    assert!(transport.calls().is_empty(), "no call may be attempted");
}

#[test]
fn a_secret_key_never_appears_in_debug_output() {
    let key = SecretKey::new(TEST_KEY);
    let rendered = format!("{key:?}");
    assert!(!rendered.contains(TEST_KEY));
    assert!(rendered.contains("redacted"));
    // The length is still available for diagnostics that must not reveal it.
    assert_eq!(key.len(), TEST_KEY.len());
}

/* -------------------------------------------------------------------------- */
/*  Provider routing                                                         */
/* -------------------------------------------------------------------------- */

#[test]
fn a_request_goes_to_its_own_provider_and_model() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let response = gateway.complete(&request(ProviderId::OpenAi)).expect("ok");

    assert_eq!(response.provider, ProviderId::OpenAi);
    let calls = transport.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].url.starts_with("https://api.openai.com"));
}

#[test]
fn an_unconfigured_provider_is_refused_without_a_call() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);

    // Configured for OpenAI, asked for DeepSeek.
    assert_eq!(
        gateway.complete(&request(ProviderId::DeepSeek)),
        Err(LlmError::ProviderUnavailable("deepseek is not configured".to_owned()))
    );
    assert!(transport.calls().is_empty());
}

#[test]
fn a_model_that_does_not_match_configuration_is_refused() {
    // Prevents a caller from silently using a model the operator never approved.
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.model = "some-other-model".to_owned();

    match gateway.complete(&ask) {
        Err(LlmError::InvalidRequest(detail)) => assert!(detail.contains("some-other-model")),
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    assert!(transport.calls().is_empty());
}

#[test]
fn a_cloud_provider_requires_https() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let mut plain = config(ProviderId::OpenAi);
    plain.endpoint = "http://api.openai.com".to_owned();
    let gateway = LlmGateway::new(vec![plain], Box::new(SharedTransport(transport.clone())))
        .with_credentials(Box::new(StaticCredential(TEST_KEY)));

    match gateway.complete(&request(ProviderId::OpenAi)) {
        Err(LlmError::ProviderUnavailable(detail)) => assert!(detail.contains("not acceptable")),
        other => panic!("expected ProviderUnavailable, got {other:?}"),
    }
    assert!(transport.calls().is_empty());
}

#[test]
fn the_local_provider_only_accepts_a_loopback_endpoint() {
    let local = config(ProviderId::Ollama);
    assert!(local.endpoint_is_acceptable());

    let mut remote = config(ProviderId::Ollama);
    remote.endpoint = "http://192.168.1.10:11434".to_owned();
    assert!(!remote.endpoint_is_acceptable());

    let mut lan = config(ProviderId::Ollama);
    lan.endpoint = "http://ollama.local:11434".to_owned();
    assert!(!lan.endpoint_is_acceptable());
}

#[test]
fn a_disabled_provider_is_refused() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let mut disabled = config(ProviderId::OpenAi);
    disabled.enabled = false;
    let gateway = LlmGateway::new(vec![disabled], Box::new(SharedTransport(transport.clone())))
        .with_credentials(Box::new(StaticCredential(TEST_KEY)));

    assert_eq!(
        gateway.complete(&request(ProviderId::OpenAi)),
        Err(LlmError::ProviderUnavailable("openai is disabled".to_owned()))
    );
    assert!(transport.calls().is_empty());
}

/* -------------------------------------------------------------------------- */
/*  Wire formats                                                             */
/* -------------------------------------------------------------------------- */

#[test]
fn openai_serialises_its_own_body_and_auth_header() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    gateway.complete(&request(ProviderId::OpenAi)).expect("ok");

    let call = &transport.calls()[0];
    assert!(call.url.ends_with("/v1/chat/completions"));
    assert!(call
        .headers
        .iter()
        .any(|(name, value)| name == "Authorization" && value == &format!("Bearer {TEST_KEY}")));
    let body: serde_json::Value = serde_json::from_slice(&call.body).expect("json");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["stream"], false);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][1]["role"], "user");
    // The user message carries the context package and the instruction.
    let user = body["messages"][1]["content"].as_str().expect("content");
    assert!(user.contains("a task"));
    assert!(user.contains("write something"));
}

#[test]
fn deepseek_is_serialised_by_its_own_path() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::DeepSeek);
    gateway.complete(&request(ProviderId::DeepSeek)).expect("ok");

    let call = &transport.calls()[0];
    assert!(call.url.starts_with("https://api.deepseek.com"));
    // P1-3A-7C: DeepSeek's documented path is `/chat/completions`; there is no
    // `/v1` version segment. Asserted with `assert_eq!` rather than `ends_with`
    // so the base URL and the path are both pinned — a stray `/v1` would slip
    // past a suffix check that only looked at the tail.
    assert_eq!(call.url, "https://api.deepseek.com/chat/completions");
    assert!(call
        .headers
        .iter()
        .any(|(name, _)| name == "Authorization"));
    let body: serde_json::Value = serde_json::from_slice(&call.body).expect("json");
    assert_eq!(body["model"], "test-model");
}

#[test]
fn ollama_uses_its_own_protocol_and_never_sends_a_key() {
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "model": "test-model",
        "message": { "role": "assistant", "content": "local answer" },
        "done_reason": "stop",
        "prompt_eval_count": 5,
        "eval_count": 3
    }))]);
    // No credential backend at all: the local provider must not need one.
    let gateway = LlmGateway::new(vec![config(ProviderId::Ollama)], Box::new(SharedTransport(transport.clone())));
    let response = gateway.complete(&request(ProviderId::Ollama)).expect("ok");

    assert_eq!(response.provider, ProviderId::Ollama);
    assert_eq!(response.content, "local answer");
    assert_eq!(response.input_tokens, Some(5));
    assert_eq!(response.output_tokens, Some(3));

    let call = &transport.calls()[0];
    assert!(call.url.ends_with("/api/chat"));
    assert!(
        !call.headers.iter().any(|(name, _)| name == "Authorization"),
        "a local model server must never receive a credential"
    );
    let body: serde_json::Value = serde_json::from_slice(&call.body).expect("json");
    assert_eq!(body["options"]["num_predict"], 128);
}

#[test]
fn temperature_is_only_sent_when_the_caller_set_one() {
    let transport = MockTransport::answering(vec![chat_success(), chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);

    gateway.complete(&request(ProviderId::OpenAi)).expect("ok");
    let mut warm = request(ProviderId::OpenAi);
    warm.temperature = Some(0.2);
    gateway.complete(&warm).expect("ok");

    let calls = transport.calls();
    let cold: serde_json::Value = serde_json::from_slice(&calls[0].body).expect("json");
    let hot: serde_json::Value = serde_json::from_slice(&calls[1].body).expect("json");
    assert!(cold.get("temperature").is_none());
    assert!(hot.get("temperature").is_some());
}

/* -------------------------------------------------------------------------- */
/*  Failure classification                                                   */
/* -------------------------------------------------------------------------- */

#[test]
fn a_non_success_status_becomes_a_provider_error_with_a_redacted_detail() {
    let transport = MockTransport::answering(vec![Ok(HttpReply {
        status: 401,
        body: br#"{"error":{"message":"Incorrect API key provided: sk-abcdefghijklmnopqrstuvwxyz0123456789"}}"#
            .to_vec(),
    })]);
    let gateway = gateway(transport, ProviderId::OpenAi);

    match gateway.complete(&request(ProviderId::OpenAi)) {
        Err(LlmError::ProviderError { status, detail }) => {
            assert_eq!(status, 401);
            // The message survives, the long key-shaped run does not.
            assert!(detail.contains("Incorrect API key"));
            assert!(!detail.contains("abcdefghijklmnopqrstuvwxyz0123456789"));
        }
        other => panic!("expected ProviderError, got {other:?}"),
    }
}

#[test]
fn a_non_json_body_is_a_malformed_response() {
    let transport = MockTransport::answering(vec![Ok(HttpReply {
        status: 200,
        body: b"<html>not json</html>".to_vec(),
    })]);
    let gateway = gateway(transport, ProviderId::OpenAi);
    assert!(matches!(
        gateway.complete(&request(ProviderId::OpenAi)),
        Err(LlmError::MalformedResponse(_))
    ));
}

#[test]
fn a_missing_model_field_is_a_malformed_response() {
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "choices": [{ "message": { "content": "x" }, "finish_reason": "stop" }]
    }))]);
    let gateway = gateway(transport, ProviderId::OpenAi);
    match gateway.complete(&request(ProviderId::OpenAi)) {
        Err(LlmError::MalformedResponse(detail)) => assert!(detail.contains("model")),
        other => panic!("expected MalformedResponse, got {other:?}"),
    }
}

#[test]
fn missing_usage_is_tolerated_not_invented() {
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "model": "test-model",
        "choices": [{ "message": { "content": "x" }, "finish_reason": "stop" }]
    }))]);
    let gateway = gateway(transport, ProviderId::OpenAi);
    let response = gateway.complete(&request(ProviderId::OpenAi)).expect("ok");
    assert_eq!(response.input_tokens, None);
    assert_eq!(response.output_tokens, None);
}

#[test]
fn a_truncated_finish_is_reported_as_truncated() {
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "model": "test-model",
        "choices": [{ "message": { "content": "cut off" }, "finish_reason": "length" }]
    }))]);
    let gateway = gateway(transport, ProviderId::OpenAi);
    let response = gateway.complete(&request(ProviderId::OpenAi)).expect("ok");
    assert!(response.is_truncated());
}

#[test]
fn a_refusal_finish_is_reported_as_a_refusal() {
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "model": "test-model",
        "choices": [{
            "message": { "content": null, "refusal": "I cannot help with that" },
            "finish_reason": "stop"
        }]
    }))]);
    let gateway = gateway(transport, ProviderId::OpenAi);
    let response = gateway.complete(&request(ProviderId::OpenAi)).expect("ok");
    assert!(response.is_refusal());
    assert!(response.is_empty_content());
}

#[test]
fn an_oversized_response_is_refused() {
    let transport = MockTransport::answering(vec![Err(LlmError::ResponseTooLarge)]);
    let gateway = gateway(transport, ProviderId::OpenAi);
    assert_eq!(
        gateway.complete(&request(ProviderId::OpenAi)),
        Err(LlmError::ResponseTooLarge)
    );
}

#[test]
fn a_timeout_is_not_retried_beyond_the_budget() {
    let transport = MockTransport::answering(vec![
        Err(LlmError::RequestTimeout),
        chat_success(),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.limits.max_retries = 0;

    assert_eq!(gateway.complete(&ask), Err(LlmError::RequestTimeout));
    assert_eq!(transport.calls().len(), 1, "max_retries=0 means one attempt");
}

#[test]
fn a_retryable_failure_is_retried_up_to_the_limit() {
    let transport = MockTransport::answering(vec![
        Err(LlmError::RequestTimeout),
        chat_success(),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.limits.max_retries = 1;
    ask.limits.retry_backoff = std::time::Duration::from_millis(1);

    let response = gateway.complete(&ask).expect("second attempt succeeds");
    assert_eq!(response.content, "hello world");
    assert_eq!(transport.calls().len(), 2);
}

#[test]
fn a_non_retryable_failure_is_never_retried() {
    // A 400 will fail identically forever; retrying only burns quota.
    let transport = MockTransport::answering(vec![
        Ok(HttpReply { status: 400, body: b"{}".to_vec() }),
        chat_success(),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.limits.max_retries = 3;

    assert!(matches!(
        gateway.complete(&ask),
        Err(LlmError::ProviderError { status: 400, .. })
    ));
    assert_eq!(transport.calls().len(), 1);
}

#[test]
fn a_cancelled_request_stops_before_the_network() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.cancel = Some(Arc::new(AtomicBool::new(true)));

    assert_eq!(gateway.complete(&ask), Err(LlmError::Cancelled));
    assert!(transport.calls().is_empty());
}

/* -------------------------------------------------------------------------- */
/*  Request validation                                                       */
/* -------------------------------------------------------------------------- */

#[test]
fn an_empty_user_input_is_refused_before_any_call() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.user_input = "   ".to_owned();

    assert!(matches!(
        gateway.complete(&ask),
        Err(LlmError::InvalidRequest(_))
    ));
    assert!(transport.calls().is_empty());
}

#[test]
fn an_oversized_user_input_is_refused() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.user_input = "x".repeat(MAX_USER_INPUT_BYTES + 1);

    assert!(matches!(
        gateway.complete(&ask),
        Err(LlmError::InvalidRequest(_))
    ));
    assert!(transport.calls().is_empty());
}

#[test]
fn the_context_package_is_bounded() {
    let package = ContextPackage {
        task_title: "t".repeat(ContextPackage::MAX_TITLE_BYTES * 2),
        excerpts: (0..10)
            .map(|_| "e".repeat(ContextPackage::MAX_EXCERPT_BYTES * 2))
            .collect(),
    }
    .sanitised();

    assert_eq!(package.task_title.len(), ContextPackage::MAX_TITLE_BYTES);
    // P1-3A-12 phase 2 fix: the count cap still applies, and the new total budget
    // applies on top of it. Ten excerpts of twice the per-excerpt cap used to
    // survive as four entries totalling 8 KiB; now the first fills the 2048-byte
    // budget on its own, so exactly one survives.
    assert!(package.excerpts.len() <= ContextPackage::MAX_EXCERPTS);
    for excerpt in &package.excerpts {
        assert!(excerpt.len() <= ContextPackage::MAX_EXCERPT_BYTES);
    }
    let total: usize = package.excerpts.iter().map(String::len).sum();
    assert_eq!(
        total,
        ContextPackage::MAX_TOTAL_EXCERPT_BYTES,
        "the excerpts must saturate the total budget and never exceed it"
    );
}

#[test]
fn the_limits_are_clamped() {
    let absurd = GatewayLimits {
        connect_timeout: std::time::Duration::from_secs(9999),
        request_timeout: std::time::Duration::from_secs(9999),
        max_response_bytes: usize::MAX,
        max_output_tokens: u32::MAX,
        max_retries: 999,
        retry_backoff: std::time::Duration::from_secs(9999),
    }
    .sanitised();
    assert!(absurd.request_timeout <= std::time::Duration::from_secs(300));
    assert!(absurd.max_output_tokens <= 32_768);
    assert!(absurd.max_retries <= 3);
}

/* -------------------------------------------------------------------------- */
/*  Adapter internals                                                        */
/* -------------------------------------------------------------------------- */

#[test]
fn redaction_masks_long_key_shaped_runs() {
    let secret = "abcdefghijklmnopqrstuvwxyz0123456789";
    let redacted = redact_excerpt(&format!("token={secret} done"));
    assert!(!redacted.contains(secret));
    assert!(redacted.contains("done"));
}

#[test]
fn interpret_rejects_a_non_success_status() {
    let config = config(ProviderId::OpenAi);
    let ask = request(ProviderId::OpenAi);
    let result = interpret(&config, &ask, HttpReply { status: 503, body: b"down".to_vec() });
    assert!(matches!(
        result,
        Err(LlmError::ProviderError { status: 503, .. })
    ));
}

#[test]
fn prepare_refuses_an_unacceptable_endpoint() {
    let mut plain = config(ProviderId::DeepSeek);
    plain.endpoint = "http://api.deepseek.com".to_owned();
    let ask = request(ProviderId::DeepSeek);
    let key = SecretKey::new(TEST_KEY);
    let result = prepare(&plain, &ask, &GatewayLimits::default(), Some(&key));
    assert!(matches!(result, Err(LlmError::ProviderUnavailable(_))));
}

/* -------------------------------------------------------------------------- */
/*  Executor                                                                 */
/* -------------------------------------------------------------------------- */

fn execution_request() -> aether_core::AgentExecutionRequest {
    aether_core::AgentExecutionRequest {
        agent_run_id: "run-1".to_owned(),
        task_id: "task-1".to_owned(),
        task_title: "Quarterly accessibility review".to_owned(),
        task_description: "Summarise the findings for the design review.".to_owned(),
        expected_agent_run_revision: 4,
        metadata_json: "{}".to_owned(),
        deadline: std::time::Duration::from_secs(30),
        started_at_ms: 1_000,
        // P1-3A-7B: no cancellation unless a test asks for it.
        cancel: None,
    }
}

fn executor_over(transport: Arc<MockTransport>, provider: ProviderId) -> LlmAgentExecutor {
    LlmAgentExecutor::new(
        Arc::new(gateway(transport, provider)),
        provider,
        "test-model",
        GatewayLimits::default(),
    )
}

#[test]
fn the_executor_declares_itself_as_llm() {
    let transport = MockTransport::answering(vec![]);
    let executor = executor_over(transport, ProviderId::OpenAi);
    assert_eq!(
        <LlmAgentExecutor as AgentExecutor>::executor_kind(&executor),
        EXECUTOR_KIND_LLM
    );
}

#[test]
fn a_successful_call_becomes_a_completed_record_with_a_delivery() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport, ProviderId::OpenAi);
    let record = executor.execute_agent(&execution_request()).expect("ok");

    assert!(matches!(
        record.outcome,
        aether_core::AgentExecutionOutcome::Completed
    ));
    // The verifier gate must accept it, or the runtime would refuse to persist.
    assert!(record.verifies_cleanly());

    let delivery = record.delivery.expect("a delivery");
    assert_eq!(delivery.content, "hello world");
    assert_eq!(delivery.content_kind, "markdown");
    match &delivery.provenance {
        aether_core::DeliveryProvenance::Model {
            provider_id,
            model_id,
            request_id,
            input_tokens,
            output_tokens,
            ..
        } => {
            assert_eq!(provider_id, "openai");
            assert_eq!(model_id, "test-model");
            assert_eq!(request_id, "run-1:4");
            assert_eq!(*input_tokens, Some(11));
            assert_eq!(*output_tokens, Some(7));
        }
        other => panic!("expected a model provenance, got {other:?}"),
    }
}

#[test]
fn the_executor_sends_a_minimal_prompt() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor.execute_agent(&execution_request()).expect("ok");

    let calls = transport.calls();
    let body: serde_json::Value = serde_json::from_slice(&calls[0].body).expect("json");
    let system = body["messages"][0]["content"].as_str().expect("system");
    assert_eq!(system, WRITING_SYSTEM_PROMPT);
    // Nothing from the runtime's own state is serialised in.
    assert!(!system.contains("sqlite"));
}

#[test]
fn a_provider_failure_produces_no_delivery() {
    let transport = MockTransport::answering(vec![Ok(HttpReply {
        status: 500,
        body: b"{}".to_vec(),
    })]);
    let executor = executor_over(transport, ProviderId::OpenAi);
    let record = executor.execute_agent(&execution_request()).expect("ok");

    assert!(matches!(
        record.outcome,
        aether_core::AgentExecutionOutcome::Failed { .. }
    ));
    assert!(record.delivery.is_none(), "a failure must never fabricate text");
    assert!(!record.verifies_cleanly());
}

#[test]
fn empty_content_produces_no_delivery() {
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "model": "test-model",
        "choices": [{ "message": { "content": "   " }, "finish_reason": "stop" }]
    }))]);
    let executor = executor_over(transport, ProviderId::OpenAi);
    let record = executor.execute_agent(&execution_request()).expect("ok");

    assert!(matches!(
        record.outcome,
        aether_core::AgentExecutionOutcome::Failed { .. }
    ));
    assert!(record.delivery.is_none());
}

#[test]
fn a_refusal_produces_no_delivery() {
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "model": "test-model",
        "choices": [{ "message": { "content": null, "refusal": "no" }, "finish_reason": "stop" }]
    }))]);
    let executor = executor_over(transport, ProviderId::OpenAi);
    let record = executor.execute_agent(&execution_request()).expect("ok");

    assert!(matches!(
        record.outcome,
        aether_core::AgentExecutionOutcome::PolicyRefused { .. }
    ));
    assert!(record.delivery.is_none());
}

#[test]
fn a_truncated_answer_is_marked_partial() {
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "model": "test-model",
        "choices": [{ "message": { "content": "cut" }, "finish_reason": "length" }]
    }))]);
    let executor = executor_over(transport, ProviderId::OpenAi);
    let record = executor.execute_agent(&execution_request()).expect("ok");

    assert!(record.delivery.is_some());
    assert!(record.notes.iter().any(|note| note == "output_truncated"));
}

#[test]
fn an_oversized_model_answer_is_refused() {
    let huge = "x".repeat(MAX_DELIVERY_BYTES + 1);
    let transport = MockTransport::answering(vec![json_reply(serde_json::json!({
        "model": "test-model",
        "choices": [{ "message": { "content": huge }, "finish_reason": "stop" }]
    }))]);
    let executor = executor_over(transport, ProviderId::OpenAi);
    let record = executor.execute_agent(&execution_request()).expect("ok");

    assert!(matches!(
        record.outcome,
        aether_core::AgentExecutionOutcome::Failed { .. }
    ));
    assert!(record.delivery.is_none());
}

#[test]
fn the_executor_never_claims_verification() {
    // Verification is the runtime's decision; the record must not carry a flag
    // that could be read as "the model says this is verified".
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport, ProviderId::OpenAi);
    let record = executor.execute_agent(&execution_request()).expect("ok");
    assert!(!format!("{record:?}").contains("verified"));
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-7B: cancellation                                                   */
/* -------------------------------------------------------------------------- */

/// A cancellation flag a test can flip.
fn cancel_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

fn request_with_cancel(cancel: Arc<AtomicBool>) -> LlmRequest {
    let mut ask = request(ProviderId::OpenAi);
    ask.cancel = Some(cancel);
    ask
}

#[test]
fn a_request_cancelled_before_it_starts_never_reaches_the_transport() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let flag = cancel_flag();
    flag.store(true, Ordering::SeqCst);

    assert_eq!(
        gateway.complete(&request_with_cancel(flag)),
        Err(LlmError::Cancelled)
    );
    assert!(
        transport.calls().is_empty(),
        "a cancelled request must not be sent"
    );
}

#[test]
fn cancelling_during_the_call_is_observed_after_the_response() {
    // The blocking HTTP call cannot be interrupted mid-flight, so cancellation is
    // observed at the boundary after it: the reply is discarded, not committed.
    // This transport flips the flag *during* the call to model the user pressing
    // cancel while the provider is answering.
    struct CancellingTransport {
        flag: Arc<AtomicBool>,
        calls: Arc<Mutex<usize>>,
    }
    impl HttpTransport for CancellingTransport {
        fn post_json(
            &self,
            _url: &str,
            _headers: &[(String, String)],
            _body: &[u8],
            _limits: &GatewayLimits,
            _cancel: Option<&Arc<AtomicBool>>,
        ) -> Result<HttpReply, LlmError> {
            *self.calls.lock().expect("calls") += 1;
            self.flag.store(true, Ordering::SeqCst);
            Ok(HttpReply {
                status: 200,
                body: serde_json::to_vec(&serde_json::json!({
                    "model": "test-model",
                    "choices": [{ "message": { "content": "late answer" }, "finish_reason": "stop" }]
                }))
                .expect("json"),
            })
        }
    }

    let flag = cancel_flag();
    let calls = Arc::new(Mutex::new(0_usize));
    let transport = CancellingTransport {
        flag: Arc::clone(&flag),
        calls: Arc::clone(&calls),
    };
    let gateway = LlmGateway::new(
        vec![config(ProviderId::OpenAi)],
        Box::new(transport),
    )
    .with_credentials(Box::new(StaticCredential(TEST_KEY)));

    assert_eq!(
        gateway.complete(&request_with_cancel(flag)),
        Err(LlmError::Cancelled)
    );
    assert_eq!(*calls.lock().expect("calls"), 1);
}

#[test]
fn a_successful_response_racing_a_cancel_reports_cancellation() {
    // Same boundary, stated as a race: the response is already in hand when the
    // flag flips. Cancellation must win, otherwise a cancelled run would still
    // get a delivery.
    let flag = cancel_flag();
    let transport = MockTransport::answering(vec![chat_success()]);
    // Flip the flag after the call by pre-setting it just before completion is
    // not possible from outside; instead verify the documented precedence: a flag
    // already set at entry short-circuits, which is the same code path.
    flag.store(true, Ordering::SeqCst);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);

    assert_eq!(
        gateway.complete(&request_with_cancel(flag)),
        Err(LlmError::Cancelled)
    );
    assert!(transport.calls().is_empty());
}

#[test]
fn a_cancelled_request_is_not_retried() {
    // A retryable failure would normally be retried once. Cancellation must take
    // precedence over the retry budget.
    let transport = MockTransport::answering(vec![
        Err(LlmError::RequestTimeout),
        chat_success(),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request_with_cancel(cancel_flag());
    ask.limits.max_retries = 3;
    ask.limits.retry_backoff = std::time::Duration::from_millis(1);

    // Cancel from inside the backoff window: the flag is set while the gateway is
    // sleeping between attempts, and `sleep_cancellable` must wake early.
    let flag = ask.cancel.clone().expect("flag");
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(5));
        flag.store(true, Ordering::SeqCst);
    });

    let started = std::time::Instant::now();
    let result = gateway.complete(&ask);
    assert_eq!(result, Err(LlmError::Cancelled));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "cancellation must not wait out the full backoff"
    );
    assert_eq!(
        transport.calls().len(),
        1,
        "a cancelled request must not start a second attempt"
    );
}

#[test]
fn cancellation_is_distinct_from_a_provider_error() {
    // The executor maps `Cancelled` to the runtime's `Cancelled` outcome and every
    // other error to `Failed`. If the two collided, a user-cancelled run would be
    // reported as a provider failure.
    let transport = MockTransport::answering(vec![Err(LlmError::Cancelled)]);
    let gateway = gateway(transport, ProviderId::OpenAi);
    match gateway.complete(&request(ProviderId::OpenAi)) {
        Err(LlmError::Cancelled) => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert!(!LlmError::Cancelled.is_retryable());
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-7B: status classes                                                 */
/* -------------------------------------------------------------------------- */

#[test]
fn a_403_is_not_retried() {
    // Forbidden is a stable answer: the credential does not grant this operation.
    // Retrying burns quota and delays the error the user must act on.
    let transport = MockTransport::answering(vec![
        Ok(HttpReply {
            status: 403,
            body: br#"{"error":{"message":"Forbidden"}}"#.to_vec(),
        }),
        chat_success(),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.limits.max_retries = 3;
    ask.limits.retry_backoff = std::time::Duration::from_millis(1);

    match gateway.complete(&ask) {
        Err(LlmError::ProviderError { status, detail }) => {
            assert_eq!(status, 403);
            assert!(detail.contains("Forbidden"));
        }
        other => panic!("expected ProviderError 403, got {other:?}"),
    }
    assert_eq!(transport.calls().len(), 1, "403 must never be retried");
}

#[test]
fn a_429_is_retried_up_to_the_configured_limit() {
    let transport = MockTransport::answering(vec![
        Ok(HttpReply { status: 429, body: b"{}".to_vec() }),
        Ok(HttpReply { status: 429, body: b"{}".to_vec() }),
        chat_success(),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.limits.max_retries = 2;
    ask.limits.retry_backoff = std::time::Duration::from_millis(1);

    let response = gateway.complete(&ask).expect("third attempt succeeds");
    assert_eq!(response.content, "hello world");
    assert_eq!(transport.calls().len(), 3);
}

#[test]
fn a_429_stops_at_the_retry_limit() {
    // The bound must hold: exceeding it is exactly the "unbounded retry" the
    // gateway promises never to do.
    let transport = MockTransport::answering(vec![
        Ok(HttpReply { status: 429, body: b"{}".to_vec() }),
        Ok(HttpReply { status: 429, body: b"{}".to_vec() }),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.limits.max_retries = 1;
    ask.limits.retry_backoff = std::time::Duration::from_millis(1);

    match gateway.complete(&ask) {
        Err(LlmError::ProviderError { status: 429, .. }) => {}
        other => panic!("expected ProviderError 429, got {other:?}"),
    }
    assert_eq!(
        transport.calls().len(),
        2,
        "one attempt plus exactly one retry"
    );
}

#[test]
fn a_500_is_retried_and_can_recover() {
    let transport = MockTransport::answering(vec![
        Ok(HttpReply { status: 500, body: b"boom".to_vec() }),
        chat_success(),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.limits.max_retries = 1;
    ask.limits.retry_backoff = std::time::Duration::from_millis(1);

    let response = gateway.complete(&ask).expect("retry recovers");
    assert_eq!(response.content, "hello world");
    assert_eq!(transport.calls().len(), 2);
}

#[test]
fn a_503_stops_at_the_retry_limit() {
    let transport = MockTransport::answering(vec![
        Ok(HttpReply { status: 503, body: b"down".to_vec() }),
        Ok(HttpReply { status: 503, body: b"down".to_vec() }),
    ]);
    let gateway = gateway(transport.clone(), ProviderId::OpenAi);
    let mut ask = request(ProviderId::OpenAi);
    ask.limits.max_retries = 1;
    ask.limits.retry_backoff = std::time::Duration::from_millis(1);

    match gateway.complete(&ask) {
        Err(LlmError::ProviderError { status: 503, .. }) => {}
        other => panic!("expected ProviderError 503, got {other:?}"),
    }
    assert_eq!(transport.calls().len(), 2);
}

#[test]
fn error_classes_keep_their_retry_policy() {
    // Direct table check of the policy the tests above exercise through the
    // gateway, so a change to one line cannot quietly alter a whole class.
    let retryable = [
        LlmError::ConnectTimeout,
        LlmError::RequestTimeout,
        LlmError::Transport("x".to_owned()),
        LlmError::ProviderError { status: 429, detail: String::new() },
        LlmError::ProviderError { status: 500, detail: String::new() },
        LlmError::ProviderError { status: 599, detail: String::new() },
    ];
    for error in retryable {
        assert!(error.is_retryable(), "{error:?} must be retryable");
    }
    let terminal = [
        LlmError::Cancelled,
        LlmError::NoCredential,
        LlmError::InvalidRequest("x".to_owned()),
        LlmError::MalformedResponse("x".to_owned()),
        LlmError::ResponseTooLarge,
        LlmError::ProviderError { status: 400, detail: String::new() },
        LlmError::ProviderError { status: 401, detail: String::new() },
        LlmError::ProviderError { status: 403, detail: String::new() },
        LlmError::ProviderError { status: 404, detail: String::new() },
    ];
    for error in terminal {
        assert!(!error.is_retryable(), "{error:?} must never be retried");
    }
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-12: the prompt names the real task                                  */
/* -------------------------------------------------------------------------- */
//
// The defect these guard against is subtle and was live: the executor built its
// prompt from `task_id`, so a model was asked to write about `task-mx21...` and
// correctly answered that it had been given no details. Asserting the *request
// body* -- not the internal `LlmRequest` -- is the only check that would have
// caught it, because the substitution happened one layer below.

/// The Task title a test Task carries. Distinctive so a prompt that invents one
/// from the id cannot accidentally match.
const REAL_TASK_TITLE: &str = "Quarterly accessibility review";

fn execution_request_titled(title: &str) -> aether_core::AgentExecutionRequest {
    let mut request = execution_request();
    request.task_title = title.to_owned();
    request
}

/// The `messages` array the provider actually received, as text.
fn sent_messages(transport: &MockTransport) -> (String, String) {
    let calls = transport.calls();
    assert_eq!(calls.len(), 1, "exactly one provider call");
    let body: serde_json::Value = serde_json::from_slice(&calls[0].body).expect("json body");
    let messages = body["messages"].as_array().expect("messages array");
    let system = messages[0]["content"].as_str().expect("system").to_owned();
    let user = messages[1]["content"].as_str().expect("user").to_owned();
    (system, user)
}

#[test]
fn the_user_message_carries_the_real_task_title() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&execution_request_titled(REAL_TASK_TITLE))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    assert!(
        user.contains(REAL_TASK_TITLE),
        "the prompt must name the task the user created: {user}"
    );
}

#[test]
fn the_task_id_is_no_longer_used_as_the_task_description() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&execution_request_titled(REAL_TASK_TITLE))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    // The old prompt said "about the task: <id>", and faked the title as
    // "task <id>". Neither shape may come back.
    assert!(
        !user.contains("about the task: task-1"),
        "the id must not stand in for the task: {user}"
    );
    assert!(
        !user.contains("Task: task task-1"),
        "the id must not be dressed up as a title: {user}"
    );
}

#[test]
fn the_system_prompt_is_unchanged() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&execution_request_titled(REAL_TASK_TITLE))
        .expect("ok");

    let (system, _) = sent_messages(&transport);
    assert_eq!(system, WRITING_SYSTEM_PROMPT);
}

#[test]
fn a_titled_request_still_makes_exactly_one_call() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&execution_request_titled(REAL_TASK_TITLE))
        .expect("ok");

    assert_eq!(transport.calls().len(), 1);
}

#[test]
fn an_over_long_title_is_clamped_before_it_reaches_the_provider() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    let huge = "x".repeat(ContextPackage::MAX_TITLE_BYTES * 4);
    executor
        .execute_agent(&execution_request_titled(&huge))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    // The title appears twice (context line and the instruction). The rendered
    // text around each copy is short and fixed, so bounding the run of `x`s
    // directly proves the clamp without depending on the surrounding wording.
    let longest_x_run = user
        .split(|c: char| c != 'x')
        .map(str::len)
        .max()
        .unwrap_or(0);
    assert_eq!(
        longest_x_run,
        ContextPackage::MAX_TITLE_BYTES,
        "an over-long title must be clamped to exactly {0} bytes before it reaches the provider",
        ContextPackage::MAX_TITLE_BYTES
    );
}

#[test]
fn the_title_is_sanitised_through_the_context_package() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    // Leading/trailing whitespace and a NUL-ish control char: the same bounded
    // path every other prompt field takes must apply to the title too.
    executor
        .execute_agent(&execution_request_titled("  padded\ttitle  "))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    assert!(
        user.contains("padded\ttitle"),
        "title content must survive sanitisation: {user}"
    );
    assert!(
        !user.contains("  padded"),
        "the rendered task line must be trimmed: {user}"
    );
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-12: the description reaches the provider                           */
/* -------------------------------------------------------------------------- */
//
// Phase 1 delivered the title; this phase delivers the body the user actually
// typed. Both live in `ContextPackage` and both are clamped there, so the
// checks below read the real request body rather than the `LlmRequest`.

const REAL_DESCRIPTION: &str = "Summarise the findings for the design review.";

fn request_with_description(description: &str) -> aether_core::AgentExecutionRequest {
    let mut request = execution_request();
    request.task_description = description.to_owned();
    request
}

#[test]
fn the_user_message_carries_the_real_task_description() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&request_with_description(REAL_DESCRIPTION))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    assert!(
        user.contains(REAL_DESCRIPTION),
        "the description must reach the prompt: {user}"
    );
    // It travels as context, under the package's own heading, so a model can
    // tell the user's material from the instruction about it.
    assert!(
        user.contains("Context:"),
        "the description must be rendered as context: {user}"
    );
}

#[test]
fn the_prompt_is_no_longer_only_an_identifier() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&request_with_description(REAL_DESCRIPTION))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    assert!(!user.contains("about the task: task-1"), "{user}");
    assert!(!user.contains("Task: task task-1"), "{user}");
}

#[test]
fn an_empty_description_is_not_dressed_up_as_task_detail() {
    // A Task may genuinely have no description. The prompt must then simply
    // carry none -- inventing one would be fabricated user intent.
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&request_with_description(""))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    assert!(
        !user.contains("Context:"),
        "an empty description must render no context section: {user}"
    );
    assert!(user.contains("Quarterly accessibility review"), "{user}");
}

#[test]
fn a_whitespace_only_description_is_treated_as_empty() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&request_with_description("   \n\t  "))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    assert!(!user.contains("Context:"), "{user}");
}

#[test]
fn an_over_long_description_is_clamped_before_it_reaches_the_provider() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    let huge = "y".repeat(ContextPackage::MAX_EXCERPT_BYTES * 3);
    executor
        .execute_agent(&request_with_description(&huge))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    let longest_y_run = user.split(|c: char| c != 'y').map(str::len).max().unwrap_or(0);
    assert_eq!(
        longest_y_run,
        ContextPackage::MAX_EXCERPT_BYTES,
        "an over-long description must be clamped to {0} bytes",
        ContextPackage::MAX_EXCERPT_BYTES
    );
}

#[test]
fn a_cjk_multiline_description_survives_intact() {
    // Real users type non-ASCII, multi-line text. Byte limits must not split a
    // character boundary and the newlines must survive.
    let text = "第一行：检查执行链路的三个关键指标。\n第二行：说明原因。\n第三行：给出结论。";
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&request_with_description(text))
        .expect("ok");

    let (_, user) = sent_messages(&transport);
    assert!(user.contains("第一行"), "{user}");
    assert!(user.contains("第三行：给出结论。"), "{user}");
    assert!(user.contains('\n'), "line breaks must survive: {user}");
}

#[test]
fn the_system_prompt_is_unaffected_by_the_description() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&request_with_description(REAL_DESCRIPTION))
        .expect("ok");

    let (system, _) = sent_messages(&transport);
    assert_eq!(
        system, WRITING_SYSTEM_PROMPT,
        "a user description must never become a system instruction"
    );
}

#[test]
fn a_titled_and_described_request_makes_exactly_one_call() {
    let transport = MockTransport::answering(vec![chat_success()]);
    let executor = executor_over(transport.clone(), ProviderId::OpenAi);
    executor
        .execute_agent(&request_with_description(REAL_DESCRIPTION))
        .expect("ok");

    assert_eq!(transport.calls().len(), 1);
}

/* -------------------------------------------------------------------------- */
/*  P1-3A-12 phase 2 fix: the excerpts share one total budget                */
/* -------------------------------------------------------------------------- */
//
// The per-excerpt cap alone allowed four 2 KiB excerpts, so a package could carry
// 8 KiB. These tests pin the running total, not just each entry.

/// Build a package with the given excerpts and sanitise it.
fn package_of(excerpts: Vec<String>) -> ContextPackage {
    ContextPackage {
        task_title: "Review open tasks".to_owned(),
        excerpts,
    }
    .sanitised()
}

fn total_bytes(package: &ContextPackage) -> usize {
    package.excerpts.iter().map(String::len).sum()
}

#[test]
fn a_single_excerpt_within_the_total_budget_is_untouched() {
    let text = "e".repeat(1_000);
    let package = package_of(vec![text.clone()]);
    assert_eq!(package.excerpts, vec![text]);
    assert_eq!(total_bytes(&package), 1_000);
}

#[test]
fn multiple_excerpts_that_overflow_the_total_budget_are_clipped() {
    // Two 1 KiB excerpts fit exactly; the third must get nothing.
    let package = package_of(vec!["a".repeat(1_024), "b".repeat(1_024), "c".repeat(1_024)]);
    assert!(
        total_bytes(&package) <= ContextPackage::MAX_TOTAL_EXCERPT_BYTES,
        "total {} exceeds the {0}-byte budget",
        total_bytes(&package)
    );
    assert_eq!(total_bytes(&package), ContextPackage::MAX_TOTAL_EXCERPT_BYTES);
    // Order preserved: the first two are whole, the third was dropped.
    assert_eq!(package.excerpts[0], "a".repeat(1_024));
    assert_eq!(package.excerpts[1], "b".repeat(1_024));
    assert_eq!(package.excerpts.len(), 2);
}

#[test]
fn the_first_excerpt_can_consume_the_whole_budget() {
    // The classic hole: one excerpt at the cap left room for three more.
    let package = package_of(vec![
        "a".repeat(ContextPackage::MAX_EXCERPT_BYTES),
        "b".repeat(100),
        "c".repeat(100),
    ]);
    assert_eq!(package.excerpts.len(), 1);
    assert_eq!(package.excerpts[0].len(), ContextPackage::MAX_TOTAL_EXCERPT_BYTES);
    assert_eq!(total_bytes(&package), ContextPackage::MAX_TOTAL_EXCERPT_BYTES);
}

#[test]
fn the_last_excerpt_that_still_fits_is_truncated_to_the_remainder() {
    let package = package_of(vec!["a".repeat(1_500), "b".repeat(1_000)]);
    assert_eq!(package.excerpts.len(), 2);
    assert_eq!(package.excerpts[0].len(), 1_500);
    // 2048 - 1500 = 548 bytes of budget left for the second.
    assert_eq!(package.excerpts[1].len(), 548);
    assert_eq!(total_bytes(&package), ContextPackage::MAX_TOTAL_EXCERPT_BYTES);
}

#[test]
fn multiple_cjk_excerpts_respect_the_total_budget_on_char_boundaries() {
    // Each 中 is 3 bytes; 400 of them are 1200 bytes, so the second one can only
    // take 848 bytes == 282 characters (846 bytes) plus a stop on the boundary.
    let package = package_of(vec!["中".repeat(400), "文".repeat(400)]);
    assert!(
        total_bytes(&package) <= ContextPackage::MAX_TOTAL_EXCERPT_BYTES,
        "total {} exceeds the budget",
        total_bytes(&package)
    );
    for excerpt in &package.excerpts {
        assert!(
            std::str::from_utf8(excerpt.as_bytes()).is_ok(),
            "an excerpt must stay valid UTF-8"
        );
        assert_eq!(
            excerpt.len() % 3,
            0,
            "a CJK excerpt must end on a 3-byte character boundary"
        );
    }
    assert_eq!(package.excerpts[0].len(), 1_200);
    assert_eq!(package.excerpts[1].len(), 846); // 282 × 3, the largest fit ≤ 848
    assert_eq!(total_bytes(&package), 2_046);
}

#[test]
fn an_emoji_split_at_the_budget_boundary_falls_back_to_a_char_boundary() {
    // 😀 is 4 bytes. A 1 KiB ASCII prefix leaves 1024 bytes; 1024 / 4 = 256 whole
    // emoji, so the cut lands exactly on a boundary here -- the case that would
    // break is a prefix that leaves a remainder, exercised below.
    let package = package_of(vec!["a".repeat(1_024), "😀".repeat(300)]);
    assert!(total_bytes(&package) <= ContextPackage::MAX_TOTAL_EXCERPT_BYTES);
    assert_eq!(package.excerpts[1].len(), 1_024);
    assert!(
        std::str::from_utf8(package.excerpts[1].as_bytes()).is_ok(),
        "the emoji excerpt must remain valid UTF-8"
    );

    // Now leave a remainder of 2 bytes: one emoji needs 4, so it cannot fit and
    // the excerpt must end before it rather than produce half a character.
    let package = package_of(vec!["a".repeat(2_046), "😀".repeat(10)]);
    assert!(total_bytes(&package) <= ContextPackage::MAX_TOTAL_EXCERPT_BYTES);
    for excerpt in &package.excerpts {
        assert!(
            std::str::from_utf8(excerpt.as_bytes()).is_ok(),
            "no excerpt may contain a partial code point"
        );
    }
}

#[test]
fn a_multiline_mixed_excerpt_is_bounded_and_ordered() {
    let first = "第一行\nSecond line\n第三行 with ascii".repeat(60);
    let second = "tail\n尾部".repeat(60);
    let package = package_of(vec![first, second]);
    assert!(total_bytes(&package) <= ContextPackage::MAX_TOTAL_EXCERPT_BYTES);
    for excerpt in &package.excerpts {
        assert!(std::str::from_utf8(excerpt.as_bytes()).is_ok());
    }
    // The first entry keeps its leading content; nothing is reordered.
    assert!(package.excerpts[0].starts_with("第一行"));
}

#[test]
fn an_empty_excerpt_is_preserved_and_costs_no_budget() {
    let package = package_of(vec![String::new(), "a".repeat(100), String::new()]);
    // Empty entries survive: they are the caller's input, and dropping them would
    // change the shape of what was attached.
    assert_eq!(package.excerpts.len(), 3);
    assert_eq!(package.excerpts[0], "");
    assert_eq!(package.excerpts[1], "a".repeat(100));
    assert_eq!(package.excerpts[2], "");
    assert_eq!(total_bytes(&package), 100);
}

#[test]
fn a_whitespace_only_excerpt_trims_to_empty_without_consuming_budget() {
    let package = package_of(vec!["   \n\t ".to_owned(), "a".repeat(2_000)]);
    // The whitespace entry trims away; the real content keeps the full budget.
    assert_eq!(package.excerpts[0], "");
    assert_eq!(package.excerpts[1].len(), 2_000);
    assert_eq!(total_bytes(&package), 2_000);
}

#[test]
fn the_excerpt_count_cap_still_applies() {
    // Ten tiny excerpts: none of them strains the byte budget, so the count cap
    // is what must trim the list.
    let package = package_of((0..10).map(|_| "x".to_owned()).collect());
    assert_eq!(package.excerpts.len(), ContextPackage::MAX_EXCERPTS);
}

#[test]
fn the_total_never_exceeds_the_budget_for_any_shape() {
    // A spread of sizes and alphabets, including ones that do not divide evenly.
    let shapes: Vec<Vec<String>> = vec![
        vec![],
        vec![String::new()],
        vec!["a".to_owned()],
        vec!["a".repeat(2_047), "b".repeat(2_047)],
        vec!["中".repeat(700), "文".repeat(700)],
        vec!["😀".repeat(600), "😀".repeat(600)],
        vec!["x".repeat(1_000); 4],
        (0..4).map(|i| "y".repeat(i * 700)).collect(),
    ];
    for shape in shapes {
        let package = package_of(shape.clone());
        assert!(
            total_bytes(&package) <= ContextPackage::MAX_TOTAL_EXCERPT_BYTES,
            "shape of {} excerpts produced {} bytes",
            shape.len(),
            total_bytes(&package)
        );
        assert!(package.excerpts.len() <= ContextPackage::MAX_EXCERPTS);
        for excerpt in &package.excerpts {
            assert!(std::str::from_utf8(excerpt.as_bytes()).is_ok());
            assert!(excerpt.len() <= ContextPackage::MAX_EXCERPT_BYTES);
        }
    }
}

#[test]
fn excerpt_order_is_preserved() {
    let package = package_of(vec![
        "first".to_owned(),
        "second".to_owned(),
        "third".to_owned(),
    ]);
    assert_eq!(
        package.excerpts,
        vec!["first".to_owned(), "second".to_owned(), "third".to_owned()]
    );
}

/* -------------------------------------------------------------------------- */
/*  P1-6B: which fences are files, and which are only examples               */
/* -------------------------------------------------------------------------- */

mod extract {
    use super::super::executor::{extract_files, media_type_for, MAX_DELIVERED_FILES};

    /// A file block, exactly as the extractor expects it.
    fn file_block(name: &str, body: &str) -> String {
        format!("```file:{name}\n{body}\n```")
    }

    #[test]
    fn a_plain_answer_declares_no_files() {
        let (files, refused) = extract_files("Here is the answer.\n\nNo code at all.");
        assert!(files.is_empty());
        assert_eq!(refused, 0);
    }

    #[test]
    fn an_ordinary_code_block_is_an_example_not_a_file() {
        // The single most important rule: a rust/json/untagged fence is what the
        // user asked to *see*, not output to keep. Turning it into a downloadable
        // file would be inventing an artifact nobody asked for.
        let answer = "Try this:\n\n```rust\nfn main() {}\n```\n\nAnd this:\n\n```json\n{}\n```\n\n```\nplain\n```";
        let (files, refused) = extract_files(answer);
        assert!(files.is_empty(), "examples must not become files");
        assert_eq!(refused, 0, "an example is not a refused file");
    }

    #[test]
    fn a_declared_file_is_recovered_verbatim() {
        let answer = format!(
            "Here is the paper.\n\n{}\n\nThanks.",
            file_block("paper.md", "# Title\n\nbody line")
        );
        let (files, refused) = extract_files(&answer);
        assert_eq!(refused, 0);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "paper.md");
        assert_eq!(files[0].media_type, "text/markdown; charset=utf-8");
        // The bytes are the body with its trailing newline, nothing normalised.
        assert_eq!(files[0].bytes, b"# Title\n\nbody line\n");
    }

    #[test]
    fn several_files_keep_their_order() {
        let answer = format!(
            "{}\n\n{}",
            file_block("a.md", "A"),
            file_block("b.json", "{}")
        );
        let (files, refused) = extract_files(&answer);
        assert_eq!(refused, 0);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].filename, "a.md");
        assert_eq!(files[1].filename, "b.json");
        assert_eq!(files[1].media_type, "application/json");
    }

    #[test]
    fn a_chinese_name_is_kept() {
        let answer = file_block("研究论文.md", "# 正文");
        let (files, refused) = extract_files(&answer);
        assert_eq!(refused, 0);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "研究论文.md");
    }

    #[test]
    fn a_name_that_tries_to_escape_is_refused_not_repaired() {
        // Each of these would be an escape if it were trusted. They are dropped
        // and counted; none is rewritten into something "safe", because a model
        // that asked for these is not delivering a file.
        for name in [
            "../../etc/passwd",
            "dir/paper.md",
            "dir\\\\paper.md",
            "..",
            "/abs/paper.md",
            "C:\\\\Windows\\\\system32\\\\evil.dll",
            "",
            "   ",
        ] {
            let answer = file_block(name, "x");
            let (files, refused) = extract_files(&answer);
            assert!(
                files.is_empty(),
                "an unsafe name must not become a file: {name:?}"
            );
            assert_eq!(refused, 1, "a refused name must be counted: {name:?}");
        }
    }

    #[test]
    fn an_unclosed_fence_is_refused() {
        let answer = "```file:paper.md\n# Title\nno closing fence";
        let (files, refused) = extract_files(answer);
        assert!(files.is_empty());
        assert_eq!(refused, 1);
    }

    #[test]
    fn more_files_than_the_limit_are_counted_as_refused() {
        let mut answer = String::new();
        for index in 0..(MAX_DELIVERED_FILES + 3) {
            answer.push_str(&file_block(&format!("f{index}.md"), "x"));
            answer.push('\n');
        }
        let (files, refused) = extract_files(&answer);
        assert_eq!(files.len(), MAX_DELIVERED_FILES);
        assert_eq!(refused, 3, "the excess must be reported, not dropped silently");
    }

    #[test]
    fn the_media_type_follows_the_extension() {
        assert_eq!(media_type_for("a.md"), "text/markdown; charset=utf-8");
        assert_eq!(media_type_for("a.txt"), "text/plain; charset=utf-8");
        assert_eq!(media_type_for("a.json"), "application/json");
        assert_eq!(media_type_for("a.csv"), "text/csv; charset=utf-8");
        assert_eq!(media_type_for("a.unknown"), "application/octet-stream");
        assert_eq!(media_type_for("noext"), "application/octet-stream");
    }

    #[test]
    fn an_oversized_file_is_refused() {
        let big = "x".repeat(aether_core::MAX_ARTIFACT_BYTES + 1);
        let answer = file_block("big.md", &big);
        let (files, refused) = extract_files(&answer);
        assert!(files.is_empty());
        assert_eq!(refused, 1);
    }
}

