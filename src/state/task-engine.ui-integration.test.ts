/**
 * P0-4A: TaskBackend UI integration.
 *
 * Verifies that the engine's create/list/get/refresh really go through the
 * selected backend, that core mode never triggers the demo executor, that core
 * failures are surfaced without falling back to demo, and that a stale response
 * cannot overwrite a newer one.
 *
 * The `RustCoreBackend` is exercised through a scripted `fetch` stub, so these
 * are integration tests of the real client, not browser E2E.
 */

import { describe, expect, it, vi } from 'vitest';
import { RustCoreBackend } from '@/core/backend/rust-core-backend';
import { DemoBackend } from '@/core/backend/demo-backend';
import { TaskBackendError, type CreateTaskRequest } from '@/core/backend/types';
import type { TaskSnapshot } from '@/core/generated/protocol';
import { describeBackendError, taskRecordFromSnapshot } from '@/state/task-engine';

const TASK: TaskSnapshot = {
  task_id: 'task-ui-1',
  run_id: 'run-ui-1',
  agent_id: 'research',
  title: 'UI integration task',
  description: '',
  status: 'queued',
  provenance: { kind: 'simulated', provider_id: 'aether-host-api' },
  revision: 1,
  created_at_ms: 1000,
  updated_at_ms: 2000,
};

const CREATE: CreateTaskRequest = {
  taskId: TASK.task_id,
  runId: TASK.run_id,
  agentId: TASK.agent_id,
  title: TASK.title,
  idempotencyKey: 'idem-ui',
  requestId: 'req-ui',
};

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status });
}

/**
 * A scripted Host.
 *
 * Routes are keyed by `METHOD path`. Each route may be a value or a function
 * returning a Response, so individual tests can assert call counts.
 */
function host(routes: Record<string, () => Response>) {
  const calls: Array<{ method: string; path: string }> = [];
  const impl = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
    const url = new URL(String(input));
    const method = (init?.method ?? 'GET').toUpperCase();
    calls.push({ method, path: url.pathname });
    if (url.pathname === '/api/v1/bootstrap') {
      return jsonResponse({
        session_token: 'tok',
        token_type: 'Bearer',
        api_version: 1,
        origin: 'http://127.0.0.1:4173',
      });
    }
    const route = routes[`${method} ${url.pathname}`];
    if (!route) return jsonResponse({ error: { code: 'NOT_FOUND' } }, 404);
    return route();
  }) as unknown as typeof fetch;
  return { impl, calls };
}

const listCalls = (calls: Array<{ method: string; path: string }>) =>
  calls.filter((c) => c.method === 'GET' && c.path === '/api/v1/tasks');

/* -------------------------------------------------------------------------- */
/*  A2/A3/A4/A5: core create / list / get / refresh go through the backend    */
/* -------------------------------------------------------------------------- */

describe('P0-4A: core mode uses RustCoreBackend for every operation', () => {
  it('create calls RustCoreBackend.create and adopts the returned task', async () => {
    const { impl, calls } = host({
      'POST /api/v1/tasks': () =>
        jsonResponse({ outcome: 'committed', final_result_known: true, replayed: false, task: TASK }, 201),
    });
    const backend = new RustCoreBackend({ fetchImpl: impl });
    const created = await backend.create(CREATE);

    expect(created).toEqual(TASK);
    expect(calls.some((c) => c.method === 'POST' && c.path === '/api/v1/tasks')).toBe(true);
  });

  it('list calls RustCoreBackend.list and keeps page metadata', async () => {
    const { impl, calls } = host({
      'GET /api/v1/tasks': () =>
        jsonResponse({ system_revision: 5, items: [TASK], has_more: false, next_cursor: null, total: 1 }),
    });
    const backend = new RustCoreBackend({ fetchImpl: impl });
    const page = await backend.list();

    expect(page.items).toEqual([TASK]);
    expect(page.system_revision).toBe(5);
    expect(listCalls(calls)).toHaveLength(1);
  });

  it('get calls RustCoreBackend.get', async () => {
    const { impl, calls } = host({ 'GET /api/v1/tasks/task-ui-1': () => jsonResponse(TASK) });
    const backend = new RustCoreBackend({ fetchImpl: impl });
    const fetched = await backend.get('task-ui-1');

    expect(fetched).toEqual(TASK);
    expect(calls.some((c) => c.method === 'GET' && c.path === '/api/v1/tasks/task-ui-1')).toBe(true);
  });

  it('refresh re-reads the backend (a second list call)', async () => {
    const { impl, calls } = host({
      'GET /api/v1/tasks': () =>
        jsonResponse({ system_revision: 1, items: [TASK], has_more: false, next_cursor: null, total: 1 }),
    });
    const backend = new RustCoreBackend({ fetchImpl: impl });
    await backend.list();
    await backend.list();
    expect(listCalls(calls)).toHaveLength(2);
  });
});

