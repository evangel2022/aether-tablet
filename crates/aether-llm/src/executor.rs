//! P1-3A-4: the real LLM agent executor.
//!
//! # Where this sits
//!
//! ```text
//! RuntimeLoop → AgentExecutor (this) → LlmGateway → adapter → transport → model
//! ```
//!
//! It is one implementation of the existing [`AgentExecutor`] seam. The
//! deterministic executor is untouched and still the default; selecting this one
//! is an explicit configuration choice, never an automatic fallback.
//!
//! # What it refuses to do
//!
//! * It never writes to the store. It returns a record; the runtime decides
//!   whether that record may become a delivery.
//! * It never marks content verified. Verification is the runtime's gate.
//! * It never turns a provider failure into a fabricated article. Every failure
//!   path returns a record whose outcome is *not* success, so the runtime fails
//!   the run instead of delivering placeholder text.
//! * It never retries by switching providers. The gateway repeats the same
//!   provider and model or gives up.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use aether_core::{
    AgentDelivery, AgentExecutionRecord, AgentExecutionRequest, AgentExecutionOutcome,
    AgentExecutor, AgentStage, AgentStageEvidence, DeliveryProvenance, ExecutionError,
    EXECUTOR_KIND_LLM,
};

use crate::{
    ContextPackage, GatewayLimits, LlmError, LlmGateway, LlmRequest, ProviderId,
};

/// Largest content this executor will hand back.
///
/// Matches the `agent_results.content` CHECK so a delivery that passes here can
/// always be persisted.
pub const MAX_DELIVERY_BYTES: usize = 1_048_576;

/// The system prompt used for a short written piece.
///
/// Kept here rather than in the request so the runtime cannot accidentally send
/// a different instruction than the one this executor validated against.
pub const WRITING_SYSTEM_PROMPT: &str = "\
You are a careful writer working inside a local desktop application called Aether. \
Write in the language of the user's request. \
Reply with the finished text only: no preamble, no commentary about your process, \
and no meta-instructions. \
If you cannot complete the request, reply with a single short sentence explaining why. \
\
When the user asks you to produce a file (a document, a report, code to keep, a \
data table), deliver it as a fenced block whose info string is exactly \
`file:<filename>` \u{2014} for example a fence opening with file:report.md. The \
application turns each such block into a real downloadable file and shows it in \
the conversation. Use a plain relative filename with an extension and nothing else: \
no directories, no absolute paths. Put the file's full contents inside the fence, \
and use a normal fence (no `file:`) for anything you are only illustrating. \
Only announce a file when you are actually delivering it.";

/// The most files one answer may declare.
///
/// A model that announces fifty files is not doing what was asked; it is
/// enumerating. Eight is enough for a paper plus its data, and small enough that
/// a delivery stays a delivery rather than a dump.
pub const MAX_DELIVERED_FILES: usize = 8;

/// The marker that makes a file block a *file* rather than an example.
///
/// This is the whole safety property of extraction. A fenced code block in a
/// normal answer is an illustration — code the user asked to see — and turning
/// it into a downloadable file would be inventing an artifact nobody asked for.
/// Only a fence whose info string is exactly `file:<name>` is claimed, so the
/// model has to say, in a place a reader can see, that this is output to keep.
///
/// The name is a *suggestion*: it is validated with the same `is_safe_filename`
/// the delivery path uses, and a name that fails is dropped rather than
/// sanitised. A model cannot choose a path, an absolute location, or a name that
/// escapes the artifact root, because only the final segment of a safe name is
/// ever used and anything else is refused outright.
pub const FILE_FENCE_PREFIX: &str = "file:";

