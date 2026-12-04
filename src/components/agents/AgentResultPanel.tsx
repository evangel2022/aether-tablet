/**
 * P1-3A-3-B4: render one AgentResult.
 *
 * # Why this renders Markdown by hand
 *
 * No Markdown dependency is installed and this change is not allowed to add one,
 * so the subset below is rendered straight into React elements. That is a
 * deliberate security choice as much as a practical one: text becomes React
 * children, never HTML. There is
 *
 *   - no `dangerouslySetInnerHTML` anywhere,
 *   - no raw HTML pass-through (a `<script>` in the content stays literal text),
 *   - no link that a document can turn into `javascript:` (only http/https are
 *     rendered as anchors; anything else is shown as plain text),
 *
 * so the worst a hostile delivery can do is look wrong.
 *
 * # What the UI must never claim
 *
 * `executor_kind` decides the source label. `deterministic` content is generated
 * by fixed logic, not a model, and is labelled as such. `run_status` is a
 * different fact from `result_status`: a run can be `completed` with nothing
 * delivered, and this panel renders that as "no result" rather than inventing an
 * article.
 */

import { useMemo } from 'react';
import { useI18n } from '@/i18n';
import type { AgentResultSnapshot } from '@/core/backend/types';

/* -------------------------------------------------------------------------- */
/*  Safe Markdown subset                                                      */
/* -------------------------------------------------------------------------- */

type Block =
  | { kind: 'heading'; level: 1 | 2 | 3; text: string }
  | { kind: 'paragraph'; text: string }
  | { kind: 'list'; ordered: boolean; items: string[] }
  | { kind: 'code'; text: string }
  | { kind: 'rule' };

/**
 * Split Markdown into blocks.
 *
 * Deliberately small: headings, paragraphs, ordered/unordered lists, fenced
 * code and horizontal rules. Anything else stays inside a paragraph as literal
 * text, which is always safe because the renderer only ever produces React
 * elements.
 */
function parseMarkdownBlocks(source: string): Block[] {
  const lines = source.replace(/\r\n?/g, '\n').split('\n');
  const blocks: Block[] = [];
  let paragraph: string[] = [];
  let list: { ordered: boolean; items: string[] } | null = null;
  let fence: string[] | null = null;

  const flushParagraph = () => {
    if (paragraph.length > 0) {
      blocks.push({ kind: 'paragraph', text: paragraph.join(' ') });
      paragraph = [];
    }
  };
  const flushList = () => {
    if (list) {
      blocks.push({ kind: 'list', ordered: list.ordered, items: list.items });
      list = null;
    }
  };

  for (const raw of lines) {
    const line = raw.trimEnd();

    // Inside a fenced block: take everything verbatim until the closing fence.
    if (fence !== null) {
      if (line.trim().startsWith('```')) {
        blocks.push({ kind: 'code', text: fence.join('\n') });
        fence = null;
      } else {
        fence.push(raw);
      }
      continue;
    }
    // An unmatched opening fence never closes: nothing was emitted for it yet,
    // and the rest of the document is treated as its body.
    if (line.trim().startsWith('```')) {
      flushParagraph();
      flushList();
      fence = [];
      continue;
    }

    if (line.trim() === '') {
      flushParagraph();
      flushList();
      continue;
    }

    const heading = /^(#{1,3})\s+(.*)$/.exec(line);
    if (heading) {
      flushParagraph();
      flushList();
      const level = heading[1].length as 1 | 2 | 3;
      blocks.push({ kind: 'heading', level, text: heading[2].trim() });
      continue;
    }

    if (/^(-{3,}|\*{3,}|_{3,})$/.test(line.trim())) {
      flushParagraph();
      flushList();
      blocks.push({ kind: 'rule' });
      continue;
    }

    const bullet = /^[-*+]\s+(.*)$/.exec(line);
    if (bullet) {
      flushParagraph();
      if (!list || list.ordered) {
        flushList();
        list = { ordered: false, items: [] };
      }
      list.items.push(bullet[1].trim());
      continue;
    }

    const ordered = /^\d+[.)]\s+(.*)$/.exec(line);
    if (ordered) {
      flushParagraph();
      if (!list || !list.ordered) {
        flushList();
        list = { ordered: true, items: [] };
      }
      list.items.push(ordered[1].trim());
      continue;
    }

    flushList();
    paragraph.push(line.trim());
  }

  // An unterminated fence still shows its body rather than swallowing it.
  if (fence !== null) {
    blocks.push({ kind: 'code', text: fence.join('\n') });
  }
  flushParagraph();
  flushList();
  return blocks;
}

/** Only these two schemes ever become links. */
const SAFE_LINK = /^https?:\/\//i;

/** `[label](url)` — the url is kept only when it is http(s). */
const LINK_PATTERN = /\[([^\]]+)\]\(([^)\s]+)\)/g;

/**
 * Turn one plain chunk into text plus any safe links found in it.
 *
 * A link whose target is not http(s) — `javascript:`, `data:`, a relative path —
 * is rendered as its literal source text instead of an anchor, so the document
 * cannot navigate the reader anywhere the app did not choose.
 */
