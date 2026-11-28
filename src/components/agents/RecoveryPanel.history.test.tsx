/**
 * P1-2E-B2-7: RecoveryPanel decision-history rendering.
 *
 * The panel is read-only history: it must show what was recorded, make the
 * difference between automatic and human decisions visible, never present
 * `local-session` as a person, and never treat recorded evidence as fact.
 */

import { describe, expect, it } from 'vitest';
import { render, screen } from '@testing-library/react';
import { RecoveryPanel } from '@/components/agents/RecoveryPanel';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import type {
  AgentRunRecoveryHistory,
  AgentRunSnapshot,
  RecoveryDecisionRecord,
} from '@/core/backend/types';

function wrapper({ children }: { children: React.ReactNode }) {
  return (
    <SettingsProvider>
      <I18nProvider>{children}</I18nProvider>
    </SettingsProvider>
  );
}

const RUN: AgentRunSnapshot = {
  agent_run_id: 'b26u-run',
  task_id: 'b26u-task',
  status: 'running',
  revision: 5,
  cancel_requested: false,
  created_at_ms: 1795523827127,
  updated_at_ms: 1795523842361,
  started_at_ms: 1795523827127,
  finished_at_ms: null,
  failure_code: null,
  metadata_json: '{}',
  recovery_state: 'outcome_unknown',
  attempt_id: 'b26u-run:4',
};

function decision(overrides: Partial<RecoveryDecisionRecord> = {}): RecoveryDecisionRecord {
  return {
    recovery_id: 'rec:b26u-run:auto_marked_unknown:b26u-run:4',
    attempt_id: 'b26u-run:4',
    from_status: 'running',
    to_status: 'running',
    actor: 'automatic',
    decision: 'auto_marked_unknown',
    reason: 'startup scan: running with an unresolved attempt; outcome unknown',
    evidence_json: null,
    operator: 'system:startup_recovery',
    from_revision: 4,
    decided_at_ms: 1795523842361,
    ...overrides,
  };
}

function history(
  decisions: RecoveryDecisionRecord[],
  truncated = false,
): AgentRunRecoveryHistory {
  return {
    agent_run_id: 'b26u-run',
    task_id: 'b26u-task',
    decisions,
    truncated,
  };
}

function renderPanel(props: {
  history?: AgentRunRecoveryHistory | null;
  historyError?: string | null;
}) {
  return render(<RecoveryPanel run={RUN} {...props} />, { wrapper });
}

describe('RecoveryPanel decision history', () => {
  it('renders one recorded decision with every field', () => {
    renderPanel({ history: history([decision()]) });

    expect(screen.getByTestId('recovery-history')).toBeTruthy();
    expect(screen.getByTestId('recovery-history-list')).toBeTruthy();
    expect(screen.getAllByTestId('recovery-history-decision')).toHaveLength(1);
    expect(screen.getByTestId('recovery-history-decision-name').textContent).toBe(
      'auto_marked_unknown',
    );
    expect(screen.getByTestId('recovery-history-transition').textContent).toBe(
      'running → running',
    );
    expect(screen.getByTestId('recovery-history-attempt').textContent).toBe('b26u-run:4');
    expect(screen.getByTestId('recovery-history-revision').textContent).toBe('4');
    expect(screen.getByTestId('recovery-history-reason').textContent).toContain(
      'unresolved attempt',
    );
    expect(screen.getByTestId('recovery-history-id').textContent).toBe(
      'rec:b26u-run:auto_marked_unknown:b26u-run:4',
    );
  });

  it('shows an explicit empty state when no decision was recorded', () => {
    renderPanel({ history: history([]) });

    expect(screen.getByTestId('recovery-history-empty')).toBeTruthy();
    expect(screen.queryByTestId('recovery-history-list')).toBeNull();
  });

  it('does not render the history section when the caller omits it', () => {
    renderPanel({});

    expect(screen.queryByTestId('recovery-history')).toBeNull();
  });

  it('surfaces a history read failure instead of an empty list', () => {
    renderPanel({ history: null, historyError: 'cannot reach the task host' });

    expect(screen.getByTestId('recovery-history-error').textContent).toContain(
      'cannot reach the task host',
    );
    expect(screen.queryByTestId('recovery-history-empty')).toBeNull();
  });

  it('warns when the history was truncated at the read cap', () => {
    const many = Array.from({ length: 100 }, (_, index) =>
      decision({ recovery_id: `rec:${index}`, decided_at_ms: index }),
    );
    renderPanel({ history: history(many, true) });

    expect(screen.getByTestId('recovery-history-truncated').textContent).toContain('100');
    expect(screen.getAllByTestId('recovery-history-decision')).toHaveLength(100);
  });

  it('keeps newest first', () => {
    const rows = [
      decision({ recovery_id: 'rec:new', decided_at_ms: 2000 }),
      decision({ recovery_id: 'rec:old', decided_at_ms: 1000 }),
    ];
    renderPanel({ history: history(rows) });

    const rendered = screen.getAllByTestId('recovery-history-id').map((n) => n.textContent);
    expect(rendered).toEqual(['rec:new', 'rec:old']);
  });
});

