/**
 * P1-3A-3-B4: the delivered-result panel.
 *
 * These tests are about what a reader is told, not about layout. The two
 * properties that matter most are pinned here:
 *
 *   1. the source label follows `executor_kind`, so deterministic text is never
 *      presented as a model's output;
 *   2. content is rendered as React children only, so a hostile delivery cannot
 *      execute script or smuggle in markup.
 */

import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { AgentResultPanel, type AgentResultLoadState } from '@/components/agents/AgentResultPanel';
import type { AgentResultSnapshot } from '@/core/backend/types';

function result(overrides: Partial<AgentResultSnapshot> = {}): AgentResultSnapshot {
  return {
    result_id: 'result:run-1:5',
    agent_run_id: 'run-1',
    task_id: 'task-1',
    attempt_id: 'run-1:5',
    result_status: 'complete',
    content_kind: 'markdown',
    content: '# 离线测试文章\n\n正文内容。',
    digest: `sha256:${'a'.repeat(64)}`,
    verification: 'verified',
    executor_kind: 'deterministic',
    model_id: null,
    provenance: { provider: 'deterministic', executor: 'deterministic' },
    created_at_ms: 1_795_523_842_361,
    ...overrides,
  };
}

function renderPanel(state: AgentResultLoadState) {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <AgentResultPanel agentRunId="run-1" state={state} />
      </I18nProvider>
    </SettingsProvider>,
  );
}

describe('AgentResultPanel', () => {
  it('renders a verified deterministic result and says where it came from', () => {
    renderPanel({ kind: 'ready', result: result() });

    const panel = screen.getByTestId('agent-result-run-1');
    expect(panel.getAttribute('data-state')).toBe('ready');

    expect(screen.getByTestId('agent-result-run-1-status').getAttribute('data-status')).toBe(
      'complete',
    );
    expect(
      screen.getByTestId('agent-result-run-1-verification').getAttribute('data-verification'),
    ).toBe('verified');

    const executor = screen.getByTestId('agent-result-run-1-executor');
    expect(executor.getAttribute('data-executor')).toBe('deterministic');
    // The exact wording matters: this text did not come from a model.
    expect(executor.textContent).toBe('Deterministic Executor — Not AI Generated');

    // The content itself is on screen.
    expect(screen.getByTestId('agent-result-run-1-content').textContent).toContain(
      '离线测试文章',
    );
    // And the digest a reader can check.
    expect(screen.getByTestId('agent-result-run-1-digest').textContent).toContain(
      'a'.repeat(64),
    );
  });

  it('labels an llm result as a model result', () => {
    renderPanel({
      kind: 'ready',
      result: result({ executor_kind: 'llm', model_id: 'some-model' }),
    });

    const executor = screen.getByTestId('agent-result-run-1-executor');
    expect(executor.getAttribute('data-executor')).toBe('llm');
    expect(executor.textContent).toContain('LLM Executor');
    expect(executor.textContent).toContain('some-model');
    expect(executor.textContent).not.toContain('Not AI Generated');
  });

  it('shows unverified separately from verified', () => {
    renderPanel({ kind: 'ready', result: result({ verification: 'unverified' }) });
    expect(
      screen.getByTestId('agent-result-run-1-verification').getAttribute('data-verification'),
    ).toBe('unverified');
  });

  it('renders a partial result', () => {
    renderPanel({ kind: 'ready', result: result({ result_status: 'partial' }) });
    expect(screen.getByTestId('agent-result-run-1-status').getAttribute('data-status')).toBe(
      'partial',
    );
  });

  it('renders a failed result without inventing content', () => {
    renderPanel({
      kind: 'ready',
      result: result({ result_status: 'failed', content: '', content_kind: 'text' }),
    });
    expect(screen.getByTestId('agent-result-run-1-status').getAttribute('data-status')).toBe(
      'failed',
    );
  });

  it('renders an empty result as empty, not as sample text', () => {
    renderPanel({ kind: 'ready', result: result({ result_status: 'empty' }) });
    expect(screen.getByTestId('agent-result-run-1-status').getAttribute('data-status')).toBe(
      'empty',
    );
    expect(screen.getByTestId('agent-result-run-1-empty')).toBeTruthy();
    expect(screen.queryByTestId('agent-result-run-1-content')).toBeNull();
  });

  it('shows loading', () => {
    renderPanel({ kind: 'loading' });
    expect(screen.getByTestId('agent-result-run-1').getAttribute('data-state')).toBe('loading');
  });

  it('shows a 404-style empty state', () => {
    renderPanel({ kind: 'empty' });
    const panel = screen.getByTestId('agent-result-run-1');
    expect(panel.getAttribute('data-state')).toBe('empty');
    expect(screen.getByTestId('agent-result-run-1-empty')).toBeTruthy();
  });

  it('shows a network error as its own state, never as empty', () => {
    renderPanel({ kind: 'error', message: 'NetworkUnavailable' });
    const panel = screen.getByTestId('agent-result-run-1');
    expect(panel.getAttribute('data-state')).toBe('error');
    expect(screen.getByTestId('agent-result-run-1-error').textContent).toContain(
      'NetworkUnavailable',
    );
    // A failed read must not be dressed up as "nothing was delivered".
    expect(screen.queryByTestId('agent-result-run-1-empty')).toBeNull();
    expect(screen.queryByTestId('agent-result-run-1-content')).toBeNull();
  });

  it('never falls back to placeholder content', () => {
    for (const state of [
      { kind: 'loading' } as const,
      { kind: 'empty' } as const,
      { kind: 'error', message: 'boom' } as const,
    ]) {
      const { unmount } = renderPanel(state);
      expect(screen.queryByTestId('agent-result-run-1-content')).toBeNull();
      unmount();
    }
  });
});

  it('shows the provider and token usage for a model result', () => {
    renderPanel({
      kind: 'ready',
      result: result({
        executor_kind: 'llm',
        model_id: 'test-model',
        provenance: {
          provider: 'openai',
          model: 'test-model',
          input_tokens: 11,
          output_tokens: 7,
          latency_ms: 250,
        },
      }),
    });

    expect(screen.getByTestId('agent-result-run-1-provider').getAttribute('data-provider')).toBe(
      'openai',
    );
    expect(screen.getByTestId('agent-result-run-1-usage').textContent).toContain('in 11');
    expect(screen.getByTestId('agent-result-run-1-usage').textContent).toContain('out 7');
    expect(screen.getByTestId('agent-result-run-1-latency').textContent).toContain('250');
  });

  it('omits token usage entirely when the provider reported none', () => {
    // "0 tokens" would be a false claim; absence must render as absence.
    renderPanel({ kind: 'ready', result: result({ executor_kind: 'llm', model_id: 'm' }) });
    expect(screen.queryByTestId('agent-result-run-1-usage')).toBeNull();
    expect(screen.queryByTestId('agent-result-run-1-latency')).toBeNull();
  });

  it('names the deterministic provider without implying a model', () => {
    renderPanel({ kind: 'ready', result: result() });
    const provider = screen.getByTestId('agent-result-run-1-provider');
    expect(provider.getAttribute('data-provider')).toBe('deterministic');
    expect(provider.textContent).not.toContain('openai');
  });

  it('never renders a credential', () => {
    // A hostile or buggy provenance must not surface a key in the UI.
    renderPanel({
      kind: 'ready',
      result: result({
        executor_kind: 'llm',
        model_id: 'm',
        provenance: { provider: 'openai', api_key: 'sk-should-never-render' } as never,
      }),
    });
    expect(screen.getByTestId('agent-result-run-1').textContent).not.toContain('sk-should-never');
  });