function renderChunk(chunk: string, keyPrefix: string, out: React.ReactNode[]): void {
  let cursor = 0;
  let match: RegExpExecArray | null;
  LINK_PATTERN.lastIndex = 0;
  while ((match = LINK_PATTERN.exec(chunk)) !== null) {
    if (match.index > cursor) out.push(chunk.slice(cursor, match.index));
    const [, label, target] = match;
    if (SAFE_LINK.test(target)) {
      out.push(
        <a
          key={`${keyPrefix}-a${out.length}`}
          className="agents-result-link"
          href={target}
          target="_blank"
          rel="noopener noreferrer nofollow"
        >
          {label}
        </a>,
      );
    } else {
      out.push(match[0]);
    }
    cursor = match.index + match[0].length;
  }
  if (cursor < chunk.length) out.push(chunk.slice(cursor));
}

/**
 * Render inline spans: `code`, **bold** and safe links.
 *
 * Bold is handled first and then each bold-free segment is scanned for inline
 * code and links, so the three forms do not need a real parser. Anything that is
 * not one of them stays text.
 */
function renderInline(text: string, keyPrefix: string): React.ReactNode[] {
  const nodes: React.ReactNode[] = [];
  let index = 0;
  const boldPattern = /\*\*([^*]+)\*\*/g;
  let match: RegExpExecArray | null;

  const emitPlain = (chunk: string) => {
    if (chunk === '') return;
    const codePattern = /`([^`]+)`/g;
    let cursor = 0;
    let codeMatch: RegExpExecArray | null;
    while ((codeMatch = codePattern.exec(chunk)) !== null) {
      if (codeMatch.index > cursor) {
        renderChunk(chunk.slice(cursor, codeMatch.index), `${keyPrefix}-${nodes.length}`, nodes);
      }
      nodes.push(
        <code key={`${keyPrefix}-c${nodes.length}`} className="agents-result-code-inline">
          {codeMatch[1]}
        </code>,
      );
      cursor = codeMatch.index + codeMatch[0].length;
    }
    if (cursor < chunk.length) {
      renderChunk(chunk.slice(cursor), `${keyPrefix}-${nodes.length}`, nodes);
    }
  };

  while ((match = boldPattern.exec(text)) !== null) {
    if (match.index > index) emitPlain(text.slice(index, match.index));
    nodes.push(
      <strong key={`${keyPrefix}-b${nodes.length}`}>{match[1]}</strong>,
    );
    index = match.index + match[0].length;
  }
  if (index < text.length) emitPlain(text.slice(index));
  return nodes;
}

/** Render one block. Inline links are only ever produced for http(s). */
function renderBlock(block: Block, index: number): React.ReactNode {
  switch (block.kind) {
    case 'heading': {
      const Tag = (`h${block.level + 2}` as unknown) as 'h3' | 'h4' | 'h5';
      return (
        <Tag key={`h${index}`} className="agents-result-heading">
          {renderInline(block.text, `h${index}`)}
        </Tag>
      );
    }
    case 'paragraph':
      return (
        <p key={`p${index}`} className="agents-result-paragraph">
          {renderInline(block.text, `p${index}`)}
        </p>
      );
    case 'list': {
      const items = block.items.map((item, itemIndex) => (
        <li key={`li${index}-${itemIndex}`}>{renderInline(item, `li${index}-${itemIndex}`)}</li>
      ));
      return block.ordered ? (
        <ol key={`ol${index}`} className="agents-result-list">
          {items}
        </ol>
      ) : (
        <ul key={`ul${index}`} className="agents-result-list">
          {items}
        </ul>
      );
    }
    case 'code':
      return (
        <pre key={`pre${index}`} className="agents-result-code-block">
          <code>{block.text}</code>
        </pre>
      );
    case 'rule':
      return <hr key={`hr${index}`} className="agents-result-rule" />;
  }
}

/**
 * Render `text` / `markdown` / `json` content safely.
 *
 * Tested indirectly through the panel so this file keeps exporting only
 * components (the repo's eact-refresh rule).
 */
function SafeContent({
  kind,
  content,
}: {
  kind: AgentResultSnapshot['content_kind'];
  content: string;
}) {
  const blocks = useMemo(
    () => (kind === 'markdown' ? parseMarkdownBlocks(content) : []),
    [kind, content],
  );

  if (kind === 'markdown') {
    return <div className="agents-result-content">{blocks.map(renderBlock)}</div>;
  }
  if (kind === 'json') {
    // Pretty-print when it parses; otherwise show the raw text. Never trust it
    // enough to inject as HTML.
    let pretty = content;
    try {
      pretty = JSON.stringify(JSON.parse(content) as unknown, null, 2);
    } catch {
      pretty = content;
    }
    return (
      <pre className="agents-result-code-block">
        <code>{pretty}</code>
      </pre>
    );
  }
  return (
    <div className="agents-result-content">
      {content.split(/\n{2,}/).map((paragraph, index) => (
        <p key={`tp${index}`} className="agents-result-paragraph">
          {paragraph}
        </p>
      ))}
    </div>
  );
}

/* -------------------------------------------------------------------------- */
/*  Panel                                                                     */
/* -------------------------------------------------------------------------- */

export type AgentResultLoadState =
  | { kind: 'loading' }
  | { kind: 'error'; message: string }
  | { kind: 'empty' }
  | { kind: 'ready'; result: AgentResultSnapshot };

/** Short, already-translated description of where the content came from. */
function sourceLabel(result: AgentResultSnapshot): string {
  if (result.executor_kind === 'llm') {
    return result.model_id
      ? `LLM Executor — ${result.model_id}`
      : 'LLM Executor';
  }
  return 'Deterministic Executor — Not AI Generated';
}

/**
 * The provider name, as a displayed token.
 *
 * Falls back to the executor kind when the provenance does not name a provider,
 * so the line is never blank and never invents a vendor.
 */
function providerLabel(result: AgentResultSnapshot): string {
  const provider = result.provenance.provider?.trim();
  if (provider) return provider;
  return result.executor_kind === 'llm' ? 'unknown' : 'deterministic';
}

/**
 * Human-readable token usage, or `null` when the provider reported none.
 *
 * Returning `null` rather than zero is deliberate: local models and some APIs do
 * not report usage, and "0 tokens" would be a false claim about work done.
 */
function tokenUsage(result: AgentResultSnapshot): string | null {
  const { input_tokens: input, output_tokens: output } = result.provenance;
  if (input === undefined && output === undefined) return null;
  const parts: string[] = [];
  if (input !== undefined) parts.push(`in ${input}`);
  if (output !== undefined) parts.push(`out ${output}`);
  return parts.join(' / ');
}

/**
 * One AgentRun's delivered result.
 *
 * Every branch is driven by real API state; nothing falls back to sample text.
 */
export function AgentResultPanel({
  agentRunId,
  state,
}: {
  agentRunId: string;
  state: AgentResultLoadState;
}) {
  const { t } = useI18n();
  const testId = `agent-result-${agentRunId}`;

  if (state.kind === 'loading') {
    return (
      <section className="agents-result" data-testid={testId} data-state="loading">
        <p className="agents-result-status">{t('agents.result.loading')}</p>
      </section>
    );
  }

  if (state.kind === 'error') {
    // A read failure is its own state and is never disguised as "no result".
    return (
      <section className="agents-result" data-testid={testId} data-state="error">
        <p className="agents-result-status agents-result-status-error" data-testid={`${testId}-error`}>
          {t('agents.result.error')}: {state.message}
        </p>
      </section>
    );
  }

  if (state.kind === 'empty') {
    return (
      <section className="agents-result" data-testid={testId} data-state="empty">
        <p className="agents-result-status" data-testid={`${testId}-empty`}>
          {t('agents.result.empty')}
        </p>
      </section>
    );
  }

  const { result } = state;
  const usage = tokenUsage(result);
  return (
    <section className="agents-result" data-testid={testId} data-state="ready">
      <header className="agents-result-header">
        <span
          className="agents-result-badge"
          data-testid={`${testId}-status`}
          data-status={result.result_status}
        >
          {t(`agents.result.status.${result.result_status}`)}
        </span>
        <span
          className="agents-result-badge"
          data-testid={`${testId}-verification`}
          data-verification={result.verification}
        >
          {t(`agents.result.verification.${result.verification}`)}
        </span>
        <span
          className="agents-result-badge agents-result-badge-source"
          data-testid={`${testId}-executor`}
          data-executor={result.executor_kind}
        >
          {sourceLabel(result)}
        </span>
        <span className="agents-result-format" data-testid={`${testId}-format`}>
          {t('agents.result.format')}: {result.content_kind}
        </span>
        <span
          className="agents-result-provider"
          data-testid={`${testId}-provider`}
          data-provider={providerLabel(result)}
        >
          {t('agents.result.provider')}: {providerLabel(result)}
        </span>
        {usage !== null && (
          <span className="agents-result-usage" data-testid={`${testId}-usage`}>
            {t('agents.result.tokens')}: {usage}
          </span>
        )}
        {result.provenance.latency_ms !== undefined && (
          <span className="agents-result-latency" data-testid={`${testId}-latency`}>
            {t('agents.result.latency')}: {result.provenance.latency_ms} ms
          </span>
        )}
        <span className="agents-result-time" data-testid={`${testId}-created`}>
          {t('agents.result.created')}: {new Date(result.created_at_ms).toISOString()}
        </span>
      </header>

      {result.result_status === 'empty' ? (
        <p className="agents-result-status" data-testid={`${testId}-empty`}>
          {t('agents.result.empty')}
        </p>
      ) : (
        <div data-testid={`${testId}-content`}>
          <SafeContent kind={result.content_kind} content={result.content} />
        </div>
      )}

      <footer className="agents-result-footer">
        <span className="agents-result-digest" data-testid={`${testId}-digest`}>
          sha256: {result.digest.replace(/^sha256:/, '')}
        </span>
      </footer>
    </section>
  );
}
