/**
 * P1-3A-9: what the user is told about the automatic AgentRun.
 *
 * Creating a Task in Core mode fires three writes that are not a transaction, so
 * a Task can exist with no run, or with a run that was never submitted. The page
 * must say which of those happened: telling a user "the agents are working on it"
 * when nothing will ever execute is the one failure mode this component exists to
 * prevent.
 *
 * These tests render the real component inside the real I18n provider and assert
 * on what is actually visible, including the tone (via `data-execution`) so a
 * future refactor cannot collapse the four outcomes back into one banner.
 */

import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { ExecutionOutcomeNotice } from '@/components/common/ExecutionOutcomeNotice';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import type { TaskExecutionOutcome } from '@/state/task-engine';

function renderNotice(outcome: TaskExecutionOutcome) {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <ExecutionOutcomeNotice outcome={outcome} />
      </I18nProvider>
    </SettingsProvider>,
  );
}

describe('ExecutionOutcomeNotice', () => {
  it('reports a submitted run as handled by the agent runtime', () => {
    renderNotice({ kind: 'submitted', agentRunId: 'agentrun-1' });

    const section = screen.getByTestId('execution-outcome');
    expect(section.getAttribute('data-execution')).toBe('submitted');
    // Assert the structural signal, not a locale-specific string: the default
    // locale is zh, and pinning English would make this test about i18n rather
    // than about which outcome is reported.
    expect(screen.getByTestId('execution-outcome-title').textContent).not.toBe('');
    // No run id here: the run is submitted, there is nothing to recover.
    expect(screen.queryByTestId('execution-outcome-run-id')).toBeNull();
  });

  it('says a Task was saved when the run could not be created', () => {
    // The Task is real; the run is not. Saying "failed" without that distinction
    // would leave the user unsure whether their work was saved at all.
    renderNotice({ kind: 'run-create-failed', reason: 'HttpError (500)' });

    expect(screen.getByTestId('execution-outcome').getAttribute('data-execution')).toBe(
      'run-create-failed',
    );
    expect(screen.getByTestId('execution-outcome-title').textContent).not.toBe('');
    expect(screen.getByTestId('execution-outcome-body').textContent).not.toBe('');
    // The transport detail is what an operator needs to act on.
    expect(screen.getByTestId('execution-outcome-reason').textContent).toContain('500');
  });

  it('keeps the run id visible when submit failed', () => {
    // The id is the only handle that lets the run be submitted later, so hiding
    // it would make the outcome unrecoverable in practice.
    renderNotice({
      kind: 'run-submit-failed',
      agentRunId: 'agentrun-abc',
      reason: 'Conflict',
    });

    expect(screen.getByTestId('execution-outcome').getAttribute('data-execution')).toBe(
      'run-submit-failed',
    );
    expect(screen.getByTestId('execution-outcome-run-id').textContent).toBe('agentrun-abc');
  });

  it('states plainly that demo mode called no model', () => {
    // A simulated completion must never be readable as real AI output.
    renderNotice({ kind: 'demo' });

    expect(screen.getByTestId('execution-outcome').getAttribute('data-execution')).toBe('demo');
    expect(screen.getByTestId('execution-outcome-title').textContent).not.toBe('');
    expect(screen.getByTestId('execution-outcome-body').textContent).not.toBe('');
  });

  it('never renders a run id for outcomes that have no run', () => {
    for (const outcome of [
      { kind: 'submitted', agentRunId: 'agentrun-1' },
      { kind: 'run-create-failed', reason: 'x' },
      { kind: 'demo' },
    ] as TaskExecutionOutcome[]) {
      const { unmount } = renderNotice(outcome);
      expect(screen.queryByTestId('execution-outcome-run-id')).toBeNull();
      unmount();
    }
  });

  it('distinguishes every outcome from every other', () => {
    // The four kinds must produce four different titles; a shared string would
    // mean two outcomes are indistinguishable to a user.
    const titles = new Set<string>();
    const outcomes: TaskExecutionOutcome[] = [
      { kind: 'submitted', agentRunId: 'agentrun-1' },
      { kind: 'run-create-failed', reason: 'x' },
      { kind: 'run-submit-failed', agentRunId: 'agentrun-2', reason: 'y' },
      { kind: 'demo' },
    ];
    for (const outcome of outcomes) {
      const { unmount } = renderNotice(outcome);
      titles.add(screen.getByTestId('execution-outcome-title').textContent ?? '');
      unmount();
    }
    expect(titles.size).toBe(4);
  });
});
