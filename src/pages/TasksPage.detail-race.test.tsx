/**
 * P0-4B-H1 (L3): `openTask` detail-read race guard.
 *
 * These tests render the real `TasksPage` inside the real providers and drive it
 * through the actual UI (row click / sheet close). The backend `get()` responses
 * are controlled by *deferred promises*, so every ordering is deterministic —
 * no sleeps, no timers.
 *
 * Covered orderings:
 *   - B resolves before A
 *   - B resolves, then stale A arrives late
 *   - sheet closed while A is pending, A arrives
 *   - A fails while B succeeds (stale error must not surface)
 *   - A resolves while B is still pending (must not clear B's pending state)
 *   - current request failure surfaces an error
 */
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { TaskSnapshot } from '@/core/generated/protocol';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { TaskEngineProvider } from '@/state/task-engine';
import { TasksPage } from '@/pages/TasksPage';

/* ------------------------------------------------------------------ */
/*  Deterministic backend stubs                                       */
/* ------------------------------------------------------------------ */

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (error: unknown) => void;
}

function defer<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function snapshot(id: string, title: string, revision: number): TaskSnapshot {
  return {
    task_id: id,
    run_id: `run-${id}`,
    agent_id: 'research',
    title,
    description: '',
    status: 'queued',
    revision,
    provenance: { kind: 'simulated', provider_id: 'aether.tablet.demo' },
    created_at_ms: 1,
    updated_at_ms: 2,
  };
}

/** A pending detail read keyed by task id. */
let pending: Map<string, Deferred<TaskSnapshot>>;

/**
 * Stub `fetch` at the boundary the RustCoreBackend uses.
 *
 * `list` answers immediately (so the page has rows); `get` for a given task id
 * parks on a deferred the test resolves explicitly.
 */
function installFetchStub(tasks: TaskSnapshot[]) {
  pending = new Map();
  const impl = async (input: string | URL | Request, init?: RequestInit) => {
    const url = new URL(String(input), 'http://127.0.0.1:4173');
    const method = (init?.method ?? 'GET').toUpperCase();

    if (url.pathname === '/api/v1/bootstrap') {
      return json({ session_token: 'token-abcdefghijklmnopqrstuvwxyz', token_type: 'Bearer' });
    }
    if (url.pathname === '/api/v1/tasks' && method === 'GET') {
      return json({ items: tasks, total: tasks.length, has_more: false, system_revision: 1 });
    }
    const detail = /^\/api\/v1\/tasks\/([^/]+)$/.exec(url.pathname);
    if (detail && method === 'GET') {
      const id = decodeURIComponent(detail[1]);
      const d = defer<TaskSnapshot>();
      pending.set(id, d);
      return d.promise.then(json, (error: unknown) => {
        throw error;
      });
    }
    return json({ error: { code: 'NOT_FOUND' } }, 404);
  };
  vi.stubGlobal('fetch', impl);
}

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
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

const TASK_A = snapshot('task-a', 'Task A title', 1);
const TASK_B = snapshot('task-b', 'Task B title', 1);

/* jsdom in this environment does not provide localStorage; install a small
   in-memory stub so the engine's persistence path works deterministically. */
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
  window.localStorage.clear();
  (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
    VITE_TASK_BACKEND: 'core',
    VITE_CORE_ORIGIN: 'http://127.0.0.1:4173',
  };
});