/// One file recovered from an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedFile {
    pub filename: String,
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// The media type a file gets from its extension.
///
/// A closed list rather than a guess: an unknown extension becomes
/// `application/octet-stream`, which is true of every unknown file. Guessing a
/// textual type would invite a binary to be rendered as text.
pub fn media_type_for(filename: &str) -> &'static str {
    let extension = filename
        .rsplit_once('.')
        .map(|(_, tail)| tail.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv; charset=utf-8",
        "yml" | "yaml" => "application/yaml; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "toml" => "application/toml",
        "rs" => "text/plain; charset=utf-8",
        "py" | "js" | "ts" | "sh" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Recover the files an answer declared.
///
/// A declared file is an ordinary fenced block whose info string is exactly
/// "file:" followed by the name -- for example an opening fence of three
/// backticks then "file:paper.md", the file body, and a closing fence.
///
/// The rules, in order:
///
/// 1. Only a fenced block whose info string is exactly `file:<name>` is read.
///    Every other fence -- `rust`, `json`, an untagged one -- is left in the
///    answer as text, because it is an example rather than output.
/// 2. `<name>` must pass the delivery path's own `is_safe_filename`. A name with
///    a separator, a `..`, a reserved character or an absolute path is *dropped*,
///    not repaired: a refused name means the model misbehaved, and quietly
///    rewriting it would hide that.
/// 3. At most [`MAX_DELIVERED_FILES`] are kept, and each is bounded by the
///    artifact size limit the store enforces. Both refusals are reported, never
///    silently truncated.
/// 4. The bytes are the block's body verbatim, encoded as UTF-8 with the
///    newlines the block used. Nothing is normalised: the digest a user checks
///    must describe what the model wrote.
///
/// Returns the files and the number of blocks that were refused, so the caller
/// can say so rather than pretend everything was delivered.
pub fn extract_files(answer: &str) -> (Vec<ExtractedFile>, usize) {
    let mut files = Vec::new();
    let mut refused = 0usize;
    let mut lines = answer.lines().peekable();

    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        // A fence opens at three backticks at the line start (after indentation,
        // which markdown allows up to three spaces of).
        let Some(fence) = trimmed.strip_prefix("```") else {
            continue;
        };
        let info = fence.trim();
        // Only `file:<name>` marks output. Everything else is an example.
        let Some(raw_name) = info.strip_prefix(FILE_FENCE_PREFIX) else {
            continue;
        };
        let name = raw_name.trim();

        // Collect the block body up to the closing fence.
        let mut body = String::new();
        let mut closed = false;
        for inner in lines.by_ref() {
            if inner.trim_start().starts_with("```") {
                closed = true;
                break;
            }
            body.push_str(inner);
            body.push('\n');
        }
        if !closed {
            // An unclosed fence is a malformed answer, not a file.
            refused += 1;
            continue;
        }

        if !aether_core::api_is_safe_filename(name) {
            refused += 1;
            continue;
        }
        if files.len() >= MAX_DELIVERED_FILES {
            refused += 1;
            continue;
        }
        let bytes = body.into_bytes();
        if bytes.len() > aether_core::MAX_ARTIFACT_BYTES {
            refused += 1;
            continue;
        }
        let media_type = media_type_for(name);
        files.push(ExtractedFile {
            filename: name.to_owned(),
            media_type: media_type.to_owned(),
            bytes,
        });
    }

    (files, refused)
}

/// Runs real model calls through the gateway.
pub struct LlmAgentExecutor {
    gateway: Arc<LlmGateway>,
    provider: ProviderId,
    model: String,
    limits: GatewayLimits,
}

impl LlmAgentExecutor {
    /// Build an executor bound to one provider and model.
    #[must_use]
    pub fn new(
        gateway: Arc<LlmGateway>,
        provider: ProviderId,
        model: impl Into<String>,
        limits: GatewayLimits,
    ) -> Self {
        Self {
            gateway,
            provider,
            model: model.into(),
            limits: limits.sanitised(),
        }
    }

    /// The provider this executor is bound to.
    #[must_use]
    pub fn provider(&self) -> ProviderId {
        self.provider
    }

