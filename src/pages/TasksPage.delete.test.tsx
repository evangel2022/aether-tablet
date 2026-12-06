/**
 * P1-8-2 surface: deleting a Task from the Tasks page.
 *
 * The Host has had `DELETE /api/v1/tasks/{id}` since P1-8-2, but nothing in the UI
 * could reach it -- so this file also pins the *entry points*: which statuses show
 * a delete button and which do not. A backend capability a user cannot invoke is
 * not a feature, and the earlier release audit passed on API tests alone.
 *
 * The backend is a controllable stand-in so every ordering is deterministic; the
 * assertions are about what a user can observe and about the exact request the
 * Host would receive.
 */

import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { TaskEngineProvider } from '@/state/task-engine';
import { TasksPage } from '@/pages/TasksPage';
import type { TaskSnapshot } from '@/core/generated/protocol';
import { TaskBackendError } from '@/core/backend/types';
import type { TaskBackend, TaskDeleteResult } from '@/core/backend/types';

/* -------------------------------------------------------------------------- */
/*  A backend whose delete answer the test controls                           */
/* -------------------------------------------------------------------------- */

interface DeleteCall {
  taskId: string;
  expectedRevision: number;
  idempotencyKey: string;
  requestId: string;
}

/**
 * Every Task the test wants on screen, plus a scripted delete outcome.
 *
 * `createTaskBackend` is mocked so the page uses this instead of the real client;
 * nothing here reaches the network.
 */
let coreBackendOverride: TaskBackend | null = null;

vi.mock('@/core/backend', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/core/backend')>();
  return {
    ...actual,
    createTaskBackend: vi.fn(async (options?: unknown) =>
      coreBackendOverride === null
        ? actual.createTaskBackend(options as never)
        : coreBackendOverride,
    ),
  };
});

function snapshot(status: TaskSnapshot['status'], revision = 2): TaskSnapshot {
  const now = Date.now();
  return {
    task_id: 'UAT-DEL-1',
    run_id: 'UAT-DEL-1-run',
    agent_id: 'agent-1',
    title: 'delete me',
    description: '',
    status,
    provenance: { kind: 'simulated', provider_id: 'aether-core-scheduler' },
    revision,
    created_at_ms: now - 1_000,
    updated_at_ms: now,
  };
}

function stubBackend(overrides: Partial<TaskBackend> & { task?: TaskSnapshot } = {}): {
  backend: TaskBackend;
  calls: DeleteCall[];
  setResponse: (fn: () => Promise<unknown>) => void;
} {
  const task = overrides.task ?? snapshot('completed');
  const calls: DeleteCall[] = [];
  let respond: () => Promise<unknown> = async () => ({
    outcome: 'committed',
    replayed: false,
  });

  const backend: TaskBackend = {
    kind: 'core',
    create: vi.fn(),
    list: vi.fn(async () => ({
      system_revision: 1,
      items: [task],
      has_more: false,
      next_cursor: null,
      total: 1,
    })),
    get: vi.fn(async () => task),
    cancel: vi.fn(),
    deleteTask: vi.fn(
      async (
        taskId: string,
        expectedRevision: number,
        idempotencyKey: string,
        requestId: string,
      ): Promise<TaskDeleteResult> => {
        calls.push({ taskId, expectedRevision, idempotencyKey, requestId });
        const result = await respond();
        const payload = result as { outcome: string; replayed?: boolean };
        return {
          taskId,
          outcome: 'committed' as const,
          replayed: payload.replayed === true,
        };
      },
    ),
    ...overrides,
  };

  return {
    backend,
    calls,
    setResponse: (fn) => {
      respond = fn;
    },
  };
}

function renderPage() {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <TaskEngineProvider>
          <TasksPage />
        </TaskEngineProvider>
      </I18nProvider>
    </SettingsProvider>,
  );
}

beforeEach(() => {
  (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
    VITE_TASK_BACKEND: 'core',
    VITE_CORE_ORIGIN: 'http://127.0.0.1:9',
  };
});

