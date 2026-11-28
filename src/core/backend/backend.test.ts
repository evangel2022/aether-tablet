/**
 * P0-3: TaskBackend contract tests.
 *
 * These exercise the real `RustCoreBackend` against a stubbed `fetch`, so the
 * HTTP envelope handling, auth bootstrap, contract parsing and typed error
 * mapping are all covered without opening a socket.
 */

import { describe, expect, it, vi } from 'vitest';
import {
  DEFAULT_CORE_ORIGIN,
  RustCoreBackend,
  SAME_ORIGIN,
  isLoopbackOrigin,
} from '@/core/backend/rust-core-backend';
import { DemoBackend, type DemoTaskStore } from '@/core/backend/demo-backend';
import { readBackendSelection, resolveCoreOrigin } from '@/core/backend';
import { TaskBackendError, type CreateTaskRequest } from '@/core/backend/types';
import type { TaskSnapshot } from '@/core/generated/protocol';

/* -------------------------------------------------------------------------- */
/*  Fixtures                                                                  */
/* -------------------------------------------------------------------------- */

const TASK: TaskSnapshot = {
  task_id: 'task-1',
  run_id: 'run-1',
  agent_id: 'agent-1',
  title: 'Synthesize the ambient computing landscape',
  status: 'queued',
  provenance: { kind: 'simulated', provider_id: 'aether.sim' },
  revision: 1,
  created_at_ms: 1000,
  updated_at_ms: 2000,
};

const CREATE: CreateTaskRequest = {
  taskId: 'task-1',
  runId: 'run-1',
  agentId: 'agent-1',
  title: 'Synthesize the ambient computing landscape',
  idempotencyKey: 'idem-1',
  requestId: 'req-1',
};

interface StubResponse {
  status: number;
  body: unknown;
  /** When set, the body is emitted raw instead of JSON-encoded. */
  rawBody?: string;
}

/** Build a fetch stub that serves bootstrap plus a scripted route table. */
function stubFetch(routes: Record<string, StubResponse>, token = 'token-abc') {
  const calls: Array<{ url: string; init: RequestInit }> = [];
  const impl = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    calls.push({ url, init: init ?? {} });
    const path = new URL(url).pathname;

    if (path === '/api/v1/bootstrap') {
      return new Response(
        JSON.stringify({
          session_token: token,
          token_type: 'Bearer',
          api_version: 1,
          origin: 'http://127.0.0.1:4173',
        }),
        { status: 200 },
      );
    }
    const match = routes[path];
    if (!match) return new Response('{}', { status: 404 });
    if (match.rawBody !== undefined) {
      return new Response(match.rawBody, { status: match.status });
    }
    return new Response(JSON.stringify(match.body), { status: match.status });
  }) as unknown as typeof fetch;
  return { impl, calls };
}

/** A backend whose bootstrap already succeeds, with scripted routes. */
function coreBackend(routes: Record<string, StubResponse>) {
  const { impl, calls } = stubFetch(routes);
  const backend = new RustCoreBackend({ origin: DEFAULT_CORE_ORIGIN, fetchImpl: impl });
  return { backend, calls };
}

function committed(task: unknown) {
  return { status: 201, body: { outcome: 'committed', final_result_known: true, replayed: false, task } };
}

/* -------------------------------------------------------------------------- */
/*  Origin safety                                                             */
/* -------------------------------------------------------------------------- */

describe('RustCoreBackend: loopback only', () => {
  it('accepts loopback origins', () => {
    expect(isLoopbackOrigin('http://127.0.0.1:48712')).toBe(true);
    expect(isLoopbackOrigin('http://localhost:48712')).toBe(true);
    expect(isLoopbackOrigin('http://[::1]:48712')).toBe(true);
  });

  it('refuses non-loopback and non-http origins', () => {
    expect(isLoopbackOrigin('https://example.com')).toBe(false);
    expect(isLoopbackOrigin('http://10.0.0.5:48712')).toBe(false);
  });

  it('throws when constructed with a remote origin', () => {
    expect(() => new RustCoreBackend({ origin: 'https://api.example.com' })).toThrow(
      TaskBackendError,
    );
  });
});

/* -------------------------------------------------------------------------- */
/*  Happy path                                                                */
/* -------------------------------------------------------------------------- */