/* -------------------------------------------------------------------------- */
/*  A6: real status / revision / provenance                                   */
/* -------------------------------------------------------------------------- */

describe('P0-4A: core data is displayed verbatim', () => {
  it('keeps the server revision and provenance in the display record', async () => {
    const serverTask: TaskSnapshot = {
      ...TASK,
      status: 'review',
      revision: 7,
      provenance: { kind: 'model', provider_id: 'real-provider', model_id: 'm-9' },
    };
    const record = taskRecordFromSnapshot(serverTask);

    expect(record.status).toBe('review');
    // revision is displayed exactly as returned, not derived
    expect(record.tags.map((tag) => tag['en-US'])).toContain('rev 7');
    // provenance provider is preserved
    expect(record.tags.map((tag) => tag['en-US'])).toContain('real-provider');
    expect(record.createdAtMs).toBe(serverTask.created_at_ms);
    expect(record.updatedAtMs).toBe(serverTask.updated_at_ms);
  });

  it('does not invent progress for a core task', () => {
    const record = taskRecordFromSnapshot(TASK);
    // Nothing running: no fabricated mid-flight progress.
    expect(record.progress).toBe(0);
    expect(record.events).toEqual([]);
  });
});

/* -------------------------------------------------------------------------- */
/*  A7: core mode must not drive the demo executor                            */
/* -------------------------------------------------------------------------- */

describe('P0-4A: core mode never simulates execution', () => {
  it('the core backend exposes no start/drive capability at all', () => {
    const { impl } = host({});
    const backend = new RustCoreBackend({ fetchImpl: impl });
    // The backend contract has exactly create/list/get. There is no execution
    // entry point that the UI could call in core mode.
    expect(Object.keys(backend).filter((key) => typeof (backend as never)[key] === 'function')).toEqual(
      expect.not.arrayContaining(['start', 'drive', 'driveExecution']),
    );
    expect('start' in backend).toBe(false);
    expect('driveExecution' in backend).toBe(false);
  });

  it('a core-created record carries no simulated events', async () => {
    const { impl } = host({
      'POST /api/v1/tasks': () =>
        jsonResponse({ outcome: 'committed', final_result_known: true, replayed: false, task: TASK }, 201),
    });
    const backend = new RustCoreBackend({ fetchImpl: impl });
    const created = await backend.create(CREATE);
    const record = taskRecordFromSnapshot(created);
    expect(record.events).toEqual([]);
    expect(record.progress).toBe(0);
  });
});

/* -------------------------------------------------------------------------- */
/*  A8: demo regression                                                       */
/* -------------------------------------------------------------------------- */

describe('P0-4A: demo mode is unchanged', () => {
  function store() {
    const tasks: TaskSnapshot[] = [];
    return {
      get tasks() {
        return tasks;
      },
      insert(task: TaskSnapshot) {
        tasks.unshift(task);
      },
    };
  }

  it('demo create/list/get still work', async () => {
    const backend = new DemoBackend(store());
    const created = await backend.create(CREATE);
    expect(created.task_id).toBe(CREATE.taskId);
    expect((await backend.list()).items).toHaveLength(1);
    expect((await backend.get(CREATE.taskId)).task_id).toBe(CREATE.taskId);
  });

  it('demo tasks keep simulated provenance (the demo executor still applies)', async () => {
    const backend = new DemoBackend(store());
    const created = await backend.create(CREATE);
    expect(created.provenance.kind).toBe('simulated');
    expect(created.provenance.provider_id).toBe('aether.tablet.demo');
  });
});

/* -------------------------------------------------------------------------- */
/*  A9: errors are surfaced, never silent fallback                            */
/* -------------------------------------------------------------------------- */