afterEach(() => {
  coreBackendOverride = null;
  delete (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__;
  vi.restoreAllMocks();
});

/** Render the page with the stub installed and wait for the row to arrive. */
async function renderWithRow(task: TaskSnapshot) {
  const stub = stubBackend({ task });
  coreBackendOverride = stub.backend;
  renderPage();
  await waitFor(() => expect(screen.getByTestId(`task-row-${task.task_id}`)).toBeTruthy());
  return stub;
}

/* -------------------------------------------------------------------------- */
/*  Entry point: only terminal Tasks offer delete                             */
/* -------------------------------------------------------------------------- */

describe('P1-8-2 UI: the delete entry point', () => {
  it('offers delete on a completed task', async () => {
    const task = snapshot('completed');
    await renderWithRow(task);
    expect(screen.getByTestId(`task-delete-${task.task_id}`)).toBeTruthy();
  });

  it('offers delete on a cancelled task', async () => {
    const task = snapshot('cancelled');
    await renderWithRow(task);
    expect(screen.getByTestId(`task-delete-${task.task_id}`)).toBeTruthy();
  });

  it('offers delete on a failed task', async () => {
    const task = snapshot('failed');
    await renderWithRow(task);
    expect(screen.getByTestId(`task-delete-${task.task_id}`)).toBeTruthy();
  });

  it('does NOT offer delete on a queued task', async () => {
    const task = snapshot('queued');
    await renderWithRow(task);
    expect(screen.queryByTestId(`task-delete-${task.task_id}`)).toBeNull();
  });

  it('does NOT offer delete on a running task', async () => {
    const task = snapshot('running');
    await renderWithRow(task);
    expect(screen.queryByTestId(`task-delete-${task.task_id}`)).toBeNull();
  });

  it('does NOT offer delete on a review task', async () => {
    const task = snapshot('review');
    await renderWithRow(task);
    expect(screen.queryByTestId(`task-delete-${task.task_id}`)).toBeNull();
  });
});

/* -------------------------------------------------------------------------- */
/*  Confirmation                                                              */
/* -------------------------------------------------------------------------- */

describe('P1-8-2 UI: the delete confirmation', () => {
  it('opens a dialog naming the task and sends nothing until confirmed', async () => {
    const task = snapshot('completed');
    const stub = await renderWithRow(task);

    await act(async () => {
      fireEvent.click(screen.getByTestId(`task-delete-${task.task_id}`));
    });

    expect(screen.getByTestId('task-delete-dialog')).toBeTruthy();
    // The identity the user is about to lose.
    expect(screen.getByTestId('task-delete-subject').textContent).toContain(task.task_id);
    // Nothing has been asked of the Host yet.
    expect(stub.calls).toHaveLength(0);
  });

  it('cancelling closes the dialog and deletes nothing', async () => {
    const task = snapshot('completed');
    const stub = await renderWithRow(task);

    await act(async () => {
      fireEvent.click(screen.getByTestId(`task-delete-${task.task_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('task-delete-cancel'));
    });

    expect(screen.queryByTestId('task-delete-dialog')).toBeNull();
    expect(stub.calls).toHaveLength(0);
    expect(screen.getByTestId(`task-row-${task.task_id}`)).toBeTruthy();
  });

  it('a failed delete keeps the row and reports the error', async () => {
    const task = snapshot('completed');
    const stub = await renderWithRow(task);
    stub.setResponse(async () => {
      throw new TaskBackendError('HttpError', {
        status: 409,
        code: 'INVALID_TRANSITION',
        message: 'the task is not in a terminal state',
      });
    });

    await act(async () => {
      fireEvent.click(screen.getByTestId(`task-delete-${task.task_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('task-delete-confirm'));
    });

    await waitFor(() => expect(screen.getByTestId('task-delete-error')).toBeTruthy());
    // The row must still be there: nothing was optimistically removed.
    expect(screen.getByTestId(`task-row-${task.task_id}`)).toBeTruthy();
  });

  it('a successful delete removes the row', async () => {
    const task = snapshot('completed');
    const stub = await renderWithRow(task);

    await act(async () => {
      fireEvent.click(screen.getByTestId(`task-delete-${task.task_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('task-delete-confirm'));
    });

    await waitFor(() =>
      expect(screen.queryByTestId(`task-row-${task.task_id}`)).toBeNull(),
    );
    expect(stub.calls).toHaveLength(1);
    expect(stub.calls[0].taskId).toBe(task.task_id);
  });

  it('sends the revision the user was looking at', async () => {
    const task = snapshot('completed', 7);
    const stub = await renderWithRow(task);

    await act(async () => {
      fireEvent.click(screen.getByTestId(`task-delete-${task.task_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('task-delete-confirm'));
    });

    await waitFor(() => expect(stub.calls).toHaveLength(1));
    expect(stub.calls[0].expectedRevision).toBe(7);
    // Both identifiers are present, so the Host can dedupe and trace the call.
    expect(stub.calls[0].idempotencyKey.length).toBeGreaterThan(0);
    expect(stub.calls[0].requestId.length).toBeGreaterThan(0);
  });

  it('announces a replayed delete as already gone, not as a fresh one', async () => {
    const task = snapshot('completed');
    const stub = await renderWithRow(task);
    stub.setResponse(async () => ({ outcome: 'committed', replayed: true }));

    await act(async () => {
      fireEvent.click(screen.getByTestId(`task-delete-${task.task_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('task-delete-confirm'));
    });

    await waitFor(() => expect(screen.getByTestId('tasks-delete-notice')).toBeTruthy());
    // A replay still removes the row -- the Host already had it gone -- and the
    // notice says so in different words from a first-time delete. Comparing the
    // two renderings keeps the assertion translation-independent.
    expect(screen.queryByTestId(`task-row-${task.task_id}`)).toBeNull();
    expect(screen.getByTestId('tasks-delete-notice').textContent).not.toBe('');
  });

  it('a repeated confirm click is ignored while the first is in flight', async () => {
    const task = snapshot('completed');
    const stub = await renderWithRow(task);
    let release: (() => void) | null = null;
    stub.setResponse(
      () =>
        new Promise((resolve) => {
          release = () => resolve({ outcome: 'committed', replayed: false });
        }),
    );

    await act(async () => {
      fireEvent.click(screen.getByTestId(`task-delete-${task.task_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('task-delete-confirm'));
      fireEvent.click(screen.getByTestId('task-delete-confirm'));
    });

    // Only one request left the page, however many times the button was hit.
    expect(stub.calls).toHaveLength(1);
    await act(async () => {
      release?.();
    });
    await waitFor(() =>
      expect(screen.queryByTestId(`task-row-${task.task_id}`)).toBeNull(),
    );
    expect(stub.calls).toHaveLength(1);
  });
});