describe('RustCoreBackend: create / list / get', () => {
  it('creates a task and returns the contract snapshot', async () => {
    const { backend, calls } = coreBackend({ '/api/v1/tasks': committed(TASK) });
    const created = await backend.create(CREATE);

    expect(created).toEqual(TASK);
    // revision and provenance survive the round trip
    expect(created.revision).toBe(1);
    expect(created.provenance.kind).toBe('simulated');

    const post = calls.find((call) => call.init.method === 'POST' && call.url.includes('/tasks'));
    expect(post).toBeDefined();
    const body = JSON.parse(String(post!.init.body));
    expect(body).toMatchObject({
      task_id: 'task-1',
      run_id: 'run-1',
      agent_id: 'agent-1',
      title: TASK.title,
      idempotency_key: 'idem-1',
      request_id: 'req-1',
    });
    expect(new Headers(post!.init.headers).get('Authorization')).toBe('Bearer token-abc');
  });

  it('lists tasks and keeps page metadata', async () => {
    const { backend } = coreBackend({
      '/api/v1/tasks': {
        status: 200,
        body: { system_revision: 7, items: [TASK], has_more: true, next_cursor: 'c1', total: 3 },
      },
    });
    const page = await backend.list();
    expect(page.items).toEqual([TASK]);
    expect(page.system_revision).toBe(7);
    expect(page.has_more).toBe(true);
    expect(page.next_cursor).toBe('c1');
    expect(page.total).toBe(3);
  });

  it('gets a single task by id', async () => {
    const { backend } = coreBackend({ '/api/v1/tasks/task-1': { status: 200, body: TASK } });
    expect(await backend.get('task-1')).toEqual(TASK);
  });

  it('bootstraps the token only once', async () => {
    const { backend, calls } = coreBackend({
      '/api/v1/tasks/task-1': { status: 200, body: TASK },
      '/api/v1/tasks': { status: 200, body: { system_revision: 1, items: [TASK], has_more: false, total: 1 } },
    });
    await backend.get('task-1');
    await backend.list();
    const bootstraps = calls.filter((call) => call.url.endsWith('/api/v1/bootstrap'));
    expect(bootstraps).toHaveLength(1);
  });
});

/* -------------------------------------------------------------------------- */
/*  Typed error mapping                                                       */
/* -------------------------------------------------------------------------- */

describe('RustCoreBackend: typed error mapping', () => {
  const expectKind = async (promise: Promise<unknown>, kind: string) => {
    await expect(promise).rejects.toBeInstanceOf(TaskBackendError);
    await promise.then(
      () => {
        throw new Error('expected rejection');
      },
      (error: TaskBackendError) => {
        expect(error.kind).toBe(kind);
      },
    );
  };

  it('maps 404 to NotFound', async () => {
    const { backend } = coreBackend({
      '/api/v1/tasks/missing': { status: 404, body: { error: { code: 'TASK_NOT_FOUND' } } },
    });
    await expectKind(backend.get('missing'), 'NotFound');
  });

  it('maps 409 to Conflict', async () => {
    const { backend } = coreBackend({
      '/api/v1/tasks': {
        status: 409,
        body: { error: { code: 'REVISION_CONFLICT' } },
      },
    });
    await expectKind(backend.create(CREATE), 'Conflict');
  });

  it('maps a transport failure to NetworkUnavailable', async () => {
    const failing = vi.fn(async () => {
      throw new TypeError('fetch failed');
    }) as unknown as typeof fetch;
    const backend = new RustCoreBackend({ fetchImpl: failing });
    await expectKind(backend.list(), 'NetworkUnavailable');
  });

  it('maps a non-JSON body to InvalidResponse', async () => {
    const { backend } = coreBackend({
      '/api/v1/tasks/task-1': { status: 200, body: null, rawBody: '<html>not json</html>' },
    });
    await expectKind(backend.get('task-1'), 'InvalidResponse');
  });

  it('maps a missing contract field to ProtocolViolation', async () => {
    const withoutRevision: Record<string, unknown> = { ...TASK };
    delete withoutRevision.revision;
    const { backend } = coreBackend({
      '/api/v1/tasks/task-1': { status: 200, body: withoutRevision },
    });
    await expectKind(backend.get('task-1'), 'ProtocolViolation');
  });

  it('maps a malformed list envelope to InvalidResponse', async () => {
    const { backend } = coreBackend({
      '/api/v1/tasks': { status: 200, body: { items: 'not-an-array' } },
    });
    await expectKind(backend.list(), 'InvalidResponse');
  });

  it('does not treat accepted_pending as success', async () => {
    const { backend } = coreBackend({
      '/api/v1/tasks': {
        status: 202,
        body: { outcome: 'accepted_pending', final_result_known: false },
      },
    });
    await expectKind(backend.create(CREATE), 'Conflict');
  });

  it('does not hide a network failure as an empty list', async () => {
    const failing = vi.fn(async () => {
      throw new TypeError('network down');
    }) as unknown as typeof fetch;
    const backend = new RustCoreBackend({ fetchImpl: failing });
    // It must reject, never resolve with an empty page.
    await expect(backend.list()).rejects.toBeInstanceOf(TaskBackendError);
  });
});

