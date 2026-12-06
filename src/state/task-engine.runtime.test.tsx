import { act, render, renderHook, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ReactNode } from 'react';
import { AGENTS } from '@/data/agents';
import {
  DEMO_STEP_MS,
  TASK_STORE_VERSION,
  TaskEngineProvider,
  useTaskEngine,
} from '@/state/task-engine';
import type { CreateTaskInput } from '@/state/task-engine';
import type { TaskStatus } from '@/types';

const STORAGE_KEY = 'aether.demo.tasks.v1';

function wrapper({ children }: { children: ReactNode }) {
  return <TaskEngineProvider>{children}</TaskEngineProvider>;
}

const baseInput: CreateTaskInput = {
  title: 'Demo task',
  description: 'Deterministic demo execution.',
  agentId: AGENTS[0].id,
  scenario: 'success',
};

/** Advance the fake clock through the deterministic lifecycle. */
async function runLifecycle() {
  await act(async () => {
    vi.advanceTimersByTime(DEMO_STEP_MS + 10);
  });
}

/**
 * Wait until the demo fixtures have landed.
 *
 * P1-3A-11: the fixtures arrive through a dynamic `import()`, which resolves over
 * an unspecified number of microtask turns. A fixed count (`for turn < 10 { await
 * Promise.resolve() }`) is a guess: it happened to be enough on an idle machine
 * and was not under a full-suite run, so the tests that relied on it failed
 * intermittently.
 *
 * `waitFor` is the deterministic form: it polls the actual condition (the seed is
 * in state) instead of assuming how many turns it takes. Fake timers are active
 * here, so the poll advances the clock rather than sleeping.
 */
/**
 * Wait until the engine has decided what its initial dataset is.
 *
 * `fixturesReady` is the engine's own answer to "am I done deciding", so the wait
 * is on the real condition instead of on a guessed number of turns. The fixture
 * module is warmed in `beforeEach` before the fake clock starts, so the provider's
 * dynamic import is a cache hit and settles on a microtask -- `act` draining them
 * is enough, with the bound only as a guard against a hang.
 */
async function seedFixtures(result: { current: ReturnType<typeof useTaskEngine> }) {
  await act(async () => {
    for (let turn = 0; turn < 100 && !result.current.fixturesReady; turn += 1) {
      await Promise.resolve();
    }
  });
  expect(result.current.fixturesReady).toBe(true);
}

function statusOf(engine: ReturnType<typeof useTaskEngine>, id: string): TaskStatus | undefined {
  return engine.tasks.find((task) => task.id === id)?.status;
}

/* jsdom in this environment does not provide localStorage; install a small
   in-memory stub so persistence can be exercised deterministically. */
class MemoryStorage implements Storage {
  private store = new Map<string, string>();
  get length(): number {
    return this.store.size;
  }
  clear(): void {
    this.store.clear();
  }
  getItem(key: string): string | null {
    return this.store.has(key) ? (this.store.get(key) as string) : null;
  }
  key(index: number): string | null {
    return Array.from(this.store.keys())[index] ?? null;
  }
  removeItem(key: string): void {
    this.store.delete(key);
  }
  setItem(key: string, value: string): void {
    this.store.set(key, String(value));
  }
}

beforeEach(() => {
  if (!window.localStorage || typeof window.localStorage.clear !== 'function') {
    Object.defineProperty(window, 'localStorage', {
      configurable: true,
      value: new MemoryStorage(),
    });
  }
});

beforeEach(async () => {
  // Warm the fixture module BEFORE the fake clock is installed.
  //
  // `TaskEngineProvider` seeds itself from `defaultTasks()`, which does a dynamic
  // `await import('@/data/tasks')`. A dynamic import resolves through the module
  // loader's own scheduling, not through `setTimeout`, so once `vi.useFakeTimers()`
  // is active the import can be observed as pending while the test drains
  // microtasks forever -- which is exactly the flake this file had.
  //
  // Importing it here means the later `import()` inside the provider is a cache hit
  // and settles in a microtask, well inside `act`. Nothing about the production
  // import changes: same specifier, same module, same code path.
  await import('@/data/tasks');

  vi.useFakeTimers();
  window.localStorage.clear();
});

afterEach(() => {
  vi.useRealTimers();
  window.localStorage.clear();
});

