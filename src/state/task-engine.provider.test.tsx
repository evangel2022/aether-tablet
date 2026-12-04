/**
 * P0-4A: TaskEngineProvider behaviour under each backend mode.
 *
 * These render the real provider (no UI components) and drive it through its
 * public context, proving the *engine* — not just the backend — obeys the mode
 * semantics.
 */

import { describe, expect, it, vi, afterEach } from 'vitest';
import { act, renderHook, waitFor } from '@testing-library/react';
import type { ReactNode } from 'react';
import { TaskEngineProvider, useTaskEngine } from '@/state/task-engine';
import type { TaskSnapshot } from '@/core/generated/protocol';

const wrapper = ({ children }: { children: ReactNode }) => (
  <TaskEngineProvider>{children}</TaskEngineProvider>
);

const setEnv = (env: Record<string, string>) => {
  (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = env;
};

afterEach(() => {
  delete (globalThis as { __AETHER_ENV__?: unknown }).__AETHER_ENV__;
  vi.unstubAllEnvs();
  vi.restoreAllMocks();
});

function stubHost(task: TaskSnapshot) {
  const calls: Array<{ method: string; path: string }> = [];
  const impl = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
    const url = new URL(String(input));
    const method = (init?.method ?? 'GET').toUpperCase();
    calls.push({ method, path: url.pathname });
    const json = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), { status });
    if (url.pathname === '/api/v1/bootstrap') {
      return json({ session_token: 'tok', token_type: 'Bearer', api_version: 1, origin: 'http://127.0.0.1:4173' });
    }
    if (method === 'POST' && url.pathname === '/api/v1/tasks') {
      return json({ outcome: 'committed', final_result_known: true, replayed: false, task }, 201);
    }
    if (method === 'GET' && url.pathname === '/api/v1/tasks') {
      return json({ system_revision: 1, items: [task], has_more: false, next_cursor: null, total: 1 });
    }
    if (method === 'GET' && url.pathname === `/api/v1/tasks/${task.task_id}`) {
      return json(task);
    }
    return json({ error: { code: 'NOT_FOUND' } }, 404);
  }) as unknown as typeof fetch;
  return { impl, calls };
}

/** A minimal AgentRun body the parser accepts. */
function agentRunBody(overrides: Record<string, unknown> = {}) {
  return {
    agent_run_id: 'agentrun-core-1',
    task_id: 'task-core-1',
    status: 'created',
    revision: 1,
    cancel_requested: false,
    created_at_ms: 1,
    updated_at_ms: 1,
    started_at_ms: null,
    finished_at_ms: null,
    failure_code: null,
    metadata_json: '{}',
    recovery_state: null,
    attempt_id: null,
    ...overrides,
  };
}

/**
 * A Host stub that also answers the two AgentRun writes (P1-3A-8).
 *
 * `create`/`submit` can each be made to fail so the three-write chain can be
 * exercised at every seam; `calls` records every request so a test can prove a
 * duplicate write never happened.
 */
function stubHostWithRuns(options: {
  task?: TaskSnapshot;
  createStatus?: number;
  createBody?: unknown;
  createRevision?: number;
  submitStatus?: number;
  submitBody?: unknown;
} = {}) {
  const task = options.task ?? SERVER_TASK;
  const calls: Array<{ method: string; path: string; body: unknown }> = [];
  const impl = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
    const url = new URL(String(input));
    const method = (init?.method ?? 'GET').toUpperCase();
    const raw = init?.body;
    calls.push({
      method,
      path: url.pathname,
      body: typeof raw === 'string' ? JSON.parse(raw) : undefined,
    });
    const json = (body: unknown, status = 200) =>
      new Response(JSON.stringify(body), { status });

    if (url.pathname === '/api/v1/bootstrap') {
      return json({ session_token: 'tok', token_type: 'Bearer', api_version: 1, origin: 'http://127.0.0.1:4173' });
    }
    if (method === 'POST' && url.pathname === '/api/v1/tasks') {
      return json({ outcome: 'committed', final_result_known: true, replayed: false, task }, 201);
    }
    if (method === 'GET' && url.pathname === '/api/v1/tasks') {
      return json({ system_revision: 1, items: [task], has_more: false, next_cursor: null, total: 1 });
    }
    if (method === 'GET' && url.pathname === `/api/v1/tasks/${task.task_id}`) {
      return json(task);
    }
    if (method === 'POST' && url.pathname === `/api/v1/tasks/${task.task_id}/agent-runs`) {
      if (options.createStatus && options.createStatus !== 201) {
        return json(options.createBody ?? { error: { code: 'X', message: 'no', retryable: false } }, options.createStatus);
      }
      return json(
        options.createBody ?? agentRunBody({ revision: options.createRevision ?? 1 }),
        201,
      );
    }
    if (method === 'POST' && url.pathname === '/api/v1/agent-runs/agentrun-core-1/submit') {
      if (options.submitStatus && options.submitStatus !== 200) {
        return json(options.submitBody ?? { error: { code: 'X', message: 'no', retryable: false } }, options.submitStatus);
      }
      return json(options.submitBody ?? agentRunBody({ status: 'ready', revision: 3 }), 200);
    }
    return json({ error: { code: 'NOT_FOUND' } }, 404);
  }) as unknown as typeof fetch;
  return { impl, calls };
}