/* -------------------------------------------------------------------------- */
/*  Backend selection                                                         */
/* -------------------------------------------------------------------------- */

describe('backend selection', () => {
  it('defaults to demo', () => {
    expect(readBackendSelection({}).kind).toBe('demo');
    expect(readBackendSelection({ VITE_TASK_BACKEND: '' }).kind).toBe('demo');
    expect(readBackendSelection({ VITE_TASK_BACKEND: 'DEMO' }).kind).toBe('demo');
  });

  it('selects core with an explicit loopback origin', () => {
    const selection = readBackendSelection({
      VITE_TASK_BACKEND: 'core',
      VITE_CORE_ORIGIN: 'http://127.0.0.1:9999',
    });
    expect(selection.kind).toBe('core');
    expect(selection.origin).toBe('http://127.0.0.1:9999');
  });

  it('falls back to the documented loopback default origin', () => {
    expect(readBackendSelection({ VITE_TASK_BACKEND: 'core' }).origin).toBe(
      DEFAULT_CORE_ORIGIN,
    );
  });

  it('refuses an unknown backend name instead of guessing', () => {
    expect(() => readBackendSelection({ VITE_TASK_BACKEND: 'sqlite' })).toThrow(
      TaskBackendError,
    );
  });
});

/* -------------------------------------------------------------------------- */
/*  DemoBackend                                                               */
/* -------------------------------------------------------------------------- */

describe('DemoBackend', () => {
  function makeStore(initial: TaskSnapshot[] = []): DemoTaskStore {
    const tasks = [...initial];
    return {
      get tasks() {
        return tasks;
      },
      insert(task) {
        tasks.unshift(task);
      },
    };
  }

  it('creates, lists and gets through the same interface', async () => {
    const backend = new DemoBackend(makeStore());
    const created = await backend.create(CREATE);
    expect(created.status).toBe('queued');
    expect(created.revision).toBe(1);
    expect(created.provenance.kind).toBe('simulated');

    const page = await backend.list();
    expect(page.items).toHaveLength(1);
    expect(page.items[0].task_id).toBe('task-1');

    expect((await backend.get('task-1')).task_id).toBe('task-1');
  });

  it('reports NotFound for an unknown id', async () => {
    const backend = new DemoBackend(makeStore());
    await expect(backend.get('nope')).rejects.toBeInstanceOf(TaskBackendError);
  });

  it('rejects a duplicate id as Conflict', async () => {
    const backend = new DemoBackend(makeStore());
    await backend.create(CREATE);
    await expect(backend.create(CREATE)).rejects.toBeInstanceOf(TaskBackendError);
  });

  it('filters by status and honours limit', async () => {
    const backend = new DemoBackend(
      makeStore([TASK, { ...TASK, task_id: 'task-2', status: 'completed' }]),
    );
    const queued = await backend.list({ status: 'queued' });
    expect(queued.items.map((task) => task.task_id)).toEqual(['task-1']);

    const limited = await backend.list({ limit: 1 });
    expect(limited.items).toHaveLength(1);
    expect(limited.has_more).toBe(true);
    expect(limited.total).toBe(2);
  });
});

/* -------------------------------------------------------------------------- */
/*  Same-origin mode (B2-6-UI-COMMS-4)                                        */
/* -------------------------------------------------------------------------- */