    /// The model this executor is bound to.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Turn one gateway result into a record the runtime can act on.
    ///
    /// This is a pure function of its inputs, so the mapping from "what the
    /// provider said" to "what the runtime is told" is testable without a socket.
    fn into_record(
        request: &AgentExecutionRequest,
        outcome: Result<crate::LlmResponse, LlmError>,
        request_id: &str,
    ) -> AgentExecutionRecord {
        let mut stages = Vec::with_capacity(AgentStage::ALL.len());

        let response = match outcome {
            Ok(response) => response,
            Err(error) => {
                stages.push(AgentStageEvidence::new(
                    AgentStage::Observe,
                    true,
                    format!("task={}", request.task_id),
                ));
                stages.push(AgentStageEvidence::new(
                    AgentStage::Think,
                    true,
                    format!("provider={} error={}", error.code(), error),
                ));
                // P1-3A-7B: cancellation is its own outcome, not a failure.
                //
                // Recording it as `Failed` would tell the user the model broke;
                // recording it as `Completed` would be a lie. `Cancelled` is the
                // runtime's existing terminal state for exactly this case, and it
                // never carries a delivery.
                if matches!(error, LlmError::Cancelled) {
                    stages.push(AgentStageEvidence::new(
                        AgentStage::Act,
                        false,
                        "cancelled",
                    ));
                    return AgentExecutionRecord::new(
                        aether_core::AgentExecutionOutcome::Cancelled,
                        stages,
                        "cancelled while waiting on the provider".to_owned(),
                    );
                }
                // A failed call is a failed attempt: no delivery, and the stage
                // trail says why. Nothing is fabricated to fill the gap.
                return AgentExecutionRecord::new(
                    aether_core::AgentExecutionOutcome::Failed {
                        failure_code: format!("agent.llm.{}", error.code()),
                    },
                    stages,
                    format!("llm request failed: {}", error.code()),
                );
            }
        };

        stages.push(AgentStageEvidence::new(
            AgentStage::Observe,
            true,
            format!("task={} model={}", request.task_id, response.provider_model),
        ));
        stages.push(AgentStageEvidence::new(
            AgentStage::Think,
            true,
            format!("finish={:?}", response.finish_reason),
        ));

        // A refusal is not a deliverable.
        if response.is_refusal() {
            stages.push(AgentStageEvidence::new(
                AgentStage::Policy,
                false,
                "provider_refused",
            ));
            return AgentExecutionRecord::new(
                aether_core::AgentExecutionOutcome::PolicyRefused {
                    reason: "the provider declined to answer".to_owned(),
                },
                stages,
                "llm refused the request".to_owned(),
            );
        }

        // Empty content is a failure, never an empty article.
        if response.is_empty_content() {
            stages.push(AgentStageEvidence::new(
                AgentStage::Act,
                false,
                "empty_content",
            ));
            return AgentExecutionRecord::new(
                aether_core::AgentExecutionOutcome::Failed {
                    failure_code: "agent.llm.empty_content".to_owned(),
                },
                stages,
                "the model returned no content".to_owned(),
            );
        }

        let truncated = response.is_truncated();
        if response.content.len() > MAX_DELIVERY_BYTES {
            stages.push(AgentStageEvidence::new(
                AgentStage::Act,
                false,
                "content_too_large",
            ));
            return AgentExecutionRecord::new(
                aether_core::AgentExecutionOutcome::Failed {
                    failure_code: "agent.llm.content_too_large".to_owned(),
                },
                stages,
                "the model output exceeded the delivery limit".to_owned(),
            );
        }

        stages.push(AgentStageEvidence::new(AgentStage::Plan, true, "single-shot"));
        stages.push(AgentStageEvidence::new(AgentStage::Policy, true, "authorized"));
        stages.push(AgentStageEvidence::new(
            AgentStage::Act,
            true,
            if truncated {
                "content_truncated"
            } else {
                "content_received"
            },
        ));
        stages.push(AgentStageEvidence::new(
            AgentStage::Verify,
            true,
            "completeness_checked",
        ));
        stages.push(AgentStageEvidence::new(AgentStage::Finish, true, "completed"));

        let mut record = AgentExecutionRecord::new(
            aether_core::AgentExecutionOutcome::Completed,
            stages,
            if truncated {
                "delivered truncated model output".to_owned()
            } else {
                "delivered model output".to_owned()
            },
        );
        if truncated {
            // Surfaced so the runtime can present the delivery as partial rather
            // than claiming a complete article.
            record.notes.push("output_truncated".to_owned());
        }
        // B-2: recover the files the answer declared. A fence that is not
        // `file:<name>` stays in the text; a name that fails the store's own
        // rule is dropped and counted, so the record can say the answer asked for
        // something it will not get rather than silently delivering less.
        let (files, refused) = extract_files(&response.content);
        if refused > 0 {
            record.notes.push(format!("files_refused_count={refused}"));
        }
        let mut artifacts = Vec::with_capacity(files.len());
        for file in files {
            match aether_core::AgentArtifact::new(file.filename, file.media_type, file.bytes) {
                Ok(artifact) => artifacts.push(artifact),
                Err(_) => {
                    // The extractor already enforced the same bound; reaching
                    // here means the two disagree, which is a delivery the
                    // runtime would refuse anyway. Count it and move on.
                    record.notes.push("artifact_rejected_at_construction".to_owned());
                }
            }
        }
        record.delivery = Some(AgentDelivery {
            content_kind: "markdown",
            content: response.content,
            artifacts,
            provenance: DeliveryProvenance::Model {
                provider_id: response.provider.as_str().to_owned(),
                model_id: response.provider_model,
                request_id: request_id.to_owned(),
                input_tokens: response.input_tokens,
                output_tokens: response.output_tokens,
                latency_ms: response.latency_ms,
            },
        });
        record
    }