const SERVER_TASK: TaskSnapshot = {
  task_id: 'task-core-1',
  run_id: 'run-core-1',
  agent_id: 'research',
  title: 'Server task',
  description: '',
  status: 'review',
  provenance: { kind: 'simulated', provider_id: 'aether-host-api' },
  revision: 9,
  created_at_ms: 1000,
  updated_at_ms: 2000,
};

describe('P0-4A: engine in demo mode', () => {
  it('reports demo as the backend kind', async () => {
    setEnv({ VITE_TASK_BACKEND: 'demo' });
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    expect(result.current.backendKind).toBe('demo');
  });

  it('create uses the demo path and preserves the simulated executor', async () => {
    setEnv({ VITE_TASK_BACKEND: 'demo' });
    const { result } = renderHook(() => useTaskEngine(), { wrapper });

    const created = await act(async () =>
      result.current.createTaskViaBackend({
        title: 'Demo task',
        description: '',
        agentId: 'research',
        scenario: 'success',
      }),
    );
    if (!created?.ok) throw new Error('create failed: ' + JSON.stringify(created));

    // The demo engine stays synchronous and still drives execution.
    let started = false;
    act(() => {
      started = result.current.startTask(created.task.id);
    });
    expect(started).toBe(true);
    expect(result.current.tasks.find((t) => t.id === created.task.id)?.status).toBe('running');
  });

  it('refresh reads the demo store', async () => {
    setEnv({ VITE_TASK_BACKEND: 'demo' });
    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    // P1-3A-11: the demo fixtures seed through a dynamic import. Wait for that
    // seed to land before measuring, otherwise `before` can capture a mid-load
    // count and the comparison then fails for a reason that has nothing to do
    // with `refresh`. `waitFor` polls on real timers (this file uses no fake
    // ones), so it settles the load instead of guessing a flush count.
    await waitFor(() => expect(result.current.tasks.length).toBeGreaterThan(0));
    const before = result.current.tasks.length;
    await result.current.refresh();
    // Demo store is the engine state itself, so the count is stable.
    expect(result.current.tasks.length).toBe(before);
    expect(result.current.backendError).toBeNull();
  });
});