describe('AgentResultPanel content safety', () => {
  it('renders script tags as text instead of executing them', () => {
    const hostile = '<script>window.__pwned = true;</script>\n\n正常段落。';
    renderPanel({ kind: 'ready', result: result({ content: hostile }) });

    const content = screen.getByTestId('agent-result-run-1-content');
    // The literal markup is visible as text...
    expect(content.textContent).toContain('<script>');
    // ...and no script element was created.
    expect(content.querySelector('script')).toBeNull();
    expect((globalThis as { __pwned?: boolean }).__pwned).toBeUndefined();
  });

  it('renders inline HTML as text, not as markup', () => {
    const hostile = '<img src=x onerror="window.__pwned2 = true">';
    renderPanel({ kind: 'ready', result: result({ content: hostile }) });

    const content = screen.getByTestId('agent-result-run-1-content');
    expect(content.querySelector('img')).toBeNull();
    expect((globalThis as { __pwned2?: boolean }).__pwned2).toBeUndefined();
  });

  it('refuses to turn a javascript: link into an anchor', () => {
    const hostile = '[点我](javascript:window.__pwned3=1)';
    renderPanel({ kind: 'ready', result: result({ content: hostile }) });

    const content = screen.getByTestId('agent-result-run-1-content');
    expect(content.querySelector('a')).toBeNull();
    // The source is still readable, which is the honest fallback.
    expect(content.textContent).toContain('javascript:');
  });

  it('turns an http link into a safe anchor', () => {
    renderPanel({
      kind: 'ready',
      result: result({ content: '[示例](https://example.com/doc)' }),
    });

    const anchor = screen.getByTestId('agent-result-run-1-content').querySelector('a');
    expect(anchor).not.toBeNull();
    expect(anchor!.getAttribute('href')).toBe('https://example.com/doc');
    expect(anchor!.getAttribute('rel')).toContain('noopener');
    expect(anchor!.getAttribute('target')).toBe('_blank');
  });

  it('renders markdown structure (headings and lists)', () => {
    const md = '## 小标题\n\n- 第一项\n- 第二项';
    renderPanel({ kind: 'ready', result: result({ content: md }) });

    const content = screen.getByTestId('agent-result-run-1-content');
    expect(content.querySelector('h4')).not.toBeNull();
    expect(content.querySelectorAll('li')).toHaveLength(2);
  });

  it('pretty-prints json content without injecting it', () => {
    renderPanel({
      kind: 'ready',
      result: result({ content_kind: 'json', content: '{"a":1}' }),
    });
    const content = screen.getByTestId('agent-result-run-1-content');
    expect(content.textContent).toContain('"a": 1');
  });

  it('shows plain text content as paragraphs', () => {
    renderPanel({
      kind: 'ready',
      result: result({ content_kind: 'text', content: '第一段\n\n第二段' }),
    });
    const content = screen.getByTestId('agent-result-run-1-content');
    expect(content.querySelectorAll('p')).toHaveLength(2);
  });
});
