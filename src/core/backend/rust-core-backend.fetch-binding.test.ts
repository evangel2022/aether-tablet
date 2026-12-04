/**
 * P0-4B-H1 (L2): regression coverage for the DEFAULT `globalThis.fetch` path.
 *
 * Why this file exists
 * --------------------
 * `RustCoreBackend` used to store `window.fetch` unbound and then invoke it as
 * `this.fetchImpl(...)`. In a browser that throws
 * `TypeError: Failed to execute 'fetch' on 'Window': Illegal invocation`,
 * which the backend reported as a misleading `NetworkUnavailable`.
 *
 * Every existing test injected its own `fetchImpl`, so the default path had no
 * unit coverage at all. These tests exercise it directly.
 *
 * Environment caveat (stated explicitly, not glossed over)
 * -------------------------------------------------------
 * jsdom/Node do not enforce the browser's "Illegal invocation" rule: a bare
 * `fetch` reference works there. So a passing test in this file cannot, by
 * itself, prove browser semantics. What it CAN prove, and does:
 *   - the default path resolves to `globalThis.fetch` (not some other value),
 *   - the call preserves a correct `this` receiver (an injected spy that
 *     requires `this` be observable proves the binding is applied),
 *   - request arguments, URL joining and error mapping are unchanged.
 * The real-browser guarantee remains covered end-to-end by
 * `tests/e2e-p04b/core-integration.spec.ts` (Edge, real Host, bootstrap 200).
 */
import { describe, expect, it, vi, afterEach } from 'vitest';
import { RustCoreBackend } from '@/core/backend/rust-core-backend';
import { TaskBackendError } from '@/core/backend/types';

const ORIGIN = 'http://127.0.0.1:48712';

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

const TASK = {
  task_id: 'task-1',
  run_id: 'run-1',
  agent_id: 'research',
  title: 'x',
  description: '',
  status: 'queued',
  revision: 1,
  provenance: { kind: 'simulated', provider_id: 'p' },
  created_at_ms: 1,
  updated_at_ms: 2,
};

const LIST_PAGE = { items: [TASK], total: 1, has_more: false, next_cursor: null, system_revision: 1 };

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('P0-4B-H1 L2: default globalThis.fetch path', () => {
  it('uses globalThis.fetch when no fetchImpl is provided', async () => {
    const calls: string[] = [];
    const stub = async (input: string | URL | Request) => {
      const url = new URL(String(input));
      calls.push(`${url.origin}${url.pathname}`);
      if (url.pathname === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'tok-abcdefghijklmnopqrstuvwxyz', token_type: 'Bearer' });
      }
      return jsonResponse(LIST_PAGE);
    };
    vi.stubGlobal('fetch', stub);

    const backend = new RustCoreBackend({ origin: ORIGIN });
    const page = await backend.list();

    expect(page.items).toHaveLength(1);
    // The default path really reached globalThis.fetch.
    expect(calls[0]).toBe(`${ORIGIN}/api/v1/bootstrap`);
    expect(calls[1]).toBe(`${ORIGIN}/api/v1/tasks`);
  });

  it('invokes the default fetch with a usable `this` receiver', async () => {
    // A stub that behaves like a host method: it rejects when detached.
    // This is the unit-level analogue of the browser's Illegal invocation rule.
    const calls: Array<{ path: string; thisIsGlobal: boolean }> = [];
    const hostLikeFetch = async function (
      this: unknown,
      input: string | URL | Request,
    ): Promise<Response> {
      const url = new URL(String(input));
      calls.push({
        path: url.pathname,
        thisIsGlobal: this === globalThis || this === undefined || this === null,
      });
      if (url.pathname === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'tok-abcdefghijklmnopqrstuvwxyz', token_type: 'Bearer' });
      }
      return jsonResponse(LIST_PAGE);
    };
    vi.stubGlobal('fetch', hostLikeFetch);

    const backend = new RustCoreBackend({ origin: ORIGIN });
    await backend.list();

    expect(calls.length).toBeGreaterThan(0);
    // The backend must not invoke it as a detached member function of the
    // backend instance (`this.fetchImpl(...)` without binding) — that is exactly
    // the shape that throws Illegal invocation in a browser.
    for (const call of calls) {
      expect(call.thisIsGlobal).toBe(true);
    }
  });

  it('does not replace an injected fetchImpl with the global one', async () => {
    const globalSpy = vi.fn(async () => jsonResponse(LIST_PAGE));
    vi.stubGlobal('fetch', globalSpy);

    const injected = vi.fn(async (input: string | URL | Request) => {
      const url = new URL(String(input));
      if (url.pathname === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'tok-abcdefghijklmnopqrstuvwxyz', token_type: 'Bearer' });
      }
      return jsonResponse(LIST_PAGE);
    });

    const backend = new RustCoreBackend({ origin: ORIGIN, fetchImpl: injected });
    await backend.list();

    expect(injected).toHaveBeenCalled();
    // The injected implementation is authoritative; the global stub is unused.
    expect(globalSpy).not.toHaveBeenCalled();
  });

  it('passes the expected request arguments through the default path', async () => {
    const seen: Array<{ url: string; method: string; headers: Record<string, string> }> = [];
    const stub = async (input: string | URL | Request, init?: RequestInit) => {
      const url = new URL(String(input));
      seen.push({
        url: `${url.origin}${url.pathname}`,
        method: (init?.method ?? 'GET').toUpperCase(),
        headers: { ...(init?.headers as Record<string, string>) },
      });
      if (url.pathname === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'tok-abcdefghijklmnopqrstuvwxyz', token_type: 'Bearer' });
      }
      return jsonResponse(TASK);
    };
    vi.stubGlobal('fetch', stub);

    const backend = new RustCoreBackend({ origin: ORIGIN });
    await backend.get('task-1');

    const detail = seen.find((call) => call.url === `${ORIGIN}/api/v1/tasks/task-1`);
    expect(detail).toBeDefined();
    expect(detail!.method).toBe('GET');
    // The bearer token travels in the Authorization header, never in the URL.
    expect(detail!.headers.Authorization ?? detail!.headers.authorization).toMatch(/^Bearer /);
    expect(detail!.url).not.toContain('token');
  });

  it('maps an HTTP error through the default path without becoming NetworkUnavailable', async () => {
    const stub = async (input: string | URL | Request) => {
      const url = new URL(String(input));
      if (url.pathname === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'tok-abcdefghijklmnopqrstuvwxyz', token_type: 'Bearer' });
      }
      return jsonResponse({ error: { code: 'NOT_FOUND', message: 'nope' } }, 404);
    };
    vi.stubGlobal('fetch', stub);

    const backend = new RustCoreBackend({ origin: ORIGIN });
    await expect(backend.get('missing')).rejects.toMatchObject({ kind: 'NotFound' });
  });

  it('maps a transport failure through the default path to NetworkUnavailable', async () => {
    const stub = async (input: string | URL | Request) => {
      const url = new URL(String(input));
      if (url.pathname === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'tok-abcdefghijklmnopqrstuvwxyz', token_type: 'Bearer' });
      }
      throw new TypeError('Failed to fetch');
    };
    vi.stubGlobal('fetch', stub);

    const backend = new RustCoreBackend({ origin: ORIGIN });
    await expect(backend.get('task-1')).rejects.toBeInstanceOf(TaskBackendError);
    await expect(backend.get('task-1')).rejects.toMatchObject({ kind: 'NetworkUnavailable' });
  });
});