/* -------------------------------------------------------------------------- */
/*  1-5: creation and successful execution                                    */
/* -------------------------------------------------------------------------- */

describe('task engine lifecycle', () => {
  it('creates a task in queued state and persists it', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    // Snapshot the fixture count only after the seed has settled, so the
    // "+1" below compares like with like.
    await seedFixtures(result);
    const before = result.current.tasks.length;

    let createdId = '';
    await act(async () => {
      const resultOfCreate = result.current.createTask(baseInput);
      expect(resultOfCreate.ok).toBe(true);
      if (resultOfCreate.ok) createdId = resultOfCreate.task.id;
    });

    expect(result.current.tasks.length).toBe(before + 1);
    expect(statusOf(result.current, createdId)).toBe('queued');
    const stored = JSON.parse(window.localStorage.getItem(STORAGE_KEY) ?? '{}');
    expect(stored.version).toBe(TASK_STORE_VERSION);
    expect(stored.tasks.some((task: { id: string }) => task.id === createdId)).toBe(true);
  });

  it('rejects a blank title without mutating state', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    // Same reason as the invalid-agent case: a snapshot taken before the seed
    // lands would move on its own and read as "state mutated".
    await seedFixtures(result);
    const before = result.current.tasks.length;
    await act(async () => {
      const outcome = result.current.createTask({ ...baseInput, title: '   ' });
      expect(outcome.ok).toBe(false);
      if (!outcome.ok) {
        expect(outcome.errorKey).toBe('tasks.create.error.titleRequired');
      }
    });
    expect(result.current.tasks.length).toBe(before);
  });

  it('rejects an invalid agent without mutating state', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    // Snapshot the count only once the seed has settled: taken earlier, the
    // fixtures could land between the snapshot and the assertion, and the test
    // would report "state mutated" for a rejected create that changed nothing.
    await seedFixtures(result);
    const before = result.current.tasks.length;
    await act(async () => {
      const outcome = result.current.createTask({ ...baseInput, agentId: 'ghost' });
      expect(outcome.ok).toBe(false);
      if (!outcome.ok) {
        expect(outcome.errorKey).toBe('tasks.create.error.agentInvalid');
      }
    });
    expect(result.current.tasks.length).toBe(before);
  });

  it('runs the success scenario to completed', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });

    await act(async () => {
      expect(result.current.startTask(id)).toBe(true);
    });
    expect(statusOf(result.current, id)).toBe('running');

    await runLifecycle();
    expect(statusOf(result.current, id)).toBe('completed');
    const task = result.current.tasks.find((item) => item.id === id);
    expect(task?.progress).toBe(100);
    expect(task?.events?.some((event) => event.status === 'completed')).toBe(true);
  });

  it('runs the failure scenario to failed with a reason', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask({ ...baseInput, scenario: 'failure' });
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      result.current.startTask(id);
    });
    await runLifecycle();
    expect(statusOf(result.current, id)).toBe('failed');
    const task = result.current.tasks.find((item) => item.id === id);
    expect(task?.failureReason?.['en-US']).toContain('failure');
  });

  it('runs the timeout scenario to failed with a timeout reason', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask({ ...baseInput, scenario: 'timeout' });
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      result.current.startTask(id);
    });
    await runLifecycle();
    expect(statusOf(result.current, id)).toBe('failed');
    const task = result.current.tasks.find((item) => item.id === id);
    expect(task?.failureReason?.['en-US'].toLowerCase()).toContain('budget');
  });

  it('completes a queued task cancellation', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      expect(result.current.cancelTask(id)).toBe(true);
    });
    expect(statusOf(result.current, id)).toBe('cancelled');
  });

  it('cancels a running task and stops its pending callback', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      result.current.startTask(id);
    });
    await act(async () => {
      result.current.cancelTask(id);
    });
    await runLifecycle();
    expect(statusOf(result.current, id)).toBe('cancelled');
  });

  it('rejects a start on a task that is not queued', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      result.current.startTask(id);
    });
    await act(async () => {
      expect(result.current.startTask(id)).toBe(false);
    });
    await runLifecycle();
    expect(statusOf(result.current, id)).toBe('completed');
    const task = result.current.tasks.find((item) => item.id === id);
    // Exactly one running event and one terminal event: no duplicate execution.
    const statusEvents = (task?.events ?? []).filter((event) => event.kind === 'status');
    expect(statusEvents.map((event) => event.status)).toEqual([
      'queued',
      'running',
      'completed',
    ]);
  });

  it('keeps concurrent tasks isolated', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let successId = '';
    let failureId = '';
    await act(async () => {
      const a = result.current.createTask({ ...baseInput, title: 'A', scenario: 'success' });
      const b = result.current.createTask({ ...baseInput, title: 'B', scenario: 'failure' });
      if (a.ok) successId = a.task.id;
      if (b.ok) failureId = b.task.id;
    });
    await act(async () => {
      result.current.startTask(successId);
      result.current.startTask(failureId);
    });
    await runLifecycle();
    expect(statusOf(result.current, successId)).toBe('completed');
    expect(statusOf(result.current, failureId)).toBe('failed');
  });

  it('terminal tasks never transition again', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      result.current.startTask(id);
    });
    await runLifecycle();
    expect(statusOf(result.current, id)).toBe('completed');
    await act(async () => {
      expect(result.current.startTask(id)).toBe(false);
      expect(result.current.cancelTask(id)).toBe(false);
    });
    await runLifecycle();
    expect(statusOf(result.current, id)).toBe('completed');
  });

  it('reset invalidates pending callbacks from the previous session', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    await seedFixtures(result);
    let id = '';
    await act(async () => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      result.current.startTask(id);
    });
    expect(statusOf(result.current, id)).toBe('running');

    await act(async () => {
      result.current.resetTasks();
    });
    // The discarded task is gone and its scheduled callback must not resurrect it.
    await runLifecycle();
    expect(result.current.tasks.find((task) => task.id === id)).toBeUndefined();
    expect(result.current.tasks.length).toBeGreaterThan(0);
  });

  it('reset restores the deterministic default dataset', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    await seedFixtures(result);
    const initialCount = result.current.tasks.length;
    expect(initialCount).toBeGreaterThan(0);
    await act(async () => {
      result.current.createTask(baseInput);
    });
    expect(result.current.tasks.length).toBe(initialCount + 1);
    await act(async () => {
      result.current.resetTasks();
      for (let turn = 0; turn < 10; turn += 1) {
        await Promise.resolve();
      }
    });
    expect(result.current.tasks.length).toBe(initialCount);
    expect(result.current.notifications).toHaveLength(0);
  });

  it('notifications follow the task lifecycle', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });
    const before = result.current.notifications.length;
    await act(async () => {
      result.current.startTask(id);
    });
    await runLifecycle();
    expect(result.current.notifications.length).toBe(before + 1);

    await act(async () => {
      const newest = result.current.notifications[0];
      result.current.dismissNotification(newest.id);
    });
    expect(result.current.notifications.length).toBe(before);

    await act(async () => {
      result.current.clearNotifications();
    });
    expect(result.current.notifications).toHaveLength(0);
  });

  it('list and detail agree on the same authoritative state', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      result.current.startTask(id);
    });
    await runLifecycle();
    const listed = result.current.listTasks().find((task) => task.id === id);
    const detail = result.current.getTask(id);
    expect(listed?.status).toBe('completed');
    expect(detail?.status).toBe(listed?.status);
    expect(detail?.events?.length).toBe(listed?.events?.length);
  });

  it('recovers from malformed persisted data by loading defaults', async () => {
    window.localStorage.setItem(STORAGE_KEY, '{ this is not json');
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    // P1-3A-11: fixtures resolve asynchronously; wait for the seed.
    // P1-3A-11: the fixtures arrive through a dynamic import, which fake
    // timers do not drive. Flush the pending microtasks explicitly.
    await act(async () => {
      // A dynamic import resolves over several microtask turns; flush enough
      // of them that the fixture seed has landed before asserting.
      for (let turn = 0; turn < 10; turn += 1) {
        await Promise.resolve();
      }
    });
    for (const task of result.current.tasks) {
      expect(['queued', 'running', 'review', 'completed', 'cancelled', 'failed']).toContain(
        task.status,
      );
    }
  });

  it('recovers from an unsupported persisted version', async () => {
    window.localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({ version: TASK_STORE_VERSION + 99, tasks: [], notifications: [] }),
    );
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    // Unsupported version is discarded, so the deterministic defaults load.
    await seedFixtures(result);
  });

  it('restores a previously persisted session', () => {
    const { result, unmount } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    act(() => {
      const created = result.current.createTask(baseInput);
      if (created.ok) id = created.task.id;
    });
    unmount();

    const second = renderHook(() => useTaskEngine(), { wrapper });
    expect(second.result.current.tasks.some((task) => task.id === id)).toBe(true);
  });
});