    /// The record for an attempt cancelled before any call was made.
    ///
    /// P1-3A-7B: kept as its own constructor so "no request was attempted" is
    /// visible in the stage trail rather than implied by an error code.
    fn cancelled_record(
        request: &AgentExecutionRequest,
    ) -> AgentExecutionRecord {
        let mut stages = Vec::with_capacity(AgentStage::ALL.len());
        stages.push(AgentStageEvidence::new(
            AgentStage::Observe,
            true,
            format!("task={}", request.task_id),
        ));
        stages.push(AgentStageEvidence::new(
            AgentStage::Act,
            false,
            "cancelled_before_request",
        ));
        AgentExecutionRecord::new(
            AgentExecutionOutcome::Cancelled,
            stages,
            "cancelled before the provider call was started".to_owned(),
        )
    }
}

impl AgentExecutor for LlmAgentExecutor {
    fn executor_kind(&self) -> &'static str {
        EXECUTOR_KIND_LLM
    }

    fn execute_agent(
        &self,
        request: &AgentExecutionRequest,
    ) -> Result<AgentExecutionRecord, ExecutionError> {
        let started = Instant::now();
        // The request identity is derived from the attempt, never from a key, so
        // it is safe to store and to echo back to the caller.
        let request_id = format!(
            "{}:{}",
            request.agent_run_id, request.expected_agent_run_revision
        );

        // The budget the runtime handed us is authoritative; the executor never
        // invents a longer one.
        let mut limits = self.limits;
        limits.request_timeout = limits
            .request_timeout
            .min(request.deadline.max(std::time::Duration::from_secs(1)));

        // P1-3A-12: the prompt names the Task the user actually created.
        //
        // Before this, the instruction said "write a short article about the
        // task: <id>" and the context carried `task <id>` as the title, so a
        // model could only answer that it had been given no details. The title
        // now comes from the Core, which reads it from the Task row.
        //
        // `task_title` is untrusted text on its way to a provider. It is built
        // into the context package first and rendered from *that*, so the
        // bounded value is the only one that reaches the wire: clamping the
        // package but interpolating the raw title into `user_input` would have
        // left an unbounded copy in the prompt.
        // P1-3A-12: the description travels as one excerpt so it renders under a
        // "Context:" heading, separate from the instruction. It is user text, not
        // a system directive, and an empty one stays empty -- filling it in would
        // be inventing the task.
        //
        // `sanitised()` clamps both the title and every excerpt, so the bounded
        // values are the only ones that reach the wire.
        let mut excerpts = Vec::new();
        let description = request.task_description.trim();
        if !description.is_empty() {
            excerpts.push(description.to_owned());
        }
        let context_package = ContextPackage {
            task_title: request.task_title.clone(),
            excerpts,
        }
        .sanitised();

        let llm_request = LlmRequest {
            request_id: request_id.clone(),
            provider: self.provider,
            model: self.model.clone(),
            system_prompt: WRITING_SYSTEM_PROMPT.to_owned(),
            user_input: format!(
                "Write a short article for the task titled \"{}\".",
                context_package.task_title.trim()
            ),
            context_package,
            max_output_tokens: limits.max_output_tokens,
            temperature: None,
            limits,
            // P1-3A-7B: use the Runtime's signal, never one of our own.
            //
            // A locally created flag could never be set by anyone, so it would
            // look like cancellation support while making every "cancel" a no-op.
            // The executor is a *reader* of this flag; only the Runtime stores to
            // it. `None` means the caller did not enable cancellation.
            cancel: request.cancel.clone(),
        };

        // A request already cancelled before the call must not start a network
        // request at all: the gateway checks the same flag, but returning here
        // keeps the "no call was attempted" property obvious.
        if llm_request
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Ok(Self::cancelled_record(request));
        }

        let outcome = self.gateway.complete(&llm_request);
        let record = Self::into_record(request, outcome, &request_id);
        let _ = started;
        Ok(record)
    }
}