/**
 * A fetch stub for same-origin mode.
 *
 * The shared `stubFetch` above parses every call with `new URL(url)`, which
 * throws on a rooted relative path. That is exactly the shape this change
 * produces, so this stub records the URL verbatim and never parses it.
 */
function sameOriginFetch(routes: Record<string, StubResponse>, token = 'token-abc') {
  const calls: Array<{ url: string; init: RequestInit }> = [];
  const impl = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    calls.push({ url, init: init ?? {} });

    if (url === '/api/v1/bootstrap') {
      return new Response(
        JSON.stringify({
          session_token: token,
          token_type: 'Bearer',
          api_version: 1,
          origin: 'http://127.0.0.1:4173',
        }),
        { status: 200 },
      );
    }
    const match = routes[url];
    if (!match) return new Response('{}', { status: 404 });
    if (match.rawBody !== undefined) {
      return new Response(match.rawBody, { status: match.status });
    }
    return new Response(JSON.stringify(match.body), { status: match.status });
  }) as unknown as typeof fetch;
  return { impl, calls };
}

describe('same-origin mode', () => {
  it('treats the empty origin as a value, not a missing one', () => {
    expect(SAME_ORIGIN).toBe('');
    // An empty origin is accepted: it names no host, so the request inherits
    // the page's own origin rather than widening the security context.
    expect(() => new RustCoreBackend({ origin: SAME_ORIGIN })).not.toThrow();
  });

  it('still refuses a non-loopback absolute origin', () => {
    expect(() => new RustCoreBackend({ origin: 'https://api.example.com' })).toThrow(
      TaskBackendError,
    );
    expect(() => new RustCoreBackend({ origin: 'http://10.0.0.5:48712' })).toThrow(
      TaskBackendError,
    );
  });

  it('sends rooted relative paths so the request stays same-origin', async () => {
    const { impl, calls } = sameOriginFetch({
      '/api/v1/tasks': { status: 200, body: { system_revision: 1, items: [], has_more: false, total: 0 } },
    });
    const backend = new RustCoreBackend({ origin: SAME_ORIGIN, fetchImpl: impl });

    await backend.list();

    expect(calls.map((call) => call.url)).toEqual([
      '/api/v1/bootstrap',
      '/api/v1/tasks',
    ]);
    // No absolute URL may appear: an absolute cross-port URL would be
    // Sec-Fetch-Site: same-site and the Host would refuse it.
    for (const call of calls) {
      expect(call.url.startsWith('/')).toBe(true);
      expect(call.url).not.toContain('http');
    }
  });

  it('keeps absolute URLs when an origin is configured', async () => {
    const { impl, calls } = sameOriginFetch({});
    const backend = new RustCoreBackend({
      origin: DEFAULT_CORE_ORIGIN,
      fetchImpl: impl,
    });

    await backend.list().catch(() => undefined);

    expect(calls[0].url).toBe(`${DEFAULT_CORE_ORIGIN}/api/v1/bootstrap`);
  });

  it('describes the target honestly when the transport fails', async () => {
    const failing = vi.fn(async () => {
      throw new Error('socket gone');
    }) as unknown as typeof fetch;
    const backend = new RustCoreBackend({ origin: SAME_ORIGIN, fetchImpl: failing });

    await expect(backend.list()).rejects.toThrow(/this origin/);
  });
});