afterEach(() => {
  delete (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__;
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

/** Load the list so both rows are clickable. */
async function openList() {
  renderPage();
  fireEvent.click(await screen.findByTestId('tasks-refresh'));
  await waitFor(() => {
    expect(screen.getByTestId('task-row-task-a')).toBeTruthy();
    expect(screen.getByTestId('task-row-task-b')).toBeTruthy();
  });
}

describe('P0-4B-H1 L3: openTask detail race', () => {
  it('shows B when B resolves first and A arrives afterwards (stale A discarded)', async () => {
    installFetchStub([TASK_A, TASK_B]);
    await openList();

    // Open A, then B before A settles.
    fireEvent.click(screen.getByTestId('task-row-task-a'));
    fireEvent.click(screen.getByTestId('task-row-task-b'));
    await waitFor(() => expect(pending.has('task-a') && pending.has('task-b')).toBe(true));

    // B resolves first, with server-side revisions that differ from the rows.
    await act(async () => {
      pending.get('task-b')!.resolve(snapshot('task-b', 'B from server', 7));
    });
    await waitFor(() =>
      expect(screen.getByTestId('task-detail-sheet').textContent).toContain('rev 7'),
    );

    // Stale A arrives late; it must not replace B.
    await act(async () => {
      pending.get('task-a')!.resolve(snapshot('task-a', 'A from server', 9));
    });
    expect(screen.getByTestId('task-detail-sheet').textContent).toContain('rev 7');
    expect(screen.getByTestId('task-detail-sheet').textContent).not.toContain('rev 9');
  });

  it('keeps B after B resolved and A resolves late (reverse order)', async () => {
    installFetchStub([TASK_A, TASK_B]);
    await openList();

    fireEvent.click(screen.getByTestId('task-row-task-a'));
    fireEvent.click(screen.getByTestId('task-row-task-b'));
    await waitFor(() => expect(pending.has('task-a') && pending.has('task-b')).toBe(true));

    await act(async () => {
      pending.get('task-b')!.resolve(snapshot('task-b', 'B authoritative', 3));
    });
    await waitFor(() => expect(screen.getByTestId('task-detail-sheet').textContent).toContain('rev 3'));

    await act(async () => {
      pending.get('task-a')!.resolve(snapshot('task-a', 'A late', 4));
    });
    await waitFor(() => expect(screen.getByTestId('task-detail-sheet').textContent).toContain('rev 3'));
    expect(screen.getByTestId('task-detail-sheet').textContent).not.toContain('rev 4');
  });

  it('leaves the sheet closed when a read resolves after the user closes it', async () => {
    installFetchStub([TASK_A, TASK_B]);
    await openList();

    fireEvent.click(screen.getByTestId('task-row-task-a'));
    await waitFor(() => expect(pending.has('task-a')).toBe(true));
    expect(screen.getByTestId('task-detail-sheet')).toBeTruthy();

    fireEvent.click(screen.getByTestId('task-close'));
    // The sheet must be gone once closed.
    await waitFor(() => expect(screen.queryByTestId('task-detail-sheet')).toBeNull());

    // The pending read settles after the close.
    await act(async () => {
      pending.get('task-a')!.resolve(snapshot('task-a', 'A after close', 5));
    });

    // It must not re-open the sheet or repopulate it with the late payload.
    expect(screen.queryByTestId('task-detail-sheet')).toBeNull();
    expect(screen.queryByText(/rev 5/)).toBeNull();
  });

  it('does not surface a stale failure when the newer read succeeds', async () => {
    installFetchStub([TASK_A, TASK_B]);
    await openList();

    fireEvent.click(screen.getByTestId('task-row-task-a'));
    fireEvent.click(screen.getByTestId('task-row-task-b'));
    await waitFor(() => expect(pending.has('task-a') && pending.has('task-b')).toBe(true));

    // B succeeds first.
    await act(async () => {
      pending.get('task-b')!.resolve(snapshot('task-b', 'B fine', 2));
    });
    await waitFor(() => expect(screen.getByTestId('task-detail-sheet').textContent).toContain('rev 2'));

    // A then fails; its error must be suppressed.
    await act(async () => {
      pending.get('task-a')!.reject(new Error('boom from task A'));
    });

    await waitFor(() => expect(screen.getByTestId('task-detail-sheet').textContent).toContain('rev 2'));
    expect(screen.queryByTestId('tasks-backend-error')).toBeNull();
  });

  it('a stale resolution is fully ignored while the newer request is in flight', async () => {
    installFetchStub([TASK_A, TASK_B]);
    await openList();

    fireEvent.click(screen.getByTestId('task-row-task-a'));
    fireEvent.click(screen.getByTestId('task-row-task-b'));
    await waitFor(() => expect(pending.has('task-a') && pending.has('task-b')).toBe(true));

    // Stale A resolves while B is still in flight.
    await act(async () => {
      pending.get('task-a')!.resolve(snapshot('task-a', 'A early', 8));
    });

    // Nothing from A may be shown: the sheet still carries B's row-level revision
    // and must NOT have taken A's payload.
    const midway = screen.getByTestId('task-detail-sheet').textContent ?? '';
    expect(midway).not.toContain('rev 8');

    // B is still the owner; when it settles it must win.
    await act(async () => {
      pending.get('task-b')!.resolve(snapshot('task-b', 'B wins', 11));
    });
    await waitFor(() => expect(screen.getByTestId('task-detail-sheet').textContent).toContain('rev 11'));
    expect(screen.getByTestId('task-detail-sheet').textContent).not.toContain('rev 8');
  });

  it('surfaces an error when the current (newest) detail read fails', async () => {
    installFetchStub([TASK_A, TASK_B]);
    await openList();

    fireEvent.click(screen.getByTestId('task-row-task-a'));
    await waitFor(() => expect(pending.has('task-a')).toBe(true));

    await act(async () => {
      pending.get('task-a')!.reject(new Error('current failure'));
    });

    await waitFor(() => expect(screen.queryByTestId('tasks-backend-error')).not.toBeNull());
    // The row we already had is still shown: no fabricated success data.
    expect(screen.getByTestId('task-detail-sheet').textContent).toContain('task-a');
  });
});