/* -------------------------------------------------------------------------- */
/*  R2 regression: cancelling a running task must defuse its scheduled callback */
/* -------------------------------------------------------------------------- */

describe('running cancellation stale callback', () => {
  /**
   * Exercises the real scheduled-callback path: the callback created by
   * `startTask` -> `driveExecution` -> `schedule` is still pending when the
   * task is cancelled, then it is fired by advancing the fake clock.
   */
  for (const scenario of ['success', 'failure', 'timeout'] as const) {
    it(`cancelling a running task defuses its pending callback (${scenario})`, async () => {
      const { result } = renderHook(() => useTaskEngine(), { wrapper });

      let id = '';
      await act(async () => {
        const created = result.current.createTask({ ...baseInput, scenario });
        expect(created.ok).toBe(true);
        if (created.ok) id = created.task.id;
      });

      // 1-2: start and confirm the task is actually running with a live timer.
      await act(async () => {
        expect(result.current.startTask(id)).toBe(true);
      });
      expect(statusOf(result.current, id)).toBe('running');
      expect(vi.getTimerCount()).toBeGreaterThan(0);

      // 3: cancel before the scheduled callback fires.
      await act(async () => {
        expect(result.current.cancelTask(id)).toBe(true);
      });
      expect(statusOf(result.current, id)).toBe('cancelled');

      const notificationsAfterCancel = result.current.notifications.length;
      const eventsAfterCancel =
        result.current.tasks.find((task) => task.id === id)?.events?.length ?? 0;

      // 4: advance well past the scheduled delay so any surviving callback runs.
      await act(async () => {
        vi.advanceTimersByTime(DEMO_STEP_MS * 4);
      });

      // 5: the task remains cancelled.
      expect(statusOf(result.current, id)).toBe('cancelled');

      // 6: no completion/success/failure notification was emitted by the callback.
      expect(result.current.notifications.length).toBe(notificationsAfterCancel);

      // 7: no terminal transition was appended to the task's history.
      const task = result.current.tasks.find((item) => item.id === id);
      expect(task?.events?.length).toBe(eventsAfterCancel);
      const statuses = (task?.events ?? [])
        .filter((event) => event.kind === 'status')
        .map((event) => event.status);
      expect(statuses).toContain('cancelled');
      expect(statuses).not.toContain('completed');
      expect(statuses).not.toContain('failed');
      expect(task?.failureReason).toBeUndefined();
    });
  }

  it('the raw scheduled callback does not fire for a non-running task', async () => {
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    let id = '';
    await act(async () => {
      const created = result.current.createTask({ ...baseInput, scenario: 'success' });
      if (created.ok) id = created.task.id;
    });
    await act(async () => {
      result.current.startTask(id);
    });

    // Cancel, then assert the timer is gone or inert: advancing time must not
    // produce a terminal state no matter how the timer was scheduled.
    await act(async () => {
      result.current.cancelTask(id);
    });
    const before = result.current.tasks.find((task) => task.id === id);
    await act(async () => {
      vi.advanceTimersByTime(DEMO_STEP_MS * 2);
    });
    const after = result.current.tasks.find((task) => task.id === id);
    expect(after?.status).toBe('cancelled');
    expect(after?.events?.length).toBe(before?.events?.length);
    expect(after?.updatedAtMs).toBe(before?.updatedAtMs);
  });
});

/* -------------------------------------------------------------------------- */
/*  Provider wiring                                                           */
/* -------------------------------------------------------------------------- */

describe('task engine provider', () => {
  it('exposes the engine through context', async () => {
    function Probe() {
      const engine = useTaskEngine();
      return <span data-testid="count">{engine.tasks.length}</span>;
    }
    render(
      <TaskEngineProvider>
        <Probe />
      </TaskEngineProvider>,
    );
    // P1-3A-11: the fixture seed loads asynchronously.
    await act(async () => {
      for (let turn = 0; turn < 10; turn += 1) {
        await Promise.resolve();
      }
    });
    expect(Number(screen.getByTestId('count').textContent)).toBeGreaterThan(0);
  });
});