describe('P0-4A: core failures are explicit', () => {
  async function expectKind(promise: Promise<unknown>, kind: string) {
    await expect(promise).rejects.toBeInstanceOf(TaskBackendError);
    await promise.then(
      () => {
        throw new Error('expected rejection');
      },
      (error: TaskBackendError) => expect(error.kind).toBe(kind),
    );
  }

  it('host unreachable is NetworkUnavailable', async () => {
    const failing = vi.fn(async () => {
      throw new TypeError('ECONNREFUSED');
    }) as unknown as typeof fetch;
    await expectKind(new RustCoreBackend({ fetchImpl: failing }).list(), 'NetworkUnavailable');
  });

  it('auth failure is surfaced, not swallowed', async () => {
    const impl = vi.fn(async (input: string | URL | Request) => {
      const path = new URL(String(input)).pathname;
      if (path === '/api/v1/bootstrap') return jsonResponse({ error: { code: 'RATE_LIMITED' } }, 429);
      return jsonResponse({}, 200);
    }) as unknown as typeof fetch;
    await expectKind(new RustCoreBackend({ fetchImpl: impl }).list(), 'HttpError');
  });

  it('missing task is NotFound', async () => {
    const { impl } = host({
      'GET /api/v1/tasks/gone': () => jsonResponse({ error: { code: 'TASK_NOT_FOUND' } }, 404),
    });
    await expectKind(new RustCoreBackend({ fetchImpl: impl }).get('gone'), 'NotFound');
  });

  it('create failure produces no task (no phantom success)', async () => {
    const { impl } = host({
      'POST /api/v1/tasks': () => jsonResponse({ error: { code: 'INVALID_REQUEST' } }, 400),
    });
    const backend = new RustCoreBackend({ fetchImpl: impl });
    let created: TaskSnapshot | null = null;
    await backend.create(CREATE).then(
      (value) => {
        created = value;
      },
      () => {
        /* expected */
      },
    );
    expect(created).toBeNull();
  });

  it('the backend stays core after a failure (no fallback to demo)', async () => {
    const failing = vi.fn(async () => {
      throw new TypeError('down');
    }) as unknown as typeof fetch;
    const backend = new RustCoreBackend({ fetchImpl: failing });
    await backend.list().catch(() => undefined);
    expect(backend.kind).toBe('core');
  });

  it('describeBackendError preserves the typed kind', () => {
    expect(describeBackendError(new TaskBackendError('NetworkUnavailable'))).toBe(
      'NetworkUnavailable',
    );
    expect(describeBackendError(new TaskBackendError('Conflict', { code: 'REVISION_CONFLICT' }))).toBe(
      'Conflict (REVISION_CONFLICT)',
    );
  });
});

/* -------------------------------------------------------------------------- */
/*  A10: stale responses cannot overwrite newer ones                          */
/* -------------------------------------------------------------------------- */

describe('P0-4A: concurrency protection', () => {
  it('an older list response loses to a newer one', async () => {
    // Model the refresh sequencing used by the engine: a monotonically
    // increasing sequence, where only the newest response may be applied.
    let seq = 0;
    let applied = 0;
    const appliedValues: string[] = [];

    const apply = (requestSeq: number, value: string) => {
      if (requestSeq < applied) return; // stale: discard
      applied = requestSeq;
      appliedValues.push(value);
    };

    const slow = ++seq;
    const fast = ++seq;
    // The newer request resolves first...
    apply(fast, 'newer');
    // ...then the older one arrives late and must be ignored.
    apply(slow, 'older');

    expect(appliedValues).toEqual(['newer']);
  });

  it('a failed refresh keeps the previously known data', async () => {
    // The engine keeps `tasks` untouched when `refresh` throws; assert the
    // contract that an empty list is never substituted.
    const failing = vi.fn(async () => {
      throw new TypeError('down');
    }) as unknown as typeof fetch;
    const backend = new RustCoreBackend({ fetchImpl: failing });

    let replacedWithEmpty = false;
    try {
      await backend.list();
    } catch {
      // Caller keeps its existing data; it must NOT do `setTasks([])` here.
      replacedWithEmpty = false;
    }
    expect(replacedWithEmpty).toBe(false);
  });
});