describe('resolveCoreOrigin', () => {
  it('defaults to the documented loopback origin when unset', () => {
    expect(resolveCoreOrigin(undefined)).toBe(DEFAULT_CORE_ORIGIN);
  });

  it('maps empty and same-origin to SAME_ORIGIN', () => {
    expect(resolveCoreOrigin('')).toBe(SAME_ORIGIN);
    expect(resolveCoreOrigin('   ')).toBe(SAME_ORIGIN);
    expect(resolveCoreOrigin('same-origin')).toBe(SAME_ORIGIN);
    expect(resolveCoreOrigin('SAME-ORIGIN')).toBe(SAME_ORIGIN);
  });

  it('passes an absolute origin through verbatim', () => {
    expect(resolveCoreOrigin('http://127.0.0.1:9999')).toBe('http://127.0.0.1:9999');
  });

  it('drives readBackendSelection end to end', () => {
    const sameOrigin = readBackendSelection({
      VITE_TASK_BACKEND: 'core',
      VITE_CORE_ORIGIN: 'same-origin',
    });
    expect(sameOrigin.kind).toBe('core');
    expect(sameOrigin.origin).toBe(SAME_ORIGIN);

    const blank = readBackendSelection({ VITE_TASK_BACKEND: 'core', VITE_CORE_ORIGIN: '' });
    expect(blank.origin).toBe(SAME_ORIGIN);
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-7: recovery decision history                                     */
/* -------------------------------------------------------------------------- */

function historyFetch(routes: Record<string, StubResponse>, token = 'token-abc') {
  const calls: Array<{ url: string; init: RequestInit }> = [];
  const impl = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);
    calls.push({ url, init: init ?? {} });
    const path = new URL(url).pathname;
    if (path === '/api/v1/bootstrap') {
      return new Response(
        JSON.stringify({
          session_token: token,
          token_type: 'Bearer',
          api_version: 1,
          origin: 'http://127.0.0.1:4173',
        }),
        { status: 200 },
      );
    }
    const match = routes[path];
    if (!match) return new Response('{}', { status: 404 });
    if (match.rawBody !== undefined) {
      return new Response(match.rawBody, { status: match.status });
    }
    return new Response(JSON.stringify(match.body), { status: match.status });
  }) as unknown as typeof fetch;
  return { impl, calls };
}

const HISTORY_PATH = '/api/v1/agent-runs/b26u-run/recovery-history';

const DECISION = {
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
};

describe('agentRunRecoveryHistory', () => {
  it('requests the history route and parses every field', async () => {
    const { impl, calls } = historyFetch({
      [HISTORY_PATH]: {
        status: 200,
        body: {
          agent_run_id: 'b26u-run',
          task_id: 'b26u-task',
          truncated: false,
          decisions: [DECISION],
        },
      },
    });
    const backend = new RustCoreBackend({ origin: DEFAULT_CORE_ORIGIN, fetchImpl: impl });

    const history = await backend.agentRunRecoveryHistory('b26u-run');

    expect(calls.map((call) => new URL(call.url).pathname)).toEqual([
      '/api/v1/bootstrap',
      HISTORY_PATH,
    ]);
    expect(history.agent_run_id).toBe('b26u-run');
    expect(history.task_id).toBe('b26u-task');
    expect(history.truncated).toBe(false);
    expect(history.decisions).toHaveLength(1);
    expect(history.decisions[0]).toEqual(DECISION);
  });

  it('returns an empty list for a run with no decisions', async () => {
    const { impl } = historyFetch({
      [HISTORY_PATH]: {
        status: 200,
        body: {
          agent_run_id: 'b26u-run',
          task_id: 'b26u-task',
          truncated: false,
          decisions: [],
        },
      },
    });
    const backend = new RustCoreBackend({ origin: DEFAULT_CORE_ORIGIN, fetchImpl: impl });

    const history = await backend.agentRunRecoveryHistory('b26u-run');
    expect(history.decisions).toEqual([]);
  });

  it('carries raw evidence through untouched', async () => {
    const raw = '{"note":"  spaced  ","nested":{"a":1}}';
    const { impl } = historyFetch({
      [HISTORY_PATH]: {
        status: 200,
        body: {
          agent_run_id: 'b26u-run',
          task_id: 'b26u-task',
          truncated: true,
          decisions: [{ ...DECISION, evidence_json: raw }],
        },
      },
    });
    const backend = new RustCoreBackend({ origin: DEFAULT_CORE_ORIGIN, fetchImpl: impl });

    const history = await backend.agentRunRecoveryHistory('b26u-run');
    expect(history.decisions[0].evidence_json).toBe(raw);
    expect(history.truncated).toBe(true);
  });

  it('maps 404 to a typed NotFound error', async () => {
    const { impl } = historyFetch({});
    const backend = new RustCoreBackend({ origin: DEFAULT_CORE_ORIGIN, fetchImpl: impl });

    await expect(backend.agentRunRecoveryHistory('b26u-run')).rejects.toBeInstanceOf(
      TaskBackendError,
    );
    await expect(backend.agentRunRecoveryHistory('b26u-run')).rejects.toMatchObject({
      kind: 'NotFound',
    });
  });

  it('refuses a response without a decisions array', async () => {
    const { impl } = historyFetch({
      [HISTORY_PATH]: {
        status: 200,
        body: { agent_run_id: 'b26u-run', task_id: 'b26u-task' },
      },
    });
    const backend = new RustCoreBackend({ origin: DEFAULT_CORE_ORIGIN, fetchImpl: impl });

    await expect(backend.agentRunRecoveryHistory('b26u-run')).rejects.toMatchObject({
      kind: 'ProtocolViolation',
    });
  });

  it('refuses a decision missing a required field', async () => {
    const { impl } = historyFetch({
      [HISTORY_PATH]: {
        status: 200,
        body: {
          agent_run_id: 'b26u-run',
          task_id: 'b26u-task',
          truncated: false,
          decisions: [{ ...DECISION, operator: undefined }],
        },
      },
    });
    const backend = new RustCoreBackend({ origin: DEFAULT_CORE_ORIGIN, fetchImpl: impl });

    await expect(backend.agentRunRecoveryHistory('b26u-run')).rejects.toMatchObject({
      kind: 'ProtocolViolation',
    });
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-8.1: operator display-name header                               */
/* -------------------------------------------------------------------------- */

describe('operator display name header', () => {
  /** Capture the headers of every request the backend makes. */
  function captureHeaders() {
    const seen: Array<Record<string, string>> = [];
    const impl = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
      seen.push({ ...((init?.headers ?? {}) as Record<string, string>) });
      const url = String(input);
      if (url.endsWith('/api/v1/bootstrap')) {
        return new Response(
          JSON.stringify({
            session_token: 'token-abc',
            token_type: 'Bearer',
            api_version: 1,
            origin: 'http://127.0.0.1:4173',
          }),
          { status: 200 },
        );
      }
      return new Response(
        JSON.stringify({
          system_revision: 1,
          items: [],
          has_more: false,
          total: 0,
        }),
        { status: 200 },
      );
    }) as unknown as typeof fetch;
    return { impl, seen };
  }

  it('sends no operator header when no name is configured', async () => {
    const { impl, seen } = captureHeaders();
    const backend = new RustCoreBackend({ origin: DEFAULT_CORE_ORIGIN, fetchImpl: impl });

    await backend.list();

    for (const headers of seen) {
      expect(headers['X-Operator-Name']).toBeUndefined();
    }
  });

  it('sends the configured name as a plain label header', async () => {
    const { impl, seen } = captureHeaders();
    const backend = new RustCoreBackend({
      origin: DEFAULT_CORE_ORIGIN,
      fetchImpl: impl,
      operatorName: () => 'Ada Lovelace',
    });

    await backend.list();

    expect(seen.length).toBeGreaterThan(0);
    for (const headers of seen) {
      expect(headers['X-Operator-Name']).toBe('Ada Lovelace');
    }
  });

  it('omits the header when the configured name is empty', async () => {
    const { impl, seen } = captureHeaders();
    const backend = new RustCoreBackend({
      origin: DEFAULT_CORE_ORIGIN,
      fetchImpl: impl,
      operatorName: () => '',
    });

    await backend.list();

    for (const headers of seen) {
      expect(headers['X-Operator-Name']).toBeUndefined();
    }
  });

  it('reads the name per request so a settings change takes effect', async () => {
    const { impl, seen } = captureHeaders();
    let name = 'First';
    const backend = new RustCoreBackend({
      origin: DEFAULT_CORE_ORIGIN,
      fetchImpl: impl,
      operatorName: () => name,
    });

    await backend.list();
    name = 'Second';
    await backend.list();

    expect(seen[0]['X-Operator-Name']).toBe('First');
    expect(seen[seen.length - 1]['X-Operator-Name']).toBe('Second');
  });

  it('never places the name in the Authorization header', async () => {
    const { impl, seen } = captureHeaders();
    const backend = new RustCoreBackend({
      origin: DEFAULT_CORE_ORIGIN,
      fetchImpl: impl,
      operatorName: () => 'deadbeef',
    });

    await backend.list();

    for (const headers of seen) {
      const auth = headers.Authorization;
      if (auth !== undefined) {
        expect(auth).not.toContain('deadbeef');
      }
    }
  });
});
