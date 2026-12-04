/**
 * P0-7.1 regression tests — the two defects behind the FORBIDDEN_ORIGIN
 * screenshot.
 *
 * 1. In `core` mode the Task list must come from the Rust Host. It previously
 *    seeded itself from the demo fixtures and from a stale `localStorage`
 *    entry, which is why the desktop app displayed nine fabricated tasks and
 *    only contacted the backend on a manual "retry" click.
 *
 * 2. `FORBIDDEN_ORIGIN` must be diagnosable. It used to render as the bare
 *    string `HttpError (FORBIDDEN_ORIGIN)`.
 *
 * These tests use the real `RustCoreBackend` against a stubbed `fetch`, so they
 * exercise the actual request path (URL, Origin header, auth) rather than a
 * hand-written fake backend.
 */
import { render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { TaskEngineProvider, describeBackendError, useTaskEngine } from '@/state/task-engine';
import { TaskBackendError } from '@/core/backend/types';

/* ------------------------------------------------------------------ */
/*  localStorage stub (jsdom here has none)                            */
/* ------------------------------------------------------------------ */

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

/** The demo fixture seed key the engine used to read/write. */
const DEMO_STORAGE_KEY = 'aether.demo.tasks.v1';

interface Captured {
  method: string;
  path: string;
  host: string;
  origin?: string;
  auth?: string;
  secFetchSite?: string;
}

function jsonResponse(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => 'application/json' },
    json: async () => body,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

const TASK_SNAPSHOT = {
  task_id: 'task-real-1',
  run_id: 'run-real-1',
  agent_id: 'research',
  title: 'real host task',
  description: '',
  status: 'queued' as const,
  revision: 1,
  created_at_ms: 1_700_000_000_000,
  updated_at_ms: 1_700_000_000_000,
  provenance: { kind: 'simulated' as const, provider_id: 'aether-host-api' },
};

let storage: MemoryStorage;
let captured: Captured[];

beforeEach(() => {
  storage = new MemoryStorage();
  vi.stubGlobal('localStorage', storage);
  captured = [];
  (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
    VITE_TASK_BACKEND: 'core',
    VITE_CORE_ORIGIN: 'http://127.0.0.1:48720',
  };

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      const path = url.replace(/^https?:\/\/[^/]+/, '');
      const headers = new Headers(init?.headers as HeadersInit | undefined);
      captured.push({
        method: init?.method ?? 'GET',
        path,
        host: url.replace(/^https?:\/\//, '').split('/')[0],
        origin: headers.get('origin') ?? undefined,
        auth: headers.get('authorization') ?? undefined,
        secFetchSite: headers.get('sec-fetch-site') ?? undefined,
      });
      if (path === '/api/v1/health') return jsonResponse({ api_version: 1, status: 'ready' });
      if (path === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'test-token-123', token_type: 'Bearer' });
      }
      if (path.startsWith('/api/v1/tasks')) {
        return jsonResponse({
          system_revision: 1,
          items: [TASK_SNAPSHOT],
          has_more: false,
          next_cursor: null,
          total: 1,
        });
      }
      return jsonResponse({ error: { code: 'UNKNOWN' } }, 404);
    }),
  );
});