describe('P0-4A: engine in core mode', () => {
  it('create calls the Rust Host and adopts the returned task', async () => {
    setEnv({ VITE_TASK_BACKEND: 'core', VITE_CORE_ORIGIN: 'http://127.0.0.1:48712' });
    const { impl, calls } = stubHost(SERVER_TASK);
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    expect(result.current.backendKind).toBe('core');

    const created = await result.current.createTaskViaBackend({
      title: 'ignored local title',
      description: 'desc',
      agentId: 'research',
      scenario: 'success',
    });
    if (!created?.ok) throw new Error('create failed: ' + JSON.stringify(created));

    // The server's task id and status are adopted verbatim.
    expect(created.task.id).toBe(SERVER_TASK.task_id);
    expect(created.task.status).toBe('review');
    expect(calls.some((c) => c.method === 'POST' && c.path === '/api/v1/tasks')).toBe(true);
  });

  it('startTask refuses in core mode and never simulates', async () => {
    setEnv({ VITE_TASK_BACKEND: 'core', VITE_CORE_ORIGIN: 'http://127.0.0.1:48712' });
    // A queued task: this is the only state where the demo executor could act,
    // so it is the state in which core mode must refuse.
    const queued: TaskSnapshot = { ...SERVER_TASK, status: 'queued' };
    const { impl } = stubHost(queued);
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    const created = await act(async () =>
      result.current.createTaskViaBackend({
        title: 'x',
        description: '',
        agentId: 'research',
        scenario: 'success',
      }),
    );
    if (!created?.ok) throw new Error('create failed: ' + JSON.stringify(created));

    // Core tasks are driven by Rust Core only: start is refused.
    let started = true;
    act(() => {
      started = result.current.startTask(created.task.id);
    });
    expect(started).toBe(false);
    // And the task's status is untouched (no fabricated 'running').
    expect(result.current.tasks.find((t) => t.id === created.task.id)?.status).toBe('queued');
    expect(String(result.current.actionError)).toMatch(/core/i);
  });

  it('get reads the server task', async () => {
    setEnv({ VITE_TASK_BACKEND: 'core', VITE_CORE_ORIGIN: 'http://127.0.0.1:48712' });
    const { impl, calls } = stubHost(SERVER_TASK);
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    const found = await result.current.getTaskViaBackend(SERVER_TASK.task_id);
    expect(found?.id).toBe(SERVER_TASK.task_id);
    expect(found?.status).toBe('review');
    expect(calls.some((c) => c.path === `/api/v1/tasks/${SERVER_TASK.task_id}`)).toBe(true);
  });

  it('a failing host surfaces an error and keeps existing tasks', async () => {
    setEnv({ VITE_TASK_BACKEND: 'core', VITE_CORE_ORIGIN: 'http://127.0.0.1:48712' });
    const failing = vi.fn(async () => {
      throw new TypeError('ECONNREFUSED');
    }) as unknown as typeof fetch;
    vi.stubGlobal('fetch', failing);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    const before = result.current.tasks.length;

    await expect(result.current.refresh()).rejects.toThrow();
    await waitFor(() => expect(result.current.backendError).toContain('NetworkUnavailable'));
    // Existing data is preserved, not replaced with an empty list.
    expect(result.current.tasks.length).toBe(before);
  });

  it('a failed create leaves no phantom task', async () => {
    setEnv({ VITE_TASK_BACKEND: 'core', VITE_CORE_ORIGIN: 'http://127.0.0.1:48712' });
    const failing = vi.fn(async (input: string | URL | Request) => {
      const path = new URL(String(input)).pathname;
      if (path === '/api/v1/bootstrap') {
        return new Response(
          JSON.stringify({ session_token: 'tok', token_type: 'Bearer', api_version: 1, origin: 'http://127.0.0.1:4173' }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ error: { code: 'INVALID_REQUEST' } }), { status: 400 });
    }) as unknown as typeof fetch;
    vi.stubGlobal('fetch', failing);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    const before = result.current.tasks.length;

    const created = await result.current.createTaskViaBackend({
      title: 'should not appear',
      description: '',
      agentId: 'research',
      scenario: 'success',
    });
    expect(created.ok).toBe(false);
    expect(result.current.tasks.length).toBe(before);
    expect(result.current.tasks.some((t) => t.title['en-US'] === 'should not appear')).toBe(false);
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-8: Task creation drives exactly one AgentRun                        */
/* -------------------------------------------------------------------------- */
//
// The product decision is that creating a Task starts it. These tests own the
// consequences of that: exactly one run, submitted once, with the revision the
// Host actually returned -- and a truthful outcome when any of the three writes
// fails.

const CORE_ENV = { VITE_TASK_BACKEND: 'core', VITE_CORE_ORIGIN: 'http://127.0.0.1:48712' };

const createInput = {
  title: 'Run me',
  description: 'desc',
  agentId: 'research',
  scenario: 'success' as const,
};

function runCalls(calls: Array<{ method: string; path: string }>) {
  return calls.filter(
    (c) => c.path.includes('/agent-runs') && c.method === 'POST',
  );
}

describe('P1-3A-8: automatic AgentRun on Core Task creation', () => {
  it('creates and submits exactly one run after the Task', async () => {
    setEnv(CORE_ENV);
    const { impl, calls } = stubHostWithRuns();
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    const created = await act(async () => result.current.createTaskViaBackend(createInput));

    if (!created?.ok) throw new Error('create failed: ' + JSON.stringify(created));

    const writes = runCalls(calls);
    expect(writes.map((c) => c.path)).toEqual([
      '/api/v1/tasks/task-core-1/agent-runs',
      '/api/v1/agent-runs/agentrun-core-1/submit',
    ]);
    expect(created.execution).toEqual({
      kind: 'submitted',
      agentRunId: 'agentrun-core-1',
    });
  });

  it('submits with the revision the create call returned, not a hardcoded 1', async () => {
    // A Host free to start runs at any revision makes a guessed value a bug that
    // only shows up as a spurious conflict in production.
    setEnv(CORE_ENV);
    const { impl, calls } = stubHostWithRuns({ createRevision: 5 });
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    await act(async () => result.current.createTaskViaBackend(createInput));

    const submit = calls.find((c) => c.path.endsWith('/submit'));
    expect(submit?.body).toEqual({ expected_revision: 5 });
  });

  it('sends the run id it generated, and a fresh one per Task', async () => {
    setEnv(CORE_ENV);
    const { impl, calls } = stubHostWithRuns();
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    await act(async () => result.current.createTaskViaBackend(createInput));
    await act(async () => result.current.createTaskViaBackend(createInput));

    const creates = calls.filter((c) => c.path.endsWith('/agent-runs'));
    const ids = creates.map((c) => (c as unknown as { body: { agent_run_id: string } }).body.agent_run_id);
    expect(ids).toHaveLength(2);
    expect(ids[0]).toMatch(/^agentrun-/);
    expect(new Set(ids).size).toBe(2);
  });

  it('a repeated click during creation does not create a second run', async () => {
    // The guard is the engine's own `creatingRef`: the second call is refused
    // before it reaches the network, so no duplicate Task and no duplicate run.
    setEnv(CORE_ENV);
    const { impl, calls } = stubHostWithRuns();
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    await act(async () => {
      const first = result.current.createTaskViaBackend(createInput);
      const second = result.current.createTaskViaBackend(createInput);
      const [a, b] = await Promise.all([first, second]);
      expect(a?.ok).toBe(true);
      expect(b?.ok).toBe(false);
    });

    expect(runCalls(calls)).toHaveLength(2); // exactly one create + one submit
  });
});

describe('P1-3A-8: partial failure never claims more than happened', () => {
  it('does not create a run when the Task itself fails', async () => {
    setEnv(CORE_ENV);
    const failTask = vi.fn(async () => new Response('{}', { status: 500 })) as unknown as typeof fetch;
    vi.stubGlobal('fetch', failTask);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    const created = await act(async () => result.current.createTaskViaBackend(createInput));

    expect(created?.ok).toBe(false);
    // Nothing was written beyond the failed attempt.
    const paths = (failTask as unknown as { mock: { calls: unknown[][] } }).mock.calls.map(
      (c) => String(c[0]),
    );
    expect(paths.some((p) => p.includes('/agent-runs'))).toBe(false);
  });

  it('keeps the Task and reports the run was never created', async () => {
    setEnv(CORE_ENV);
    const { impl } = stubHostWithRuns({
      createStatus: 500,
      createBody: { error: { code: 'BOOM', message: 'no', retryable: false } },
    });
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    const created = await act(async () => result.current.createTaskViaBackend(createInput));

    // The Task is real and must stay visible; only execution is missing.
    if (!created?.ok) throw new Error('the Task itself succeeded');
    expect(created.execution.kind).toBe('run-create-failed');
    expect(result.current.tasks.some((t) => t.id === 'task-core-1')).toBe(true);
  });

  it('keeps the run id when submit fails, and never creates a second run', async () => {
    setEnv(CORE_ENV);
    const { impl, calls } = stubHostWithRuns({
      submitStatus: 409,
      submitBody: { error: { code: 'AGENT_RUN_REVISION_CONFLICT', message: 'stale', retryable: false } },
    });
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    const created = await act(async () => result.current.createTaskViaBackend(createInput));

    if (!created?.ok) throw new Error('the Task itself succeeded');
    expect(created.execution.kind).toBe('run-submit-failed');
    if (created.execution.kind === 'run-submit-failed') {
      // The id is retained so the run can be found again -- replacing it with a
      // fresh run would leave an orphan and could execute twice.
      expect(created.execution.agentRunId).toBe('agentrun-core-1');
    }
    // Exactly one create and one submit: no retry, no second run.
    expect(runCalls(calls)).toHaveLength(2);
  });

  it('does not retry a submit that failed', async () => {
    setEnv(CORE_ENV);
    const { impl, calls } = stubHostWithRuns({
      submitStatus: 429,
      submitBody: { error: { code: 'RATE_LIMITED', message: 'slow down', retryable: true } },
    });
    vi.stubGlobal('fetch', impl);

    const { result } = renderHook(() => useTaskEngine(), { wrapper });
    await act(async () => result.current.createTaskViaBackend(createInput));

    const submits = calls.filter((c) => c.path.endsWith('/submit'));
    expect(submits).toHaveLength(1);
  });
});
