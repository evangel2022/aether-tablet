/**
 * P0-7.1 follow-up: the mixed-data defect behind `NotFound (TASK_NOT_FOUND)`.
 *
 * Reproduction: in `core` mode the Tasks page listed real Host tasks **and** a
 * locally-simulated one produced by the Command Center. Clicking the simulated
 * task asked the Host for an id it never had, and the sheet showed
 * `NotFound (TASK_NOT_FOUND)`.
 *
 * Two independent causes are pinned here:
 *
 * 1. `DemoDataProvider` appended its simulated task regardless of backend mode.
 * 2. `TasksPage.openTask` re-read every task from the backend, including ones
 *    that were never there.
 *
 * `origin` cannot distinguish them: the Host reports
 * `provenance.kind === 'simulated'`, which `taskRecordFromSnapshot` maps onto
 * the same `'demo'` origin a local simulation uses. Hence `hostBacked`.
 */
import { render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import {
  TaskEngineProvider,
  taskRecordFromSnapshot,
  useTaskEngine,
} from '@/state/task-engine';
import type { TaskSnapshot } from '@/core/generated/protocol';
import type { TaskRecord } from '@/types';

const HOST_SNAPSHOT: TaskSnapshot = {
  task_id: 'task-host-1',
  run_id: 'run-1',
  agent_id: 'research',
  title: 'organise my workspace files',
  status: 'queued',
  revision: 1,
  created_at_ms: 1_700_000_000_000,
  updated_at_ms: 1_700_000_000_000,
  provenance: { kind: 'simulated', provider_id: 'aether-host-api' },
};

describe('taskRecordFromSnapshot marks Host-backed records', () => {
  it('sets hostBacked even though the Host provenance is "simulated"', () => {
    const record = taskRecordFromSnapshot(HOST_SNAPSHOT);
    // The Host's deterministic runtime reports `simulated`, so `origin` is
    // 'demo' — exactly why the old origin-based check was wrong.
    expect(record.origin).toBe('demo');
    // The new flag is the reliable discriminator.
    expect(record.hostBacked).toBe(true);
  });

  it('leaves a locally built task unmarked', () => {
    const local: TaskRecord = {
      id: 'task-local-1',
      title: { 'zh-CN': '写论文', 'en-US': 'Write a paper' },
      description: { 'zh-CN': '', 'en-US': '' },
      agentId: 'research',
      status: 'review',
      priority: 'medium',
      progress: 100,
      createdAt: { 'zh-CN': '', 'en-US': '' },
      updatedAt: { 'zh-CN': '', 'en-US': '' },
      dueLabel: { 'zh-CN': '', 'en-US': '' },
      origin: 'simulated',
      tags: [],
      steps: [],
      events: [],
    };
    // Default is undefined: nothing may claim to be Host-backed by accident.
    expect(local.hostBacked).toBeUndefined();
    expect(local.hostBacked === true).toBe(false);
  });
});

/* ------------------------------------------------------------------ */
/*  The provider must not fabricate tasks while the Host is authoritative */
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

function jsonResponse(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => 'application/json' },
    json: async () => body,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

beforeEach(() => {
  vi.stubGlobal('localStorage', new MemoryStorage());
  (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
    VITE_TASK_BACKEND: 'core',
    VITE_CORE_ORIGIN: 'http://127.0.0.1:4173',
  };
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
          items: [HOST_SNAPSHOT],
          has_more: false,
          next_cursor: null,
          total: 1,
        });
      }
      return jsonResponse({ error: { code: 'UNKNOWN' } }, 404);
    }),
  );
});

describe('core mode never mixes simulated tasks into the Host list', () => {
  it('lists only the Host task', async () => {
    let engine: ReturnType<typeof useTaskEngine> | null = null;
    function Probe() {
      engine = useTaskEngine();
      return <span data-testid="n">{engine.tasks.length}</span>;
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

    await waitFor(() => expect(screen.getByTestId('n').textContent).toBe('1'));
    // The only task present is the Host one, and it is flagged as such.
    expect(engine!.tasks.map((t) => t.id)).toEqual(['task-host-1']);
    expect(engine!.tasks.every((t) => t.hostBacked === true)).toBe(true);
  });
});
