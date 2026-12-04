/**
 * P0-7.4: "stop" must reach the real Host.
 *
 * The Tasks page previously routed every stop through the demo executor, so in
 * `core` mode a stop either did nothing or mutated local state that the Host
 * never saw. Stop now issues `POST /api/v1/tasks/{id}/cancel`, which the Host
 * revision-checks and persists as a real `cancelled` terminal state.
 *
 * Only stop is implemented. Pause/resume would need a `paused` TaskStatus (a
 * Migration + protocol change) and delete would need to remove rows the
 * append-only `event_journal` trigger forbids deleting; both are reported as
 * BLOCKED rather than faked.
 */
import { render, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { TaskEngineProvider, useTaskEngine } from '@/state/task-engine';

interface Captured {
  method: string;
  path: string;
  body?: unknown;
}

let captured: Captured[];
let cancelStatus: number;

function jsonResponse(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => 'application/json' },
    json: async () => body,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

const QUEUED = {
  task_id: 'task-stop-1',
  run_id: 'run-1',
  agent_id: 'research',
  title: 'stoppable task',
  description: '',
  status: 'queued' as const,
  revision: 2,
  created_at_ms: 1_700_000_000_000,
  updated_at_ms: 1_700_000_000_000,
  provenance: { kind: 'simulated' as const, provider_id: 'aether-host-api' },
};

const CANCELLED = { ...QUEUED, status: 'cancelled' as const, revision: 3 };

class MemoryStorage implements Storage {
  private store = new Map<string, string>();
  get length(): number {
    return this.store.size;
  }
  clear(): void {
    this.store.clear();
  }
  getItem(key: string): string | null {
    return this.store.get(key) ?? null;
  }
  key(index: number): string | null {
    return [...this.store.keys()][index] ?? null;
  }
  removeItem(key: string): void {
    this.store.delete(key);
  }
  setItem(key: string, value: string): void {
    this.store.set(key, value);
  }
}

beforeEach(() => {
  captured = [];
  cancelStatus = 200;
  vi.stubGlobal('localStorage', new MemoryStorage());
  (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
    VITE_TASK_BACKEND: 'core',
    VITE_CORE_ORIGIN: 'http://127.0.0.1:4173',
  };

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      const path = url.replace(/^https?:\/\/[^/]+/, '');
      let body: unknown;
      if (typeof init?.body === 'string') {
        try { body = JSON.parse(init.body); } catch { body = init.body; }
      }
      captured.push({ method: init?.method ?? 'GET', path, body });

      if (path === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'tok', token_type: 'Bearer' });
      }
      if (path.endsWith('/cancel')) {
        if (cancelStatus !== 200) {
          return jsonResponse({ error: { code: 'REVISION_CONFLICT' } }, cancelStatus);
        }
        // Command responses wrap the Task: { outcome, task }.
        return jsonResponse({ outcome: 'committed', final_result_known: true, replayed: false, task: CANCELLED });
      }
      if (path.startsWith('/api/v1/tasks')) {
        return jsonResponse({
          system_revision: 1,
          items: [QUEUED],
          has_more: false,
          next_cursor: null,
          total: 1,
        });
      }
      return jsonResponse({ error: { code: 'UNKNOWN' } }, 404);
    }),
  );
});

function renderEngine() {
  let api: ReturnType<typeof useTaskEngine> | null = null;
  function Probe() {
    api = useTaskEngine();
    return <span data-testid="n">{api.tasks.length}</span>;
  }
  render(
    <SettingsProvider>
      <I18nProvider>
        <TaskEngineProvider>
          <Probe />
        </TaskEngineProvider>
      </I18nProvider>
    </SettingsProvider>,
  );
  return () => api;
}

describe('P0-7.4: stop reaches the Host', () => {
  it('issues POST /tasks/{id}/cancel with a revision', async () => {
    const engine = renderEngine();
    await waitFor(() => expect(engine()!.tasks.length).toBe(1));

    const result = await engine()!.cancelTaskViaBackend('task-stop-1');
    expect(result?.status).toBe('cancelled');

    const cancelCall = captured.find((c) => c.path.endsWith('/cancel'));
    expect(cancelCall).toBeTruthy();
    expect(cancelCall!.method).toBe('POST');
    const body = cancelCall!.body as Record<string, unknown>;
    // The Host requires all three; a missing revision would be rejected.
    expect(body.expected_revision).toBe(2);
    expect(typeof body.idempotency_key).toBe('string');
    expect(typeof body.request_id).toBe('string');
  });

  it('reflects the cancelled state in the Task list', async () => {
    const engine = renderEngine();
    await waitFor(() => expect(engine()!.tasks.length).toBe(1));

    await engine()!.cancelTaskViaBackend('task-stop-1');
    await waitFor(() => {
      expect(engine()!.tasks[0].status).toBe('cancelled');
    });
  });

  it('publishes an error and does not report success when the Host refuses', async () => {
    cancelStatus = 409;
    const engine = renderEngine();
    await waitFor(() => expect(engine()!.tasks.length).toBe(1));

    const result = await engine()!.cancelTaskViaBackend('task-stop-1');
    expect(result).toBeNull();
    // ctionError is React state, so it lands on the next render.
    await waitFor(() => expect(engine()!.actionError).toBeTruthy());
    // The row must NOT have been flipped to cancelled locally.
    expect(engine()!.tasks[0].status).toBe('queued');
  });

  it('sends no cancel request for an unknown Task id', async () => {
    const engine = renderEngine();
    await waitFor(() => expect(engine()!.tasks.length).toBe(1));

    const result = await engine()!.cancelTaskViaBackend('no-such-task');
    expect(result).toBeNull();
    expect(captured.some((c) => c.path.endsWith('/cancel'))).toBe(false);
  });
});

describe('P0-7.4: pause/resume and delete are not faked', () => {
  it('exposes no pause/resume capability', async () => {
    const engine = renderEngine();
    await waitFor(() => expect(engine()).not.toBeNull());
    // There is no paused TaskStatus in the protocol, so there is deliberately
    // no engine method that could pretend to pause.
    const api = engine() as unknown as Record<string, unknown>;
    expect(api.pauseTask).toBeUndefined();
    expect(api.resumeTask).toBeUndefined();
  });

  it('exposes no delete capability', async () => {
    const engine = renderEngine();
    await waitFor(() => expect(engine()).not.toBeNull());
    const api = engine() as unknown as Record<string, unknown>;
    expect(api.deleteTask).toBeUndefined();
    expect(api.removeTask).toBeUndefined();
  });
});