/** Renders a probe component that exposes the engine state under test. */
function renderEngineProbe() {
  let snapshot: ReturnType<typeof useTaskEngine> | null = null;
  function Probe() {
    snapshot = useTaskEngine();
    return (
      <div>
        <span data-testid="count">{snapshot.tasks.length}</span>
        <span data-testid="kind">{snapshot.backendKind}</span>
        <span data-testid="error">{snapshot.backendError ?? ''}</span>
        {snapshot.tasks.map((task) => (
          <span key={task.id} data-testid="task-id">
            {task.id}
          </span>
        ))}
      </div>
    );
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
  return () => snapshot;
}

describe('P0-7.1: core mode reads the backend, not the demo store', () => {
  it('starts empty and then lists tasks from the Rust Host', async () => {
    renderEngineProbe();
    // The engine contacts the Host on mount without any user action.
    await waitFor(() => {
      expect(captured.some((c) => c.path.startsWith('/api/v1/tasks'))).toBe(true);
    });
    await waitFor(() => {
      expect(screen.getByTestId('count').textContent).toBe('1');
    });
    expect(screen.getByTestId('kind').textContent).toBe('core');
    expect(screen.getByTestId('task-id').textContent).toBe('task-real-1');
  });

  it('ignores a stale demo payload already sitting in localStorage', async () => {
    // Simulate a browser that ran the demo earlier: nine fake tasks on disk.
    storage.setItem(
      DEMO_STORAGE_KEY,
      JSON.stringify({
        version: 1,
        notifications: [],
        tasks: Array.from({ length: 9 }, (_, i) => ({
          id: `fake-${i}`,
          title: { 'zh-CN': '演示', 'en-US': 'demo' },
          description: { 'zh-CN': '', 'en-US': '' },
          agentId: 'research',
          status: 'review',
          priority: 'medium',
          progress: 0,
          createdAt: { 'zh-CN': '', 'en-US': '' },
          updatedAt: { 'zh-CN': '', 'en-US': '' },
          dueLabel: { 'zh-CN': '', 'en-US': '' },
          origin: 'demo',
          tags: [],
          steps: [],
          events: [],
        })),
      }),
    );

    renderEngineProbe();
    await waitFor(() => {
      expect(screen.getByTestId('count').textContent).toBe('1');
    });
    // None of the fabricated demo ids survive.
    const ids = screen.getAllByTestId('task-id').map((n) => n.textContent);
    expect(ids).toEqual(['task-real-1']);
    expect(ids.some((id) => id?.startsWith('fake-'))).toBe(false);
  });

  it('does not write Host tasks back into the demo storage key', async () => {
    renderEngineProbe();
    await waitFor(() => {
      expect(screen.getByTestId('count').textContent).toBe('1');
    });
    // Give the persistence effect a chance to run.
    await new Promise((r) => setTimeout(r, 50));
    const stored = storage.getItem(DEMO_STORAGE_KEY);
    expect(stored).toBeNull();
  });

  it('sends the fetch-metadata signal the Host requires, with a bearer token', async () => {
    renderEngineProbe();
    await waitFor(() => {
      expect(captured.some((c) => c.path.startsWith('/api/v1/tasks'))).toBe(true);
    });
    const listCall = captured.find((c) => c.path.startsWith('/api/v1/tasks'));
    // `RustCoreBackend` deliberately does NOT forge an Origin header: the Host
    // must see the one the browser derives from the page. What the client does
    // declare is the same-origin Fetch Metadata signal, and it must present a
    // bearer token on business endpoints.
    expect(listCall?.origin).toBeUndefined();
    expect(listCall?.secFetchSite).toBe('same-origin');
    expect(listCall?.auth).toMatch(/^Bearer /);
  });

  it('targets the loopback Host injected by the desktop shell', async () => {
    renderEngineProbe();
    await waitFor(() => {
      expect(captured.some((c) => c.path.startsWith('/api/v1/tasks'))).toBe(true);
    });
    // The desktop shell injects `VITE_CORE_ORIGIN`; the engine must use it
    // rather than the compiled-in default (48712), which can be unavailable.
    expect(captured.some((c) => c.host === '127.0.0.1:48720')).toBe(true);
    expect(captured.some((c) => c.host === '127.0.0.1:48712')).toBe(false);
  });

  it('surfaces a backend failure instead of falling back to demo data', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (input: string | URL | Request) => {
        const url = typeof input === 'string' ? input : input.toString();
        const path = url.replace(/^https?:\/\/[^/]+/, '');
        if (path === '/api/v1/health') return jsonResponse({ api_version: 1, status: 'ready' });
        if (path === '/api/v1/bootstrap') {
          return jsonResponse({ session_token: 't', token_type: 'Bearer' });
        }
        return jsonResponse({ error: { code: 'FORBIDDEN_ORIGIN' } }, 403);
      }),
    );

    renderEngineProbe();
    await waitFor(() => {
      expect(screen.getByTestId('error').textContent).not.toBe('');
    });
    expect(screen.getByTestId('error').textContent).toContain('FORBIDDEN_ORIGIN');
    // Crucially: no demo tasks appear as a consolation prize.
    expect(screen.getByTestId('count').textContent).toBe('0');
  });
});

describe('P0-7.1: describeBackendError is diagnosable', () => {
  it('explains FORBIDDEN_ORIGIN instead of echoing the bare code', () => {
    const message = describeBackendError(
      new TaskBackendError('HttpError', { code: 'FORBIDDEN_ORIGIN', status: 403 }),
    );
    expect(message).toContain('FORBIDDEN_ORIGIN');
    // Names the trusted origin so a stale bundle is recognisable.
    expect(message).toContain('127.0.0.1:4173');
    expect(message.length).toBeGreaterThan('HttpError (FORBIDDEN_ORIGIN)'.length);
  });

  it('still preserves the typed kind for other errors', () => {
    expect(describeBackendError(new TaskBackendError('NetworkUnavailable'))).toBe(
      'NetworkUnavailable',
    );
    expect(
      describeBackendError(new TaskBackendError('Conflict', { code: 'REVISION_CONFLICT' })),
    ).toBe('Conflict (REVISION_CONFLICT)');
  });
});