describe('RecoveryPanel actor identity', () => {
  it('labels an automatic decision and explains it was the system', () => {
    renderPanel({ history: history([decision()]) });

    const actor = screen.getByTestId('recovery-history-actor');
    expect(screen.getAllByTestId('recovery-history-decision')[0].getAttribute('data-actor')).toBe('automatic');
    expect(actor.textContent).toBe('自动恢复');
    expect(screen.getByTestId('recovery-history-operator').textContent).toBe(
      'system:startup_recovery',
    );
    expect(screen.getByTestId('recovery-history-identity').textContent).toBe(
      '由系统自动执行',
    );
  });

  it('never presents local-session as a real user', () => {
    renderPanel({
      history: history([
        decision({
          recovery_id: 'rec:human',
          actor: 'human',
          decision: 'confirmed_failed',
          operator: 'local-session',
          reason: 'operator confirmed the run failed',
        }),
      ]),
    });

    const actor = screen.getByTestId('recovery-history-actor');
    expect(screen.getAllByTestId('recovery-history-decision')[0].getAttribute('data-actor')).toBe('human');
    expect(actor.textContent).toBe('人工决策');

    // The raw stored value is shown verbatim...
    expect(screen.getByTestId('recovery-history-operator').textContent).toBe('local-session');

    // ...and it is explicitly described as a session marker, not a person.
    const identity = screen.getByTestId('recovery-history-identity').textContent ?? '';
    expect(identity).toContain('未绑定真实用户');
    expect(identity.toLowerCase()).not.toContain('admin');
    expect(identity.toLowerCase()).not.toContain('account');
  });

  it('marks an unrecognised actor rather than guessing', () => {
    renderPanel({
      history: history([
        decision({ recovery_id: 'rec:x', actor: 'robot', operator: 'someone' }),
      ]),
    });

    const actor = screen.getByTestId('recovery-history-actor');
    expect(screen.getAllByTestId('recovery-history-decision')[0].getAttribute('data-actor')).toBe('robot');
    expect(actor.textContent).toBe('无法识别的决策来源');
    expect(screen.getByTestId('recovery-history-identity').textContent).toBe(
      '无法识别的操作者标识',
    );
  });

  it('visualises automatic and human decisions differently', () => {
    renderPanel({
      history: history([
        decision({ recovery_id: 'rec:a', actor: 'automatic' }),
        decision({ recovery_id: 'rec:h', actor: 'human', operator: 'local-session' }),
      ]),
    });

    const [automatic, human] = screen.getAllByTestId('recovery-history-actor');
    expect(automatic.className).not.toBe(human.className);
  });
});

describe('RecoveryPanel evidence handling', () => {
  it('reports absent evidence', () => {
    renderPanel({ history: history([decision({ evidence_json: null })]) });
    const el = screen.getByTestId('recovery-history-evidence');
    expect(el.getAttribute('data-evidence')).toBe('absent');
    expect(el.textContent).toBe('未记录证据');
  });

  it('reports well-formed evidence without rendering its contents', () => {
    const payload = JSON.stringify({ marker: 'SECRET-INSIDE-EVIDENCE' });
    renderPanel({ history: history([decision({ evidence_json: payload })]) });

    const el = screen.getByTestId('recovery-history-evidence');
    expect(el.getAttribute('data-evidence')).toBe('valid');
    expect(el.textContent).toBe('JSON 格式有效');

    // The payload itself must not appear anywhere in the rendered output.
    expect(document.body.textContent).not.toContain('SECRET-INSIDE-EVIDENCE');
  });

  it('reports unparseable evidence without crashing the panel', () => {
    renderPanel({
      history: history([decision({ evidence_json: '{not valid json' })]),
    });

    const el = screen.getByTestId('recovery-history-evidence');
    expect(el.getAttribute('data-evidence')).toBe('invalid');
    expect(el.textContent).toBe('证据格式无法解析');

    // The rest of the panel still renders.
    expect(screen.getByTestId('recovery-history-list')).toBeTruthy();
    expect(screen.getByTestId('recovery-panel')).toBeTruthy();
  });

  it('never injects evidence as HTML', () => {
    renderPanel({
      history: history([decision({ evidence_json: '{"x":"<img src=x onerror=alert(1)>"}' })]),
    });

    expect(document.querySelectorAll('img')).toHaveLength(0);
    expect(document.body.innerHTML).not.toContain('onerror');
  });
});

describe('RecoveryPanel stays read-only', () => {
  it('offers no control that could submit a recovery decision', () => {
    const { container } = renderPanel({
      history: history([
        decision(),
        decision({ recovery_id: 'rec:h', actor: 'human', operator: 'local-session' }),
      ]),
    });

    // The only interactive element is the <details> disclosure itself.
    expect(container.querySelectorAll('button, input, textarea, select, a[href]')).toHaveLength(0);
  });
});
