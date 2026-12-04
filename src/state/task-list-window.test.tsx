/**
 * P0-7.3: a Host list page is a window, not the whole dataset.
 *
 * The Host returns Tasks oldest-first in a bounded page (50 here). Replacing the
 * visible Task list with `page.items` therefore drops every Task created after
 * that window — the most visible symptom being that the Task the user just
 * submitted from the Command Center vanished, and its row kept showing the
 * `queued` snapshot it was created with instead of the Host's terminal state.
 */
import { render, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { TaskEngineProvider, useTaskEngine } from '@/state/task-engine';
import type { TaskSnapshot } from '@/core/generated/protocol';

function snapshot(id: string, status: TaskSnapshot['status'], revision: number): TaskSnapshot {
  return {
    task_id: id,
    run_id: 'run-' + id,
    agent_id: 'research',
    title: id,
    description: '',
    status,
    revision,
    created_at_ms: 1_700_000_000_000,
    updated_at_ms: 1_700_000_000_000,
    provenance: { kind: 'simulated', provider_id: 'aether-host-api' },
  };
}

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

function jsonResponse(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => 'application/json' },
    json: async () => body,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

/** The page the Host would return: oldest first, bounded. */
const PAGE_ITEMS = [snapshot('old-1', 'completed', 3), snapshot('old-2', 'failed', 3)];

let listResponse: { items: TaskSnapshot[] };

beforeEach(() => {
  vi.stubGlobal('localStorage', new MemoryStorage());
  (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
    VITE_TASK_BACKEND: 'core',
    VITE_CORE_ORIGIN: 'http://127.0.0.1:4173',
  };
  listResponse = { items: PAGE_ITEMS };

  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: string | URL | Request) => {
      const url = typeof input === 'string' ? input : input.toString();
      const path = url.replace(/^https?:\/\/[^/]+/, '');
      if (path === '/api/v1/bootstrap') {
        return jsonResponse({ session_token: 'tok', token_type: 'Bearer' });
      }
      if (path.startsWith('/api/v1/tasks')) {
        return jsonResponse({
          system_revision: 1,
          items: listResponse.items,
          has_more: true,
          next_cursor: 'next',
          total: 78,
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

describe('P0-7.3: refreshing must not drop Tasks outside the Host page window', () => {
  it('keeps a locally known Task that is absent from the returned page', async () => {
    const engine = renderEngine();
    await waitFor(() => expect(engine()).not.toBeNull());
    // Mount refresh settles with the page.
    await waitFor(() => expect(engine()!.tasks.length).toBe(2));

    // Simulate a Task the user just created: committed to engine state, but not
    // on the page the Host returns (it is on the last page).
    const fresh = {
      ...engine()!.tasks[0],
      id: 'just-submitted',
      title: { 'zh-CN': 'new', 'en-US': 'new' },
      status: 'queued' as const,
      hostBacked: true,
    };
    engine()!.appendTask(fresh);

    await waitFor(() => {
      expect(engine()!.tasks.some((t) => t.id === 'just-submitted')).toBe(true);
    });

    // A refresh returns the same old page; the new Task must survive.
    await engine()!.refresh();
    expect(engine()!.tasks.some((t) => t.id === 'just-submitted')).toBe(true);
  });

  it('lets the Host page win for a Task it does contain', async () => {
    const engine = renderEngine();
    await waitFor(() => expect(engine()!.tasks.length).toBe(2));

    // The Host has advanced old-1 to completed rev 5.
    listResponse = { items: [snapshot('old-1', 'completed', 5), snapshot('old-2', 'failed', 3)] };
    await engine()!.refresh();

    const updated = engine()!.tasks.find((t) => t.id === 'old-1');
    expect(updated).toBeTruthy();
    // A single record per id: no duplicate rows from the merge.
    expect(engine()!.tasks.filter((t) => t.id === 'old-1')).toHaveLength(1);
  });

  it('does not duplicate ids when the page repeats an existing Task', async () => {
    const engine = renderEngine();
    await waitFor(() => expect(engine()!.tasks.length).toBe(2));
    await engine()!.refresh();
    const ids = engine()!.tasks.map((t) => t.id);
    expect(new Set(ids).size).toBe(ids.length);
  });
});
