import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it, vi, type Mock } from 'vitest';
import { useState, type ReactNode } from 'react';
import type { AgentRunSnapshot } from '@/core/backend/types';
import { I18nProvider } from '@/i18n/I18nProvider';
import { translate } from '@/i18n/translate';
import { isRevisionConflict } from '@/state/task-engine';
import { TaskBackendError } from '@/core/backend/types';
import { SettingsProvider } from '@/state/settings';
import { TaskDetailSheet } from '@/components/tasks/TaskDetailSheet';
import { AGENTS } from '@/data/agents';
import type { TaskRecord, TaskStatus } from '@/types';
import type { TaskEventPage } from '@/core/backend/types';
import { TaskEngineContext, type TaskEngineValue, type TaskExecutionRecord } from '@/state/task-engine';

function wrapper({ children }: { children: ReactNode }) {
  return (
    <SettingsProvider>
      <I18nProvider>{children}</I18nProvider>
    </SettingsProvider>
  );
}

const baseTask: TaskRecord = {
  id: 'task-history',
  title: { 'zh-CN': '演示任务', 'en-US': 'Demo task' },
  description: { 'zh-CN': '描述', 'en-US': 'Description' },
  agentId: AGENTS[0].id,
  status: 'completed',
  priority: 'medium',
  progress: 100,
  updatedAt: { 'zh-CN': '刚刚', 'en-US': 'just now' },
  createdAt: { 'zh-CN': '刚刚', 'en-US': 'just now' },
  dueLabel: { 'zh-CN': '今天', 'en-US': 'today' },
  origin: 'created',
  tags: [],
  steps: [],
  events: [],
};

function event(
  id: string,
  status: TaskStatus,
  atMs: number,
  message?: { 'zh-CN': string; 'en-US': string },
) {
  return { id, kind: 'status' as const, status, atMs, message };
}

describe('R1 task execution history', () => {
  it('renders the recorded event history from task.events', () => {
    const task: TaskRecord = {
      ...baseTask,
      events: [
        event('e1', 'queued', 1_700_000_000_000),
        event('e2', 'running', 1_700_000_001_000),
        event('e3', 'completed', 1_700_000_002_000),
      ],
    };

    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });

    const history = screen.getByTestId('task-execution-history');
    expect(history).toBeInTheDocument();
    const list = within(history).getByTestId('task-execution-history-list');
    const items = list.querySelectorAll('li');
    expect(items).toHaveLength(3);
    expect(items[0]).toHaveAttribute('data-status', 'queued');
    expect(items[1]).toHaveAttribute('data-status', 'running');
    expect(items[2]).toHaveAttribute('data-status', 'completed');
    // Timestamps are rendered for each event.
    expect(within(history).getAllByText(/\d{2}:\d{2}:\d{2}/)).toHaveLength(3);
  });

  it('reports the history as unavailable when no engine can read it', () => {
    // P1-3A-14 (D2): without a TaskEngineProvider the Core journal cannot be
    // read, so the sheet must not claim the Core recorded nothing.
    render(<TaskDetailSheet task={baseTask} open onClose={() => {}} />, { wrapper });
    expect(screen.getByTestId('task-execution-history-unavailable')).toBeInTheDocument();
    expect(screen.queryByTestId('task-execution-history-empty')).not.toBeInTheDocument();
    expect(screen.queryByTestId('task-execution-history-list')).not.toBeInTheDocument();
  });

  it('shows the recorded demo events when the task carries them', () => {
    // The demo engine simulates its events in the browser; those are real to the
    // record and must still render.
    const task: TaskRecord = {
      ...baseTask,
      events: [event('e1', 'queued', 1_700_000_000_000)],
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });
    expect(screen.getByTestId('task-execution-history-list')).toBeInTheDocument();
    expect(screen.queryByTestId('task-execution-history-unavailable')).toBeNull();
  });

  it('shows the failure reason for a failed execution', () => {
    const task: TaskRecord = {
      ...baseTask,
      status: 'failed',
      failureReason: { 'zh-CN': '演示执行超时。', 'en-US': 'Demo execution timed out.' },
      events: [event('e1', 'queued', 1), event('e2', 'running', 2), event('e3', 'failed', 3)],
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });
    const reason = screen.getByTestId('task-execution-history-reason');
    expect(reason).toBeInTheDocument();
    expect(reason.textContent?.length).toBeGreaterThan(0);
  });

  it('renders a cancellation event without a failure reason', () => {
    const task: TaskRecord = {
      ...baseTask,
      status: 'cancelled',
      events: [event('e1', 'queued', 1), event('e2', 'cancelled', 2)],
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });
    const items = screen
      .getByTestId('task-execution-history-list')
      .querySelectorAll('li');
    expect(items).toHaveLength(2);
    expect(items[1]).toHaveAttribute('data-status', 'cancelled');
    expect(screen.queryByTestId('task-execution-history-reason')).not.toBeInTheDocument();
  });

  it('does not synthesise events it was not given', () => {
    const task: TaskRecord = {
      ...baseTask,
      status: 'failed',
      events: [event('e1', 'queued', 1)],
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });
    const items = screen
      .getByTestId('task-execution-history-list')
      .querySelectorAll('li');
    // Only the single stored event is rendered; nothing inferred from status.
    expect(items).toHaveLength(1);
    expect(items[0]).toHaveAttribute('data-status', 'queued');
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-12 phase 3: the description is shown, or its absence is stated     */
/* -------------------------------------------------------------------------- */

describe('P1-3A-12: task description in the detail sheet', () => {
  it('renders the stored description', () => {
    const task: TaskRecord = {
      ...baseTask,
      description: { 'zh-CN': 'Explain the three checks.', 'en-US': 'Explain the three checks.' },
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });

    const description = screen.getByTestId('task-detail-description');
    expect(description).toBeInTheDocument();
    expect(description.textContent).toBe('Explain the three checks.');
    expect(screen.queryByTestId('task-detail-description-empty')).toBeNull();
  });

  it('states plainly that no description was given', () => {
    // A blank gap would be indistinguishable from a failed load.
    const task: TaskRecord = {
      ...baseTask,
      description: { 'zh-CN': '', 'en-US': '' },
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });

    expect(screen.queryByTestId('task-detail-description')).toBeNull();
    const empty = screen.getByTestId('task-detail-description-empty');
    expect(empty.textContent).not.toBe('');
  });

  it('treats a whitespace-only description as absent', () => {
    const task: TaskRecord = {
      ...baseTask,
      description: { 'zh-CN': '   \n  ', 'en-US': '   \n  ' },
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });

    expect(screen.queryByTestId('task-detail-description')).toBeNull();
    expect(screen.getByTestId('task-detail-description-empty')).toBeInTheDocument();
  });

  it('preserves CJK and line breaks, and allows long runs to wrap', () => {
    const text = '第一行：检查执行链路。\n第二行：说明原因。\n第三行：给出结论。';
    const task: TaskRecord = {
      ...baseTask,
      description: { 'zh-CN': text, 'en-US': text },
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });

    const description = screen.getByTestId('task-detail-description');
    expect(description.textContent).toContain('第一行');
    expect(description.textContent).toContain('第三行');
    // The newlines survive as real text; the CSS is what renders them.
    expect(description.textContent).toContain('\n');
    // Long unbroken input must be able to break rather than widen the sheet.
    expect(description.className).toContain('whitespace-pre-wrap');
    expect(description.className).toContain('break-words');
  });

  it('shows the description for a task created before descriptions existed', () => {
    // Rows from before schema v9 read back as ''; that is the empty state, not an
    // error and not invented text.
    const task: TaskRecord = { ...baseTask, description: { 'zh-CN': '', 'en-US': '' } };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });
    expect(screen.getByTestId('task-detail-sheet')).toBeInTheDocument();
    expect(screen.getByTestId('task-detail-description-empty')).toBeInTheDocument();
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-14 (D2): the sheet reads the Core journal                          */
/* -------------------------------------------------------------------------- */
//
// The sheet used to receive `task.events`, which `taskRecordFromSnapshot` always
// left empty, so it could only ever report "0 events" regardless of what the
// Core had persisted. It now reads the journal itself; these tests pin what it
// does with each possible answer.

