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

const SERVER_TASK: TaskSnapshot = {
  task_id: 'task-core-1',
  run_id: 'run-core-1',
  agent_id: 'research',
  title: 'Server task',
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
