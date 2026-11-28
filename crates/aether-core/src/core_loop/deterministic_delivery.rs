//! P1-3A-3-B1: a deterministic delivery provider for isolated verification.
//!
//! # What this is, and what it is NOT
//!
//! It produces a short article with a plain, repeatable body. There is no model
//! call, no prompt, no network request and no key: the text is a constant, and
//! the same request always yields byte-identical output.
//!
//! **This is not AI-generated content and every line says so.** The body opens
//! with an explicit marker so that no reader — human or test — can mistake this
//! for a model deliverable. `executor_kind` is `deterministic` and `model_id` is
//! never set, which the `agent_results` CHECK constraints enforce independently.
//!
//! # Why it exists
//!
//! The delivery pipeline (draft -> verification -> SQLite -> read back) has to be
//! provable end to end *before* any model is wired in. A deterministic provider
//! lets the storage, digest and restart behaviour be tested without a network,
//! without latency and without non-reproducible output.

/// The exact marker every deterministic body starts with.
pub const DETERMINISTIC_MARKER: &str =
    "[DETERMINISTIC TEST CONTENT — NOT AI GENERATED]";

/// Self-description of this provider, recorded in `provenance_json`.
pub const DETERMINISTIC_PROVIDER_ID: &str = "aether-deterministic-test-provider";

/// The delivery a provider proposes for one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedDelivery {
    /// `text`, `markdown` or `json`; matches the `content_kind` CHECK.
    pub content_kind: &'static str,
    /// The deliverable itself.
    pub content: String,
}

impl ProposedDelivery {
    /// The exact bytes a digest must be computed over.
    #[must_use]
    pub fn content_bytes(&self) -> &[u8] {
        self.content.as_bytes()
    }
}

/// Build the fixed short article for one task.
///
/// The task title is echoed so the text is traceable to its input, but it is
/// inserted as plain text: the body is never interpreted, and a hostile title
/// cannot become markup.
#[must_use]
pub fn deterministic_short_article(task_title: &str) -> ProposedDelivery {
    let title = sanitize_title(task_title);
    let content = format!(
        "{DETERMINISTIC_MARKER}\n\
         \n\
         # 离线测试文章\n\
         \n\
         题目：{title}\n\
         \n\
         这是一篇由确定性测试提供器生成的短文，用于验证结果交付链路：\n\
         生成、校验、持久化、读取与重启恢复。\n\
         \n\
         它不包含任何模型输出，也没有调用任何外部服务。\n\
         每个字节都由固定逻辑产生，因此同样的输入总是得到同样的正文。\n\
         \n\
         ## 本文能证明什么\n\
         \n\
         - 结果可以被持久化并完整读回。\n\
         - 正文的 SHA-256 摘要可以被独立重算。\n\
         - 应用重启后同一正文仍然可读。\n\
         \n\
         ## 本文不能证明什么\n\
         \n\
         - 它不证明存在任何语言模型能力。\n\
         - 它不代表产品可以生成真实文章。\n\
         \n\
         {DETERMINISTIC_MARKER}\n"
    );
    ProposedDelivery {
        content_kind: "markdown",
        content,
    }
}

/// Keep a title a single bounded line of plain text.
fn sanitize_title(task_title: &str) -> String {
    let cleaned: String = task_title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "(未命名任务)".to_owned();
    }
    trimmed.chars().take(120).collect()
}
