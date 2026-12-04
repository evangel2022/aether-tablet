/**
 * P1-3A-13: the create dialog must report a failure to *start execution*.
 *
 * Creating a Task and starting its AgentRun are separate writes. The dialog used
 * to close as soon as the Task write succeeded, so a run that was never created
 * -- or never submitted -- looked exactly like a healthy one. A user would see a
 * new row in the list and assume an AI was working on it.
 *
 * These tests drive the real component with a stubbed engine so each of the four
 * outcomes can be produced deterministically, and assert what the user can see:
 * whether the dialog closes, and whether the reason is on screen.
 */

import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { ReactNode } from 'react';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { TaskCreateDialog } from '@/components/tasks/TaskCreateDialog';
import type { CreateTaskResult, TaskExecutionOutcome } from '@/state/task-engine';
import type { TaskRecord } from '@/types';

/** A creation result the engine would return for a committed Task. */
function createdOk(execution: TaskExecutionOutcome): CreateTaskResult {
  const task = { id: 'task-1' } as TaskRecord;
  return { ok: true, task, execution };
}

const createTaskViaBackend = vi.fn<(input: unknown) => Promise<CreateTaskResult>>();

vi.mock('@/state/task-engine', async () => {
  const actual = await vi.importActual<typeof import('@/state/task-engine')>('@/state/task-engine');
  return {
    ...actual,
    useTaskEngine: () => ({ createTaskViaBackend }),
  };
});

function wrapper({ children }: { children: ReactNode }) {
  return (
    <SettingsProvider>
      <I18nProvider>{children}</I18nProvider>
    </SettingsProvider>
  );
}

function renderDialog(onClose = vi.fn(), onCreated = vi.fn()) {
  render(
    <TaskCreateDialog open onClose={onClose} onCreated={onCreated} />,
    { wrapper },
  );
  return { onClose, onCreated };
}

/**
 * Fill the required fields so submit is enabled.
 *
 * `fireEvent` rather than a raw `Event` because these inputs are React-
 * controlled: assigning `.value` alone does not update state, and the submit
 * button would stay disabled.
 */
function fillForm() {
  fireEvent.change(screen.getByTestId('task-create-title'), {
    target: { value: 'Review open tasks' },
  });
  fireEvent.change(screen.getByTestId('task-create-agent'), {
    target: { value: 'research' },
  });
}

async function submit() {
  fireEvent.click(screen.getByTestId('task-create-submit'));
}

describe('P1-3A-13: TaskCreateDialog reports execution outcomes', () => {
  it('closes when the Task and its AgentRun were both started', async () => {
    createTaskViaBackend.mockResolvedValueOnce(
      createdOk({ kind: 'submitted', agentRunId: 'agentrun-1' }),
    );
    const { onClose, onCreated } = renderDialog();
    fillForm();
    await submit();

    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(onCreated).toHaveBeenCalledWith('task-1');
    // A healthy chain shows no failure notice.
    expect(screen.queryByTestId('task-create-execution-failed')).toBeNull();
  });

  it('closes in demo mode, where there is no AgentRun concept', async () => {
    createTaskViaBackend.mockResolvedValueOnce(createdOk({ kind: 'demo' }));
    const { onClose } = renderDialog();
    fillForm();
    await submit();

    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(screen.queryByTestId('task-create-execution-failed')).toBeNull();
  });

  it('stays open and explains when the AgentRun could not be created', async () => {
    // The Task exists; nothing will ever execute. Closing here would leave the
    // user believing the opposite.
    createTaskViaBackend.mockResolvedValueOnce(
      createdOk({ kind: 'run-create-failed', reason: 'HttpError (500)' }),
    );
    const { onClose, onCreated } = renderDialog();
    fillForm();
    await submit();

    await waitFor(() => expect(screen.getByTestId('task-create-execution-failed')).toBeTruthy());
    expect(onClose).not.toHaveBeenCalled();
    // The Task *was* created, so the caller is still told about it.
    expect(onCreated).toHaveBeenCalledWith('task-1');

    const notice = screen.getByTestId('execution-outcome');
    expect(notice.getAttribute('data-execution')).toBe('run-create-failed');
    expect(screen.getByTestId('execution-outcome-reason').textContent).toContain('500');
  });

  it('stays open and keeps the run id when submit failed', async () => {
    createTaskViaBackend.mockResolvedValueOnce(
      createdOk({
        kind: 'run-submit-failed',
        agentRunId: 'agentrun-abc',
        reason: 'Conflict',
      }),
    );
    const { onClose } = renderDialog();
    fillForm();
    await submit();

    await waitFor(() => expect(screen.getByTestId('task-create-execution-failed')).toBeTruthy());
    expect(onClose).not.toHaveBeenCalled();

    expect(screen.getByTestId('execution-outcome').getAttribute('data-execution')).toBe(
      'run-submit-failed',
    );
    expect(screen.getByTestId('execution-outcome-run-id').textContent).toBe('agentrun-abc');
  });

  it('reports a Task creation failure without claiming anything ran', async () => {
    createTaskViaBackend.mockResolvedValueOnce({
      ok: false,
      errorKey: 'tasks.create.error.duplicate',
    });
    const { onClose, onCreated } = renderDialog();
    fillForm();
    await submit();

    await waitFor(() => expect(screen.getByTestId('task-create-error')).toBeTruthy());
    expect(onClose).not.toHaveBeenCalled();
    expect(onCreated).not.toHaveBeenCalled();
    // No Task, so there is nothing to report about execution.
    expect(screen.queryByTestId('task-create-execution-failed')).toBeNull();
  });

  it('does not let a creation failure masquerade as an execution failure', async () => {
    createTaskViaBackend.mockResolvedValueOnce({
      ok: false,
      errorKey: 'tasks.create.error.titleRequired',
    });
    renderDialog();
    fillForm();
    await submit();

    await waitFor(() => expect(screen.getByTestId('task-create-error')).toBeTruthy());
    // The two reports are mutually exclusive: one describes a Task that does not
    // exist, the other a Task that does.
    expect(screen.queryByTestId('task-create-execution-failed')).toBeNull();
  });

  it('clears a previous execution failure before a retry', async () => {
    createTaskViaBackend.mockResolvedValueOnce(
      createdOk({ kind: 'run-create-failed', reason: 'first attempt' }),
    );
    renderDialog();
    fillForm();
    await submit();
    await waitFor(() => expect(screen.getByTestId('task-create-execution-failed')).toBeTruthy());

    createTaskViaBackend.mockResolvedValueOnce(
      createdOk({ kind: 'submitted', agentRunId: 'agentrun-2' }),
    );
    createTaskViaBackend.mockClear();
    await submit();

    await waitFor(() =>
      expect(screen.queryByTestId('task-create-execution-failed')).toBeNull(),
    );
  });

  it('keeps the normal create-and-close behaviour intact', async () => {
    createTaskViaBackend.mockClear();
    createTaskViaBackend.mockResolvedValueOnce(
      createdOk({ kind: 'submitted', agentRunId: 'agentrun-1' }),
    );
    const { onClose, onCreated } = renderDialog();
    fillForm();
    await submit();

    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(createTaskViaBackend).toHaveBeenCalledTimes(1);
    expect(onCreated).toHaveBeenCalledWith('task-1');
  });
});