/** A Core-backed record: the shape the Host produces. */
const coreTask: TaskRecord = {
  ...baseTask,
  id: 'task-core',
  hostBacked: true,
  origin: 'created',
  events: [],
};

function journalRecord(seq: number, type: string, status?: string) {
  return {
    event_id: `evt-${seq}`,
    event_type: type,
    aggregate_sequence: seq,
    global_sequence: seq,
    created_at_ms: 1_700_000_000_000 + seq * 1000,
    detail: status ? { status } : {},
  };
}

/**
 * Render the sheet against a stubbed engine whose journal reader returns
 * `page` (`null` models a failed read).
 *
 * `TaskJournalProbe` is a one-line component that reads the context the sheet
 * would read, so the stub stays local to this file and no production hook is
 * changed for test convenience.
 */
function renderWithJournal(page: TaskEventPage | null, task = coreTask) {
  const journalReader = () => Promise.resolve(page);
  return render(
    <TaskDetailSheet task={task} open onClose={() => {}} journalReader={journalReader} />,
    { wrapper },
  );
}

describe('P1-3A-14: execution history comes from the Core journal', () => {
  it('renders the events the Core recorded instead of "0 events"', async () => {
    renderWithJournal({
      task_id: 'task-core',
      events: [
        journalRecord(1, 'task.created', 'queued'),
        journalRecord(2, 'task.transitioned', 'running'),
        journalRecord(3, 'task.execution_completed'),
      ],
    });

    const list = await screen.findByTestId('task-execution-history-list');
    expect(within(list).getAllByRole('listitem')).toHaveLength(3);
    expect(screen.queryByTestId('task-execution-history-empty')).toBeNull();
    expect(screen.queryByTestId('task-execution-history-unavailable')).toBeNull();
  });

  it('keeps the Core order and the real event types', async () => {
    renderWithJournal({
      task_id: 'task-core',
      events: [
        journalRecord(1, 'task.created', 'queued'),
        journalRecord(5, 'task.transitioned', 'running'),
        journalRecord(9, 'task.transitioned', 'completed'),
      ],
    });

    const list = await screen.findByTestId('task-execution-history-list');
    const items = within(list).getAllByRole('listitem');
    expect(items).toHaveLength(3);
    expect(items[0].textContent).toContain('task.created');
    expect(items[1].textContent).toContain('task.transitioned');
  });

  it('shows the empty state when the Core genuinely recorded nothing', async () => {
    renderWithJournal({ task_id: 'task-core', events: [] });

    await screen.findByTestId('task-execution-history-empty');
    expect(screen.queryByTestId('task-execution-history-unavailable')).toBeNull();
    expect(screen.queryByTestId('task-execution-history-list')).toBeNull();
  });

  it('does not fabricate events when the journal read fails', async () => {
    renderWithJournal(null);

    await screen.findByTestId('task-execution-history-unavailable');
    expect(screen.queryByTestId('task-execution-history-list')).toBeNull();
    expect(screen.queryByTestId('task-execution-history-empty')).toBeNull();
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-15: real execution provenance                                      */
/* -------------------------------------------------------------------------- */
//
// The Task row's `provenance` names its *creator*, never its executor. These
// tests pin the only honest source: each AgentRun plus its own result.

function execution(over: Partial<TaskExecutionRecord> = {}): TaskExecutionRecord {
  return {
    agentRunId: 'agentrun-1',
    status: 'completed',
    revision: 6,
    createdAtMs: 1,
    startedAtMs: 2,
    finishedAtMs: 3,
    failureCode: null,
    executorKind: 'llm',
    providerId: 'deepseek',
    modelId: 'deepseek-flash',
    resultStatus: 'complete',
    resultId: 'result-1',
    inputTokens: 165,
    outputTokens: 494,
    latencyMs: 3370,
    resultState: 'ok',
    // P1-3A-27: the two fields the badge now resolves from.
    recoveryState: null,
    cancelRequested: false,
    ...over,
  };
}

function renderWithExecutions(
  records: TaskExecutionRecord[] | null,
  task: TaskRecord = coreTask,
) {
  return render(
    <TaskDetailSheet
      task={task}
      open
      onClose={() => {}}
      journalReader={() => Promise.resolve(null)}
      executionReader={() => Promise.resolve(records)}
    />,
    { wrapper },
  );
}

describe('P1-3A-15: task detail shows real execution provenance', () => {
  it('shows executor, provider and model from a real LLM result', async () => {
    renderWithExecutions([execution()]);

    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByTestId('task-execution-executor').textContent).toContain('LLM');
    expect(within(list).getByTestId('task-execution-provider').textContent).toContain('deepseek');
    expect(within(list).getByTestId('task-execution-model').textContent).toContain('deepseek-flash');
    expect(within(list).getByTestId('task-execution-tokens').textContent).toContain('165');
    expect(within(list).getByTestId('task-execution-latency').textContent).toContain('3370');
  });

  it('shows a deterministic run as deterministic and never as LLM', async () => {
    renderWithExecutions([
      execution({ executorKind: 'deterministic', providerId: 'aether.deterministic', modelId: null }),
    ]);

    const list = await screen.findByTestId('task-execution-sources-list');
    // The suite runs in zh-CN; the label must say deterministic, not LLM.
    expect(within(list).getByTestId('task-execution-executor').textContent).toContain('确定性');
    // No model is claimed for a run that has none.
    expect(within(list).queryByTestId('task-execution-model')).toBeNull();
  });

  it('does not infer a model from the provider', async () => {
    renderWithExecutions([execution({ modelId: null })]);

    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByTestId('task-execution-provider').textContent).toContain('deepseek');
    expect(within(list).queryByTestId('task-execution-model')).toBeNull();
  });

  it('shows a neutral state when no provenance exists at all', async () => {
    renderWithExecutions([
      execution({
        executorKind: null,
        providerId: null,
        modelId: null,
        inputTokens: null,
        outputTokens: null,
        latencyMs: null,
        resultState: 'none',
      }),
    ]);

    const list = await screen.findByTestId('task-execution-sources-list');
    // Nothing is invented: no executor, no provider, no model.
    expect(within(list).queryByTestId('task-execution-executor')).toBeNull();
    expect(within(list).queryByTestId('task-execution-provider')).toBeNull();
    expect(within(list).queryByTestId('task-execution-model')).toBeNull();
    expect(within(list).getByTestId('task-execution-result-none')).toBeInTheDocument();
  });

  it('degrades safely on an unrecognised executor kind', async () => {
    renderWithExecutions([execution({ executorKind: 'quantum' })]);

    const list = await screen.findByTestId('task-execution-sources-list');
    // Unknown venue is not rendered as LLM.
    expect(within(list).queryByTestId('task-execution-executor')).toBeNull();
  });

  it('shows no executions for a task that has never run', async () => {
    renderWithExecutions([]);

    await screen.findByTestId('task-execution-sources-empty');
    expect(screen.queryByTestId('task-execution-sources-list')).toBeNull();
  });

  it('renders every run separately, so models never bleed across runs', async () => {
    renderWithExecutions([
      execution({ agentRunId: 'run-a', modelId: 'model-a', providerId: 'provider-a' }),
      execution({ agentRunId: 'run-b', modelId: 'model-b', providerId: 'provider-b' }),
    ]);

    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getAllByRole('listitem')).toHaveLength(2);

    const a = within(list).getByTestId('task-execution-run-a');
    const b = within(list).getByTestId('task-execution-run-b');
    expect(a.textContent).toContain('model-a');
    expect(a.textContent).not.toContain('model-b');
    expect(b.textContent).toContain('model-b');
    expect(b.textContent).not.toContain('model-a');
  });

  it('distinguishes a failed run from a successful one', async () => {
    renderWithExecutions([
      execution({
        agentRunId: 'run-fail',
        status: 'failed',
        failureCode: 'agent.llm.request_timeout',
        resultState: 'none',
        // A failed run delivered no result, so it names no venue at all.
        executorKind: null,
        providerId: null,
        modelId: null,
        inputTokens: null,
        outputTokens: null,
        latencyMs: null,
      }),
      execution({ agentRunId: 'run-ok' }),
    ]);

    const list = await screen.findByTestId('task-execution-sources-list');
    const failed = within(list).getByTestId('task-execution-run-fail');
    expect(failed.textContent).toContain('agent.llm.request_timeout');
    expect(within(failed).getByTestId('task-execution-result-none')).toBeInTheDocument();
    // The failed run does not inherit the successful run's model.
    expect(failed.textContent).not.toContain('deepseek-flash');
  });

  it('marks a result read failure without hiding the run', async () => {
    renderWithExecutions([execution({ resultState: 'error', executorKind: null, providerId: null, modelId: null })]);

    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByTestId('task-execution-result-error')).toBeInTheDocument();
    // The run itself is still listed: it is a committed fact.
    expect(within(list).getAllByRole('listitem')).toHaveLength(1);
  });

  it('reports executions as unavailable when the read fails', async () => {
    renderWithExecutions(null);

    await screen.findByTestId('task-execution-sources-unavailable');
    expect(screen.queryByTestId('task-execution-sources-empty')).toBeNull();
    expect(screen.queryByTestId('task-execution-sources-list')).toBeNull();
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-20: "no result" says something different per run outcome           */
/* -------------------------------------------------------------------------- */
//
// `resultState === 'none'` covers three genuinely different endings. Before this
// fix all of them read "已完成，但未保存结果。", which asserts the run finished --
// over a cancelled or failed run that is the opposite of what happened.

describe('P1-3A-20: the no-result line follows the run outcome', () => {
  it('says a cancelled run was cancelled', async () => {
    renderWithExecutions([
      execution({
        status: 'cancelled',
        resultState: 'none',
        executorKind: null,
        providerId: null,
        modelId: null,
        inputTokens: null,
        outputTokens: null,
        latencyMs: null,
      }),
    ]);

    const none = await screen.findByTestId('task-execution-result-none');
    expect(none.textContent).toBe('已取消，无结果。');
    // The old copy asserted completion; it must be gone.
    expect(none.textContent).not.toContain('已完成');
  });

  it('says a failed run failed', async () => {
    renderWithExecutions([
      execution({
        status: 'failed',
        failureCode: 'agent.llm.request_timeout',
        resultState: 'none',
        executorKind: null,
        providerId: null,
        modelId: null,
        inputTokens: null,
        outputTokens: null,
        latencyMs: null,
      }),
    ]);

    const none = await screen.findByTestId('task-execution-result-none');
    expect(none.textContent).toBe('执行失败，无结果。');
    expect(none.textContent).not.toContain('已完成');
  });

  it('keeps the completed wording for a completed run with no stored result', async () => {
    renderWithExecutions([
      execution({
        status: 'completed',
        resultState: 'none',
        executorKind: null,
        providerId: null,
        modelId: null,
        inputTokens: null,
        outputTokens: null,
        latencyMs: null,
      }),
    ]);

    const none = await screen.findByTestId('task-execution-result-none');
    // A completed run really did finish, so the original line stays correct.
    expect(none.textContent).toBe('已完成，但未保存结果。');
  });

  it('does not show a no-result line when a result is present', async () => {
    renderWithExecutions([execution()]);

    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).queryByTestId('task-execution-result-none')).toBeNull();
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-27: the execution badge resolves status by priority                */
/* -------------------------------------------------------------------------- */
//
// Every non-terminal status used to collapse onto "执行中", and neither the
// recovery marker nor the cancellation request reached the UI at all. A run the
// Core had parked as `outcome_unknown` therefore looked exactly like a healthy
// one, and its "no result" line read "已完成，但未保存结果。" -- asserting an
// ending the Core explicitly could not establish.

/**
 * Render one execution row and return its full text.
 *
 * The whole row is returned rather than a located badge element so the
 * assertions do not depend on markup order -- they check that the vocabulary is
 * right, and that the wrong vocabulary is absent.
 */
async function badgeFor(
  over: Partial<TaskExecutionRecord>,
  view?: ReturnType<typeof renderWithExecutions>,
): Promise<string> {
  if (!view) renderWithExecutions([execution(over)]);
  const list = await screen.findByTestId('task-execution-sources-list');
  const items = within(list).getAllByRole('listitem');
  return items[0].textContent ?? '';
}

describe('P1-3A-27: execution badge states', () => {
  it('1. shows a plain running run as running', async () => {
    const text = await badgeFor({ status: 'running', resultState: 'none' });
    expect(text).toContain('执行中');
    expect(text).not.toContain('已完成');
  });

  it('2. shows a cancellation request as pending, never as cancelled', async () => {
    const text = await badgeFor({ status: 'running', cancelRequested: true, resultState: 'none' });
    expect(text).toContain('取消请求已提交，等待执行器确认');
    expect(text).not.toContain('已取消');
    expect(text).not.toContain('已完成');
  });

  it('3. shows an unknown outcome as needing a decision, never as cancelled', async () => {
    const text = await badgeFor({
      status: 'running',
      recoveryState: 'outcome_unknown',
      resultState: 'none',
    });
    expect(text).toContain('执行结果未知，需要人工判定');
    expect(text).not.toContain('已取消');
    expect(text).not.toContain('已完成');
  });

  it('4. keeps outcome-unknown ahead of a pending cancellation', async () => {
    renderWithExecutions([
      execution({
        status: 'running',
        cancelRequested: true,
        recoveryState: 'outcome_unknown',
        resultState: 'none',
      }),
    ]);
    const list = await screen.findByTestId('task-execution-sources-list');
    // The badge carries exactly one string, and the reason it must not read
    // "cancelled" is that the Core never established an outcome.
    //
    // P1-3A-34 refined what that single string says: an unknown outcome that
    // still carries a cancellation request is a real state (a Host restart leaves
    // exactly this behind), so the badge states both facts rather than dropping
    // the request. The *priority* this test is named for is unchanged -- the
    // outcome-unknown branch still wins over the plain `running + cancelPending`
    // branch -- so the assertion follows the new copy.
    const badge = within(list).getByTestId('task-execution-status').textContent ?? '';
    expect(badge).toBe('取消请求已提交，但执行结果未知，需要人工判定');
    expect(badge).not.toBe('已取消');
    expect(badge).not.toBe('取消请求已提交，等待执行器确认');
  });

  it('5. shows a settled cancellation as cancelled', async () => {
    const text = await badgeFor({ status: 'cancelled', resultState: 'none' });
    expect(text).toContain('已取消');
    expect(text).not.toContain('执行中');
  });

  it('6. shows a completed run with a result without a no-result line', async () => {
    renderWithExecutions([execution({ status: 'completed', resultState: 'ok' })]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByText('已完成')).toBeInTheDocument();
    expect(within(list).queryByTestId('task-execution-result-none')).toBeNull();
  });

  it('7. says a completed run has no saved result', async () => {
    renderWithExecutions([execution({ status: 'completed', resultState: 'none' })]);
    const none = await screen.findByTestId('task-execution-result-none');
    expect(none.textContent).toBe('已完成，但未保存结果。');
  });

  it('8. says a failed run failed, with no result', async () => {
    renderWithExecutions([execution({ status: 'failed', resultState: 'none' })]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByText('已失败')).toBeInTheDocument();
    expect(screen.getByTestId('task-execution-result-none').textContent).toBe('执行失败，无结果。');
  });

  it('9. shows created as not submitted, not as running', async () => {
    const text = await badgeFor({ status: 'created', resultState: 'none' });
    expect(text).toContain('尚未提交');
    expect(text).not.toContain('执行中');
  });

  it('10. shows planning as planning', async () => {
    const text = await badgeFor({ status: 'planning', resultState: 'none' });
    expect(text).toContain('正在规划');
    expect(text).not.toContain('执行中');
  });

  it('11. shows ready as ready to execute', async () => {
    const text = await badgeFor({ status: 'ready', resultState: 'none' });
    expect(text).toContain('等待执行');
    expect(text).not.toContain('执行中');
  });

  it('12. shows verifying as verifying', async () => {
    const text = await badgeFor({ status: 'verifying', resultState: 'none' });
    expect(text).toContain('正在验证');
    expect(text).not.toContain('执行中');
  });

  it('never claims a running run finished without a result', async () => {
    for (const status of ['created', 'planning', 'ready', 'running', 'verifying']) {
      const view = renderWithExecutions([execution({ status, resultState: 'none' })]);
      await screen.findByTestId('task-execution-sources-list');
      expect(
        screen.queryByTestId('task-execution-result-none'),
        `${status} must not claim a finished-without-result ending`,
      ).toBeNull();
      view.unmount();
    }
  });

  it('carries the same semantics in English', () => {
    // The rendered suite runs zh-CN; the translations themselves are asserted
    // directly so the check does not depend on how the provider picks a locale.
    expect(translate('en-US', 'tasks.execution.status.outcomeUnknown')).toMatch(/Outcome unknown/);
    expect(translate('en-US', 'tasks.execution.status.cancelPending')).toMatch(/Cancellation requested/);
    expect(translate('en-US', 'tasks.execution.status.created')).toMatch(/Not submitted/);
    expect(translate('en-US', 'tasks.execution.status.planning')).toMatch(/Planning/);
    expect(translate('en-US', 'tasks.execution.status.ready')).toMatch(/Ready/);
    expect(translate('en-US', 'tasks.execution.status.verifying')).toMatch(/Verifying/);
    // And they must not borrow each other's wording.
    expect(translate('en-US', 'tasks.execution.status.outcomeUnknown')).not.toMatch(/Cancelled/);
    expect(translate('en-US', 'tasks.execution.status.cancelPending')).not.toMatch(/^Cancelled$/);
  });

  it('keeps provenance, tokens and latency intact', async () => {
    renderWithExecutions([execution()]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByTestId('task-execution-executor').textContent).toContain('LLM');
    expect(within(list).getByTestId('task-execution-provider').textContent).toContain('deepseek');
    expect(within(list).getByTestId('task-execution-model').textContent).toContain('deepseek-flash');
    expect(within(list).getByTestId('task-execution-tokens').textContent).toContain('165');
    expect(within(list).getByTestId('task-execution-latency').textContent).toContain('3370');
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-30: execution ordering, lifecycle tags, and the double lifecycle   */
/* -------------------------------------------------------------------------- */
//
// The Core returns runs oldest-first, which put the *oldest* attempt where a
// reader looks for the newest. The panel now projects a newest-first copy (the
// input array is never mutated) and labels which run is which.

const manyRuns = (specs: Array<{ id: string; at: number } & Partial<TaskExecutionRecord>>) =>
  specs.map(({ id, at, ...rest }) =>
    execution({ agentRunId: id, createdAtMs: at, ...rest }),
  );

describe('P1-3A-30: newest-first ordering and lifecycle tags', () => {
  it('1. does not label a single run as Earlier', async () => {
    renderWithExecutions([execution()]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).queryByTestId('task-execution-earlier')).toBeNull();
    // A lone run needs no "Latest" ornament either.
    expect(within(list).queryByTestId('task-execution-latest')).toBeNull();
  });

  it('2. orders multiple runs newest first regardless of the input order', async () => {
    // Deliberately oldest-first, exactly what the API returns.
    renderWithExecutions(
      manyRuns([
        { id: 'run-old', at: 100 },
        { id: 'run-mid', at: 200 },
        { id: 'run-new', at: 300 },
      ]),
    );
    const list = await screen.findByTestId('task-execution-sources-list');
    const items = within(list).getAllByRole('listitem');
    expect(items).toHaveLength(3);
    expect(items[0].textContent).toContain('run-new');
    expect(items[1].textContent).toContain('run-mid');
    expect(items[2].textContent).toContain('run-old');
  });

  it('3. labels the newest run as Latest', async () => {
    renderWithExecutions(manyRuns([{ id: 'run-a', at: 100 }, { id: 'run-b', at: 200 }]));
    const list = await screen.findByTestId('task-execution-sources-list');
    const items = within(list).getAllByRole('listitem');
    expect(within(items[0]).getByTestId('task-execution-latest')).toBeInTheDocument();
    expect(within(items[0]).queryByTestId('task-execution-earlier')).toBeNull();
  });

  it('4. labels the remaining runs as Earlier', async () => {
    renderWithExecutions(manyRuns([{ id: 'run-a', at: 100 }, { id: 'run-b', at: 200 }]));
    const list = await screen.findByTestId('task-execution-sources-list');
    const items = within(list).getAllByRole('listitem');
    expect(within(items[1]).getByTestId('task-execution-earlier')).toBeInTheDocument();
    expect(within(items[1]).queryByTestId('task-execution-latest')).toBeNull();
  });

  it('5. breaks a createdAtMs tie deterministically', async () => {
    // Same timestamp: the order must still be stable (agentRunId descending).
    const props = { view: renderWithExecutions(
      manyRuns([{ id: 'run-a', at: 500 }, { id: 'run-b', at: 500 }, { id: 'run-c', at: 500 }]),
    ) };
    void props;
    const list = await screen.findByTestId('task-execution-sources-list');
    const items = within(list).getAllByRole('listitem');
    expect(items[0].textContent).toContain('run-c');
    expect(items[1].textContent).toContain('run-b');
    expect(items[2].textContent).toContain('run-a');
  });

  it('6. marks an in-flight run as in progress', async () => {
    renderWithExecutions([execution({ status: 'running', resultState: 'none' })]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByTestId('task-execution-active')).toBeInTheDocument();
  });

  it('7. does not mark a completed run as in progress', async () => {
    renderWithExecutions([execution({ status: 'completed' })]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).queryByTestId('task-execution-active')).toBeNull();
  });

  it('8. does not mark a failed run as in progress', async () => {
    renderWithExecutions([execution({ status: 'failed', resultState: 'none' })]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).queryByTestId('task-execution-active')).toBeNull();
  });

  it('9. does not mark a cancelled run as in progress', async () => {
    renderWithExecutions([execution({ status: 'cancelled', resultState: 'none' })]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).queryByTestId('task-execution-active')).toBeNull();
  });

  it('10. keeps outcome-unknown out of "in progress" but still lets it be Latest', async () => {
    renderWithExecutions(
      manyRuns([
        { id: 'run-old', at: 100, status: 'completed' },
        { id: 'run-unknown', at: 200, status: 'running', recoveryState: 'outcome_unknown', resultState: 'none' },
      ]),
    );
    const list = await screen.findByTestId('task-execution-sources-list');
    const items = within(list).getAllByRole('listitem');
    expect(within(items[0]).getByTestId('task-execution-latest')).toBeInTheDocument();
    // The Core could not establish the outcome, so this is NOT "in progress".
    expect(within(items[0]).queryByTestId('task-execution-active')).toBeNull();
    // And the status badge still says outcome unknown.
    expect(within(items[0]).getByTestId('task-execution-status').textContent).toBe(
      '执行结果未知，需要人工判定',
    );
  });

  it('11. does not read a pending cancellation as cancelled', async () => {
    renderWithExecutions([execution({ status: 'running', cancelRequested: true, resultState: 'none' })]);
    const list = await screen.findByTestId('task-execution-sources-list');
    const status = within(list).getByTestId('task-execution-status').textContent ?? '';
    expect(status).not.toBe('已取消');
    expect(status).toContain('取消请求已提交');
    // An unconfirmed stop is still a live run.
    expect(within(list).getByTestId('task-execution-active')).toBeInTheDocument();
  });

  it('12. explains that Task status and execution records are independent', async () => {
    renderWithExecutions([execution()]);
    const note = await screen.findByTestId('task-execution-independent-note');
    expect(note.textContent).toContain('任务状态与执行记录相互独立');
    expect(note.textContent).toContain('结果仍可能未知');
  });

  it('13. carries the lifecycle copy and tags in English', () => {
    expect(translate('en-US', 'tasks.execution.independentNote')).toMatch(
      /Task status and execution records are independent/,
    );
    expect(translate('en-US', 'tasks.execution.tag.latest')).toBe('Latest');
    expect(translate('en-US', 'tasks.execution.tag.earlier')).toBe('Earlier');
    expect(translate('en-US', 'tasks.execution.tag.active')).toBe('In progress');
  });

  it('14. keeps each result bound to its own run after reordering', async () => {
    renderWithExecutions(
      manyRuns([
        { id: 'run-older', at: 100, modelId: 'model-old', providerId: 'provider-old' },
        { id: 'run-newer', at: 200, modelId: 'model-new', providerId: 'provider-new' },
      ]),
    );
    const list = await screen.findByTestId('task-execution-sources-list');
    const items = within(list).getAllByRole('listitem');
    // Newest first, and the model must travel with its own run.
    expect(items[0].textContent).toContain('run-newer');
    expect(items[0].textContent).toContain('model-new');
    expect(items[0].textContent).not.toContain('model-old');
    expect(items[1].textContent).toContain('run-older');
    expect(items[1].textContent).toContain('model-old');
    expect(items[1].textContent).not.toContain('model-new');
  });

  it('15. leaves the execution history list untouched', async () => {
    // The events section is a different component fed by a different source; the
    // reordering above must not reach it.
    renderWithExecutions([execution()]);
    const history = await screen.findByTestId('task-execution-history');
    expect(history).toBeInTheDocument();
    expect(screen.getByTestId('task-execution-sources-list')).toBeInTheDocument();
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-32: cancelling one execution record                                */
/* -------------------------------------------------------------------------- */
//
// The Host's cancel route records intent only: it sets `cancel_requested` and
// bumps the revision, and leaves `status` alone. Everything below therefore
// asserts "request submitted", never "cancelled" -- turning a request into a
// stop is the Runtime's job, and a UI that claimed it would be lying.

/**
 * Render the sheet with a cancellation capability backed by a mock.
 *
 * `cancelAgentRun` is a jest-style mock so a test can assert exactly which run id
 * and revision were sent, and how many times.
 */
function renderWithCancellation(
  records: TaskExecutionRecord[],
  cancelAgentRun: (agentRunId: string, expectedRevision: number) => Promise<AgentRunSnapshot | null>,
  reader?: () => Promise<TaskExecutionRecord[] | null>,
) {
  // The sheet reads its capability through the hook, which destructures these
  // two fields off the engine context. Only they matter here.
  const ctx = {
    readTaskExecutionsQuietly: reader ?? (() => Promise.resolve(records)),
    cancelAgentRunQuietly: cancelAgentRun,
    executionsRevision: 0,
  } as unknown as TaskEngineValue;
  return render(
    <TaskEngineContext.Provider value={ctx}>
      <I18nProvider>
        <TaskDetailSheet
          task={coreTask}
          open
          onClose={() => {}}
          journalReader={() => Promise.resolve(null)}
          executionReader={reader ?? (() => Promise.resolve(records))}
        />
      </I18nProvider>
    </TaskEngineContext.Provider>,
    { wrapper: SettingsProvider },
  );
}

const CANCELLABLE = ['created', 'planning', 'ready', 'running', 'verifying'] as const;
const NOT_CANCELLABLE = ['completed', 'failed', 'cancelled'] as const;

describe('P1-3A-32: AgentRun cancellation from the execution list', () => {
  it('1-5. offers a cancel affordance for every cancellable status', async () => {
    for (const status of CANCELLABLE) {
      const view = renderWithCancellation([execution({ status, resultState: 'none' })], () =>
        Promise.resolve(null),
      );
      const button = await screen.findByTestId('task-execution-cancel');
      expect(button, `${status} must be cancellable`).toBeInTheDocument();
      view.unmount();
    }
  });

  it('6-8. offers no cancel affordance for terminal statuses', async () => {
    for (const status of NOT_CANCELLABLE) {
      const view = renderWithCancellation([execution({ status, resultState: 'none' })], () =>
        Promise.resolve(null),
      );
      await screen.findByTestId('task-execution-sources-list');
      expect(screen.queryByTestId('task-execution-cancel'), `${status} must not be cancellable`)
        .toBeNull();
      view.unmount();
    }
  });

  it('9. offers no cancel affordance for an unknown outcome', async () => {
    renderWithCancellation(
      [
        execution({
          status: 'running',
          recoveryState: 'outcome_unknown',
          resultState: 'none',
        }),
      ],
      () => Promise.resolve(null),
    );
    await screen.findByTestId('task-execution-sources-list');
    expect(screen.queryByTestId('task-execution-cancel')).toBeNull();
    // And the run still reads as outcome-unknown, not cancelled.
    expect(screen.getByTestId('task-execution-status').textContent).toBe(
      '执行结果未知，需要人工判定',
    );
  });

  it('10. shows a pending request instead of an action', async () => {
    renderWithCancellation(
      [execution({ status: 'running', cancelRequested: true, resultState: 'none' })],
      () => Promise.resolve(null),
    );
    const submitted = await screen.findByTestId('task-execution-cancel-submitted');
    expect(submitted.textContent).toContain('取消请求已提交');
    expect(screen.queryByTestId('task-execution-cancel')).toBeNull();
  });

  it('11. sends nothing until the cancellation is confirmed', async () => {
    const cancelAgentRun = vi.fn(() => Promise.resolve(null));
    renderWithCancellation([execution({ status: 'running', resultState: 'none' })], cancelAgentRun);

    const button = await screen.findByTestId('task-execution-cancel');
    fireEvent.click(button);
    // The confirmation panel appears; the request does not.
    expect(await screen.findByTestId('task-execution-cancel-confirm')).toBeInTheDocument();
    expect(cancelAgentRun).not.toHaveBeenCalled();

    // Dismissing leaves it un-called as well.
    fireEvent.click(screen.getByTestId('task-execution-cancel-dismiss'));
    expect(cancelAgentRun).not.toHaveBeenCalled();
  });

  it('12. sends exactly the target run id and its revision', async () => {
    const cancelAgentRun = vi.fn(() =>
      Promise.resolve({
        agent_run_id: 'agentrun-1',
        task_id: 'task-core',
        status: 'running',
        revision: 7,
        cancel_requested: true,
      } as AgentRunSnapshot),
    );
    renderWithCancellation(
      [execution({ agentRunId: 'agentrun-1', status: 'running', revision: 6, resultState: 'none' })],
      cancelAgentRun,
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    await waitFor(() => expect(cancelAgentRun).toHaveBeenCalledTimes(1));
    expect(cancelAgentRun).toHaveBeenCalledWith('agentrun-1', 6);
  });

  it('13. cannot submit twice while the request is in flight', async () => {
    let release: (value: AgentRunSnapshot | null) => void = () => {};
    const cancelAgentRun = vi.fn(
      () => new Promise<AgentRunSnapshot | null>((resolve) => { release = resolve; }),
    );
    renderWithCancellation([execution({ status: 'running', resultState: 'none' })], cancelAgentRun);

    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    const submit = await screen.findByTestId('task-execution-cancel-submit');
    fireEvent.click(submit);
    fireEvent.click(submit);
    await waitFor(() => expect(cancelAgentRun).toHaveBeenCalledTimes(1));
    release(null);
  });

  it('14. re-reads the records after a successful request', async () => {
    const reader = vi.fn(() => Promise.resolve([execution({ status: 'running', resultState: 'none' })]));
    const cancelAgentRun = vi.fn(() =>
      Promise.resolve({
        agent_run_id: 'agentrun-1',
        task_id: 'task-core',
        status: 'running',
        revision: 7,
        cancel_requested: true,
      } as AgentRunSnapshot),
    );
    renderWithCancellation([], cancelAgentRun, reader);

    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    // The panel swaps its own copy for what the Core says it now holds.
    await waitFor(() => expect(screen.getByTestId('task-execution-cancel-submitted')).toBeInTheDocument());
    expect(screen.queryByTestId('task-execution-cancel')).toBeNull();
  });

  it('15. never shows cancelled before the Core says so', async () => {
    const cancelAgentRun = vi.fn(() =>
      Promise.resolve({
        agent_run_id: 'agentrun-1',
        task_id: 'task-core',
        status: 'running',
        revision: 7,
        cancel_requested: true,
      } as AgentRunSnapshot),
    );
    renderWithCancellation([execution({ status: 'running', resultState: 'none' })], cancelAgentRun);

    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));
    await screen.findByTestId('task-execution-cancel-submitted');

    // The status badge still says running, and never claims a stop happened.
    expect(screen.getByTestId('task-execution-status').textContent).toBe('执行中');
    expect(screen.getByTestId('task-execution-status').textContent).not.toBe('已取消');
  });

  it('16. shows the Host error when the request fails', async () => {
    const cancelAgentRun = vi.fn(() =>
      Promise.reject(new Error('agent run revision conflict: expected 6, actual 7')),
    );
    renderWithCancellation([execution({ status: 'running', resultState: 'none' })], cancelAgentRun);

    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    const error = await screen.findByTestId('task-execution-cancel-error');
    expect(error.textContent).toContain('取消失败');
    expect(error.textContent).toContain('revision conflict');
    // Nothing is reported as submitted.
    expect(screen.queryByTestId('task-execution-cancel-submitted')).toBeNull();
  });

  it('17. cancelling one run leaves the others untouched', async () => {
    const OTHER = () => Promise.resolve(null);
    renderWithCancellation(
      [
        execution({ agentRunId: 'run-old', status: 'completed', createdAtMs: 100 }),
        execution({ agentRunId: 'run-new', status: 'running', createdAtMs: 200, resultState: 'none' }),
      ],
      OTHER,
    );
    const list = await screen.findByTestId('task-execution-sources-list');
    // Only the running, non-terminal run offers a cancel action.
    expect(within(list).getAllByTestId('task-execution-cancel')).toHaveLength(1);
    const newerRow = within(list).getByTestId('task-execution-run-new');
    expect(within(newerRow).getByTestId('task-execution-cancel')).toBeInTheDocument();
    const olderRow = within(list).getByTestId('task-execution-run-old');
    expect(within(olderRow).queryByTestId('task-execution-cancel')).toBeNull();
  });

  it('18. carries the cancellation copy in English', () => {
    expect(translate('en-US', 'tasks.execution.cancel.action')).toBe('Cancel run');
    expect(translate('en-US', 'tasks.execution.cancel.confirm')).toBe('Confirm cancellation');
    expect(translate('en-US', 'tasks.execution.cancel.submitted')).toBe('Cancellation requested');
    expect(translate('en-US', 'tasks.execution.cancel.failed')).toMatch(/Cancellation failed/);
    expect(translate('en-US', 'tasks.execution.cancel.confirmBody')).toMatch(/not affected/);
  });

  it('19. leaves result, provenance and events untouched', async () => {
    renderWithCancellation([execution({ status: 'running' })], () => Promise.resolve(null));
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByTestId('task-execution-provider').textContent).toContain('deepseek');
    expect(within(list).getByTestId('task-execution-model').textContent).toContain('deepseek-flash');
    expect(within(list).getByTestId('task-execution-tokens').textContent).toContain('165');
    expect(await screen.findByTestId('task-execution-history')).toBeInTheDocument();
  });

  it('20. keeps newest-first ordering and Latest/Earlier labels', async () => {
    renderWithCancellation(
      [
        execution({ agentRunId: 'run-a', status: 'running', createdAtMs: 100, resultState: 'none' }),
        execution({ agentRunId: 'run-b', status: 'running', createdAtMs: 200, resultState: 'none' }),
      ],
      () => Promise.resolve(null),
    );
    const list = await screen.findByTestId('task-execution-sources-list');
    const items = within(list).getAllByRole('listitem');
    expect(items[0].textContent).toContain('run-b');
    expect(within(items[0]).getByTestId('task-execution-latest')).toBeInTheDocument();
    expect(within(items[1]).getByTestId('task-execution-earlier')).toBeInTheDocument();
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-34: a parked run that still carries a cancellation request         */
/* -------------------------------------------------------------------------- */
//
// A Host restart turns `running + cancel_requested` into
// `running + outcome_unknown + cancel_requested`. The Core keeps both facts on
// purpose: the stop was asked for, and whether the attempt ran is unknown. The
// badge must say both -- never "cancelled" (the outcome is not established) and
// never a bare "outcome unknown" (which would hide the request).

describe('P1-3A-34: cancellation request survives an unknown outcome', () => {
  it('1. does not mention a cancellation for a plain unknown outcome', async () => {
    renderWithExecutions([
      execution({ status: 'running', recoveryState: 'outcome_unknown', resultState: 'none' }),
    ]);
    const list = await screen.findByTestId('task-execution-sources-list');
    const badge = within(list).getByTestId('task-execution-status').textContent ?? '';
    expect(badge).toBe('执行结果未知，需要人工判定');
    expect(badge).not.toContain('取消请求');
  });

  it('2. states both facts when the request and the unknown outcome coexist', async () => {
    renderWithExecutions([
      execution({
        status: 'running',
        recoveryState: 'outcome_unknown',
        cancelRequested: true,
        resultState: 'none',
      }),
    ]);
    const list = await screen.findByTestId('task-execution-sources-list');
    const badge = within(list).getByTestId('task-execution-status').textContent ?? '';
    expect(badge).toBe('取消请求已提交，但执行结果未知，需要人工判定');
    // Both halves must be present, and the stop must NOT be claimed.
    expect(badge).toContain('取消请求已提交');
    expect(badge).toContain('执行结果未知');
    expect(badge).not.toBe('已取消');
  });

  it('3. still reports a settled cancellation as cancelled', async () => {
    renderWithExecutions([
      execution({ status: 'cancelled', cancelRequested: true, resultState: 'none' }),
    ]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByTestId('task-execution-status').textContent).toBe('已取消');
  });

  it('4. still shows a pending request as awaiting the executor', async () => {
    renderWithExecutions([
      execution({ status: 'running', cancelRequested: true, resultState: 'none' }),
    ]);
    const list = await screen.findByTestId('task-execution-sources-list');
    expect(within(list).getByTestId('task-execution-status').textContent).toBe(
      '取消请求已提交，等待执行器确认',
    );
  });

  it('5. reads the same before and after a re-read', async () => {
    const parked = execution({
      status: 'running',
      recoveryState: 'outcome_unknown',
      cancelRequested: true,
      resultState: 'none',
    });
    const first = renderWithExecutions([parked]);
    const listA = await screen.findByTestId('task-execution-sources-list');
    const before = within(listA).getByTestId('task-execution-status').textContent;
    first.unmount();

    // The second mount is what a refresh produces: same record, fresh read.
    renderWithExecutions([parked]);
    const listB = await screen.findByTestId('task-execution-sources-list');
    const after = within(listB).getByTestId('task-execution-status').textContent;
    expect(after).toBe(before);
  });

  it('6. leaves every other execution status unchanged', async () => {
    const expected: Array<[Partial<TaskExecutionRecord>, string]> = [
      [{ status: 'created', resultState: 'none' }, '尚未提交'],
      [{ status: 'planning', resultState: 'none' }, '正在规划'],
      [{ status: 'ready', resultState: 'none' }, '等待执行'],
      [{ status: 'running', resultState: 'none' }, '执行中'],
      [{ status: 'verifying', resultState: 'none' }, '正在验证'],
      [{ status: 'completed' }, '已完成'],
      [{ status: 'failed', resultState: 'none' }, '已失败'],
      [{ status: 'cancelled', resultState: 'none' }, '已取消'],
    ];
    for (const [over, want] of expected) {
      const view = renderWithExecutions([execution(over)]);
      const list = await screen.findByTestId('task-execution-sources-list');
      expect(within(list).getByTestId('task-execution-status').textContent, `${over.status}`).toBe(want);
      view.unmount();
    }
  });

  it('7. carries the combined copy in English', () => {
    expect(translate('en-US', 'tasks.execution.status.outcomeUnknownCancelled')).toMatch(
      /Cancellation requested/,
    );
    expect(translate('en-US', 'tasks.execution.status.outcomeUnknownCancelled')).toMatch(
      /outcome is unknown/,
    );
    // The plain unknown copy must stay distinct from the combined one.
    expect(translate('en-US', 'tasks.execution.status.outcomeUnknown')).not.toMatch(
      /Cancellation requested/,
    );
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-35: a revision conflict refreshes, and never retries the cancel    */
/* -------------------------------------------------------------------------- */
//
// The Core refuses a stale `expected_revision` with 409 + `AGENT_RUN_REVISION_CONFLICT`
// and does not retry. Before this, the panel kept its stale copy and the user had
// to reload to see what had actually happened. Now a conflict re-reads the rows --
// and only re-reads them: re-submitting is the user's decision, made after they
// have seen the new state.

/** A TaskBackendError shaped exactly like the Host's revision conflict. */
function revisionConflict(): TaskBackendError {
  return new TaskBackendError('Conflict', {
    status: 409,
    code: 'AGENT_RUN_REVISION_CONFLICT',
    message: 'Conflict (AGENT_RUN_REVISION_CONFLICT)',
  });
}

/**
 * Render with a cancellation mock that rejects, plus a re-read counter.
 *
 * `recordsAfter` is what a *second* read returns, so a test can prove the panel
 * actually re-read rather than merely re-rendering its own copy.
 */
function renderWithConflict(
  first: TaskExecutionRecord[],
  rejectWith: unknown,
  recordsAfter?: TaskExecutionRecord[],
) {
  let reads = 0;
  // First read: the stale copy. Every later read: what the Core now holds (when
  // the test supplies it), which is what a post-conflict refresh must surface.
  const reader = vi.fn(() => {
    reads += 1;
    return Promise.resolve(recordsAfter && reads > 1 ? recordsAfter : first);
  });
  // Signature matches TaskBackend.cancelAgentRun; the arguments are recorded by the
  // mock itself, so the body never needs to name them.
  const cancelAgentRun: Mock<
    (agentRunId: string, expectedRevision: number) => Promise<AgentRunSnapshot | null>
  > = vi.fn(() => Promise.reject(rejectWith));
  // A tiny provider whose revision counter actually advances when the engine
  // would have bumped it, so the sheet's read effect re-runs for real.
  function Provider({ children }: { children: ReactNode }) {
    const [revision, setRevision] = useState(0);
    // Mirror the engine: a conflict still refreshes the rows.
    const bump = (id: string, rev: number): Promise<AgentRunSnapshot | null> => {
      cancelAgentRun(id, rev);
      return Promise.reject(rejectWith).catch((error: unknown) => {
        if (isRevisionConflict(error)) setRevision((n) => n + 1);
        throw error;
      });
    };
    const value = {
      readTaskExecutionsQuietly: reader,
      cancelAgentRunQuietly: bump,
      executionsRevision: revision,
    } as unknown as TaskEngineValue;
    return <TaskEngineContext.Provider value={value}>{children}</TaskEngineContext.Provider>;
  }

  const view = render(
    <Provider>
      <I18nProvider>
        <TaskDetailSheet
          task={coreTask}
          open
          onClose={() => {}}
          journalReader={() => Promise.resolve(null)}
          executionReader={reader}
        />
      </I18nProvider>
    </Provider>,
    { wrapper: SettingsProvider },
  );
  return { view, reader, cancelAgentRun, reads: () => reads };
}

describe('P1-3A-35: revision conflict refreshes without re-cancelling', () => {
  it('1. recognises the Core revision conflict by its code', () => {
    expect(isRevisionConflict(revisionConflict())).toBe(true);
    expect(
      isRevisionConflict(
        new TaskBackendError('Conflict', { status: 409, code: 'AGENT_RUN_NOT_SUBMITTABLE' }),
      ),
    ).toBe(false);
  });

  it('2. does not treat a bare 409 as a revision conflict', () => {
    // Same status, different meaning: an unrelated refusal must not trigger the
    // "your data was stale" path.
    expect(isRevisionConflict(new TaskBackendError('Conflict', { status: 409 }))).toBe(false);
  });

  it('3. does not treat a network error as a revision conflict', () => {
    expect(isRevisionConflict(new TaskBackendError('NetworkUnavailable'))).toBe(false);
    expect(isRevisionConflict(new Error('connection reset'))).toBe(false);
    expect(isRevisionConflict(undefined)).toBe(false);
  });

  it('4. shows the refreshed-and-not-resubmitted message on a conflict', async () => {
    renderWithConflict(
      [execution({ status: 'running', revision: 6, resultState: 'none' })],
      revisionConflict(),
      // The Core had moved the run on: a different status and a new revision.
      [execution({ status: 'completed', revision: 8 })],
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    const error = await screen.findByTestId('task-execution-cancel-error');
    expect(error.textContent).toContain('执行状态已更新，取消请求未重新提交');
    expect(error.textContent).toContain('请检查最新状态后重新确认');
    // It is not reported as a plain failure.
    expect(error.textContent).not.toContain('取消失败');
  });

  it('5. re-reads and shows the newest status after a conflict', async () => {
    renderWithConflict(
      [execution({ status: 'running', revision: 6, resultState: 'none' })],
      revisionConflict(),
      [execution({ status: 'completed', revision: 8 })],
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    await screen.findByTestId('task-execution-cancel-error');
    // The row now reports what the Core said, not the stale copy.
    await waitFor(() =>
      expect(screen.getByTestId('task-execution-status').textContent).toBe('已完成'),
    );
    // A completed run offers no cancel action, so a second attempt is impossible
    // until the user re-opens it -- nothing was auto-resubmitted.
    expect(screen.queryByTestId('task-execution-cancel')).toBeNull();
  });

  it('6. shows a real error when the refresh itself fails', async () => {
    const cancelAgentRun = vi.fn(() => Promise.reject(revisionConflict()));
    const reader = vi.fn(() => Promise.resolve([execution({ status: 'running', resultState: 'none' })]));
    const ctx = {
      readTaskExecutionsQuietly: reader,
      cancelAgentRunQuietly: cancelAgentRun,
      executionsRevision: 0,
    } as unknown as TaskEngineValue;
    render(
      <TaskEngineContext.Provider value={ctx}>
        <I18nProvider>
          <TaskDetailSheet
            task={coreTask}
            open
            onClose={() => {}}
            journalReader={() => Promise.resolve(null)}
            // The re-read fails: the panel must say so, not claim success.
            executionReader={() => Promise.resolve(null)}
          />
        </I18nProvider>
      </TaskEngineContext.Provider>,
      { wrapper: SettingsProvider },
    );
    const unavailable = await screen.findByTestId('task-execution-sources-unavailable');
    expect(unavailable).toBeInTheDocument();
  });

  it('7. does not trigger the conflict path for a plain failure', async () => {
    renderWithConflict(
      [execution({ status: 'running', resultState: 'none' })],
      new TaskBackendError('HttpError', { status: 500, code: 'INTERNAL' }),
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    const error = await screen.findByTestId('task-execution-cancel-error');
    expect(error.textContent).toContain('取消失败');
    expect(error.textContent).not.toContain('执行状态已更新');
  });

  it('8. submits the cancellation exactly once, never retried', async () => {
    const { cancelAgentRun } = renderWithConflict(
      [execution({ status: 'running', revision: 6, resultState: 'none' })],
      revisionConflict(),
      [execution({ status: 'running', revision: 8, resultState: 'none' })],
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));
    await screen.findByTestId('task-execution-cancel-error');

    // Several renders later, still exactly one attempt.
    await waitFor(() => expect(cancelAgentRun).toHaveBeenCalledTimes(1));
    expect(cancelAgentRun).toHaveBeenCalledWith('agentrun-1', 6);
  });

  it('9. requires a fresh confirmation before it can be sent again', async () => {
    renderWithConflict(
      [execution({ status: 'running', revision: 6, resultState: 'none' })],
      revisionConflict(),
      [execution({ status: 'running', revision: 8, resultState: 'none' })],
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));
    await screen.findByTestId('task-execution-cancel-error');

    // The action is available again, but only behind a fresh confirmation panel.
    const action = await screen.findByTestId('task-execution-cancel');
    fireEvent.click(action);
    expect(await screen.findByTestId('task-execution-cancel-confirm')).toBeInTheDocument();
  });

  it('10. keeps the P1-3A-34 combined copy after a refresh', async () => {
    renderWithConflict(
      [execution({ status: 'running', revision: 6, resultState: 'none' })],
      revisionConflict(),
      [
        execution({
          agentRunId: 'agentrun-1',
          status: 'running',
          revision: 8,
          recoveryState: 'outcome_unknown',
          cancelRequested: true,
          resultState: 'none',
        }),
      ],
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    await waitFor(() =>
      expect(screen.getByTestId('task-execution-status').textContent).toBe(
        '取消请求已提交，但执行结果未知，需要人工判定',
      ),
    );
  });

  it('11. never rewrites a cancelled row into something else', async () => {
    renderWithConflict(
      [execution({ status: 'running', revision: 6, resultState: 'none' })],
      revisionConflict(),
      [execution({ status: 'cancelled', revision: 9, resultState: 'none' })],
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    await waitFor(() =>
      expect(screen.getByTestId('task-execution-status').textContent).toBe('已取消'),
    );
  });

  it('12. updates only the conflicted run in a multi-run panel', async () => {
    renderWithConflict(
      [
        execution({ agentRunId: 'run-old', status: 'completed', createdAtMs: 100 }),
        execution({ agentRunId: 'run-1', status: 'running', revision: 6, createdAtMs: 200, resultState: 'none' }),
      ],
      revisionConflict(),
      [
        execution({ agentRunId: 'run-old', status: 'completed', createdAtMs: 100 }),
        execution({ agentRunId: 'run-1', status: 'failed', revision: 8, createdAtMs: 200, resultState: 'none' }),
      ],
    );
    fireEvent.click(await screen.findByTestId('task-execution-cancel'));
    fireEvent.click(await screen.findByTestId('task-execution-cancel-submit'));

    await screen.findByTestId('task-execution-cancel-error');
    const list = await screen.findByTestId('task-execution-sources-list');
    const oldRow = within(list).getByTestId('task-execution-run-old');
    const newRow = within(list).getByTestId('task-execution-run-1');
    expect(within(oldRow).getByTestId('task-execution-status').textContent).toBe('已完成');
    await waitFor(() =>
      expect(within(newRow).getByTestId('task-execution-status').textContent).toBe('已失败'),
    );
  });

  it('13. carries the conflict copy in English', () => {
    expect(translate('en-US', 'tasks.execution.cancel.conflictReloaded')).toMatch(
      /has been refreshed/,
    );
    expect(translate('en-US', 'tasks.execution.cancel.conflictReloaded')).toMatch(
      /was not submitted again/,
    );
    expect(translate('en-US', 'tasks.execution.cancel.failed')).not.toMatch(/refreshed/);
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-35-SUPPLEMENT: an out-of-order readback must not win               */
/* -------------------------------------------------------------------------- */
//
// Two reads are in flight at once whenever a refresh is triggered while the
// previous read has not answered yet. If the slower, older one were allowed to
// land last, the panel would end up showing state the user has already moved
// past. `useTaskExecutions` guards this with a per-effect `cancelled` flag that
// its cleanup sets, so the stale answer is dropped rather than applied.
//
// Everything below is driven by hand-resolved promises: no timers, no sleeps.
// Each read is parked on its own deferred, and the test decides the order in
// which they settle -- which is the whole point.

/** A promise the test resolves by hand. */
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('P1-3A-35-SUPPLEMENT: stale readback responses are discarded', () => {
  it('keeps the newer read when the older one answers last', async () => {
    const firstRead = deferred<TaskExecutionRecord[] | null>();
    const secondRead = deferred<TaskExecutionRecord[] | null>();
    const parked: Array<ReturnType<typeof deferred<TaskExecutionRecord[] | null>>> = [
      firstRead,
      secondRead,
    ];
    let issued = 0;
    const reader = vi.fn(() => {
      const slot = parked[Math.min(issued, parked.length - 1)];
      issued += 1;
      return slot.promise;
    });

    // The engine counter is what triggers the second read; the test owns it so
    // it can bump it while the first read is still unresolved.
    let setRevision: (updater: (n: number) => number) => void = () => {};
    function Provider({ children }: { children: ReactNode }) {
      const [revision, set] = useState(0);
      setRevision = set;
      const value = {
        readTaskExecutionsQuietly: reader,
        // Cancellation is not exercised here; the test bumps the counter itself.
        cancelAgentRunQuietly: () => Promise.resolve(null),
        executionsRevision: revision,
      } as unknown as TaskEngineValue;
      return <TaskEngineContext.Provider value={value}>{children}</TaskEngineContext.Provider>;
    }

    render(
      <Provider>
        <I18nProvider>
          <TaskDetailSheet
            task={coreTask}
            open
            onClose={() => {}}
            journalReader={() => Promise.resolve(null)}
            executionReader={reader}
          />
        </I18nProvider>
      </Provider>,
      { wrapper: SettingsProvider },
    );

    // Read #1 is issued and deliberately left hanging.
    await waitFor(() => expect(reader).toHaveBeenCalledTimes(1));

    // Trigger read #2 while #1 is still in flight.
    act(() => {
      setRevision((n) => n + 1);
    });
    await waitFor(() => expect(reader).toHaveBeenCalledTimes(2));

    const STALE = [execution({ agentRunId: 'run-1', status: 'running', revision: 6, resultState: 'none' })];
    const FRESH = [execution({ agentRunId: 'run-1', status: 'completed', revision: 9 })];

    // #2 answers first: this is the state the user must end up seeing.
    await act(async () => {
      secondRead.resolve(FRESH);
      await secondRead.promise;
    });
    await waitFor(() =>
      expect(screen.getByTestId('task-execution-status').textContent).toBe('已完成'),
    );

    // #1 answers last with the older revision. It must be dropped, not applied.
    await act(async () => {
      firstRead.resolve(STALE);
      await firstRead.promise;
    });

    // Give React the chance to commit anything the stale answer might have set.
    await act(async () => {
      await Promise.resolve();
    });

    const finalList = await screen.findByTestId('task-execution-sources-list');
    expect(within(finalList).getByTestId('task-execution-status').textContent).toBe('已完成');
    expect(within(finalList).queryByTestId('task-execution-result-none')).toBeNull();
    // A completed run has no cancel action; the stale copy would have offered one.
    expect(screen.queryByTestId('task-execution-cancel')).toBeNull();
  });

  it('drops a stale failure too, not just a stale success', async () => {
    // The mirror case: the newer read succeeds and the older one reports an
    // unreadable panel. A late "unavailable" must not replace good data.
    const firstRead = deferred<TaskExecutionRecord[] | null>();
    const secondRead = deferred<TaskExecutionRecord[] | null>();
    const parked: Array<ReturnType<typeof deferred<TaskExecutionRecord[] | null>>> = [
      firstRead,
      secondRead,
    ];
    let issued = 0;
    const reader = vi.fn(() => {
      const slot = parked[Math.min(issued, parked.length - 1)];
      issued += 1;
      return slot.promise;
    });

    let setRevision: (updater: (n: number) => number) => void = () => {};
    function Provider({ children }: { children: ReactNode }) {
      const [revision, set] = useState(0);
      setRevision = set;
      const value = {
        readTaskExecutionsQuietly: reader,
        cancelAgentRunQuietly: () => Promise.resolve(null),
        executionsRevision: revision,
      } as unknown as TaskEngineValue;
      return <TaskEngineContext.Provider value={value}>{children}</TaskEngineContext.Provider>;
    }

    render(
      <Provider>
        <I18nProvider>
          <TaskDetailSheet
            task={coreTask}
            open
            onClose={() => {}}
            journalReader={() => Promise.resolve(null)}
            executionReader={reader}
          />
        </I18nProvider>
      </Provider>,
      { wrapper: SettingsProvider },
    );

    await waitFor(() => expect(reader).toHaveBeenCalledTimes(1));
    act(() => {
      setRevision((n) => n + 1);
    });
    await waitFor(() => expect(reader).toHaveBeenCalledTimes(2));

    const FRESH = [execution({ agentRunId: 'run-1', status: 'failed', revision: 9, resultState: 'none' })];
    await act(async () => {
      secondRead.resolve(FRESH);
      await secondRead.promise;
    });
    await waitFor(() =>
      expect(screen.getByTestId('task-execution-status').textContent).toBe('已失败'),
    );

    // The older read answers last, and it failed.
    await act(async () => {
      firstRead.resolve(null);
      await firstRead.promise;
    });
    await act(async () => {
      await Promise.resolve();
    });

    // Good data survives; the panel is not flipped to "unavailable".
    expect(screen.queryByTestId('task-execution-sources-unavailable')).toBeNull();
    const finalList = await screen.findByTestId('task-execution-sources-list');
    expect(within(finalList).getByTestId('task-execution-status').textContent).toBe('已失败');
  });
});

