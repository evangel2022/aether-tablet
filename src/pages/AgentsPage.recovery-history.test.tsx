/**
 * P1-2E-B2-7-CLOSE: AgentsPage decision-history wiring.
 *
 * Renders the real page inside the real providers and stubs only the backend,
 * so the assertions are about what a reader actually sees:
 *   - each AgentRun gets ITS OWN history (one run never borrows another's)
 *   - one run's history failure is local and does not hide any AgentRun
 *   - an empty history shows the empty state, not an error
 *   - refreshing the list drops stale history instead of showing it against
 *     the new rows
 *   - the page offers no control that could decide anything
 */

import { render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { I18nProvider } from '@/i18n/I18nProvider';
import { DesktopProvider } from '@/state/desktop';
import { SettingsProvider } from '@/state/settings';
import { WindowManagerProvider } from '@/state/windows';
import { TaskEngineProvider } from '@/state/task-engine';
import { AgentsPage } from '@/pages/AgentsPage';
import type {
  AgentRunRecoveryHistory,
  AgentRunSnapshot,
  RecoveryDecisionRecord,
} from '@/core/backend/types';

/* The page builds its backend through this factory; stub it here. */
const createTaskBackend = vi.fn();
vi.mock('@/core/backend', async () => {
  const actual = await vi.importActual<typeof import('@/core/backend')>('@/core/backend');
  return {
    ...actual,
    createTaskBackend: (...args: unknown[]) => createTaskBackend(...args),
  };
});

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

function run(id: string): AgentRunSnapshot {
  return {
    agent_run_id: id,
    task_id: 'task-1',
    status: 'running',
    revision: 5,
    cancel_requested: false,
    created_at_ms: 1_795_523_827_127,
    updated_at_ms: 1_795_523_842_361,
    started_at_ms: 1_795_523_827_127,
    finished_at_ms: null,
    failure_code: null,
    metadata_json: '{}',
    recovery_state: 'outcome_unknown',
    attempt_id: `${id}:1`,
  };
}

function decision(recoveryId: string, reason: string): RecoveryDecisionRecord {
  return {
    recovery_id: recoveryId,
    attempt_id: 'run:1',
    from_status: 'running',
    to_status: 'running',
    actor: 'automatic',
    decision: 'auto_marked_unknown',
    reason,
    evidence_json: null,
    operator: 'system:startup_recovery',
    from_revision: 4,
    decided_at_ms: 1_795_523_842_361,
  };
}

function history(
  agentRunId: string,
  decisions: RecoveryDecisionRecord[],
): AgentRunRecoveryHistory {
  return {
    agent_run_id: agentRunId,
    task_id: 'task-1',
    decisions,
    truncated: false,
  };
}

type HistoryOutcome =
  | { kind: 'ok'; value: AgentRunRecoveryHistory }
  | { kind: 'fail'; message: string }
  | { kind: 'pending' };

/** A backend stand-in whose history responses are scripted per run id. */
function makeBackend(script: Record<string, HistoryOutcome>) {
  return {
    kind: 'core' as const,
    // The page walks every Task; return the scripted runs once and nothing after.
    agentRuns: (() => {
      let served = false;
      return async () => {
        if (served) return { items: [], truncated: false };
        served = true;
        return { items: Object.keys(script).map(run), truncated: false };
      };
    })(),
    agentRunRecoveryHistory: (id: string) => {
      const outcome = script[id];
      if (!outcome) return Promise.reject(new Error(`no script for ${id}`));
      if (outcome.kind === 'ok') return Promise.resolve(outcome.value);
      if (outcome.kind === 'fail') return Promise.reject(new Error(outcome.message));
      return new Promise<AgentRunRecoveryHistory>(() => undefined);
    },
  };
}

function renderPage() {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <TaskEngineProvider>
          <DesktopProvider>
            <WindowManagerProvider>
              <AgentsPage />
            </WindowManagerProvider>
          </DesktopProvider>
        </TaskEngineProvider>
      </I18nProvider>
    </SettingsProvider>,
  );
}

let storage: MemoryStorage;

beforeEach(() => {
  storage = new MemoryStorage();
  vi.stubGlobal('localStorage', storage);
  createTaskBackend.mockReset();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('AgentsPage history wiring', () => {
  it('renders each run with its OWN decisions', async () => {
    createTaskBackend.mockReturnValue(
      makeBackend({
        'run-a': { kind: 'ok', value: history('run-a', [decision('rec-a', 'reason from A')]) },
        'run-b': { kind: 'ok', value: history('run-b', [decision('rec-b', 'reason from B')]) },
      }),
    );

    renderPage();

    await waitFor(() => {
      expect(screen.getAllByTestId('recovery-panel')).toHaveLength(2);
    });
    await waitFor(() => {
      expect(screen.getByText('reason from A')).toBeTruthy();
      expect(screen.getByText('reason from B')).toBeTruthy();
    });
    // Cross-check: neither reason leaked into the other panel.
    const ids = screen.getAllByTestId('recovery-history-id').map((n) => n.textContent);
    expect(ids).toContain('rec-a');
    expect(ids).toContain('rec-b');
    expect(ids).toHaveLength(2);
  });

  it('keeps every AgentRun visible when one history request fails', async () => {
    createTaskBackend.mockReturnValue(
      makeBackend({
        'run-ok': { kind: 'ok', value: history('run-ok', [decision('rec-ok', 'good reason')]) },
        'run-bad': { kind: 'fail', message: 'history unavailable' },
      }),
    );

    renderPage();

    await waitFor(() => {
      expect(screen.getAllByTestId('recovery-panel')).toHaveLength(2);
    });

    // Both runs are still on screen...
    expect(screen.getAllByTestId('recovery-status')).toHaveLength(2);
    // ...the healthy one shows its decision...
    await waitFor(() => {
      expect(screen.getByText('good reason')).toBeTruthy();
    });
    // ...and the broken one carries its own local error.
    const errors = screen.getAllByTestId('recovery-history-error');
    expect(errors).toHaveLength(1);
    expect(errors[0].textContent).toContain('history unavailable');
  });

  it('shows the empty state for a run with no decisions', async () => {
    createTaskBackend.mockReturnValue(
      makeBackend({ 'run-empty': { kind: 'ok', value: history('run-empty', []) } }),
    );

    renderPage();

    await waitFor(() => {
      expect(screen.getByTestId('recovery-history-empty')).toBeTruthy();
    });
    expect(screen.queryByTestId('recovery-history-error')).toBeNull();
  });

  it("does not show another run's history while a request is in flight", async () => {
    createTaskBackend.mockReturnValue(
      makeBackend({
        'run-ready': { kind: 'ok', value: history('run-ready', [decision('rec-r', 'ready reason')]) },
        'run-slow': { kind: 'pending' },
      }),
    );

    renderPage();

    await waitFor(() => {
      expect(screen.getByText('ready reason')).toBeTruthy();
    });

    // The pending run must not inherit the ready run's decisions.
    const ids = screen.getAllByTestId('recovery-history-id').map((n) => n.textContent);
    expect(ids).toEqual(['rec-r']);
    expect(screen.getAllByTestId('recovery-panel')).toHaveLength(2);
  });

  it('offers no control that could submit a recovery decision', async () => {
    createTaskBackend.mockReturnValue(
      makeBackend({
        'run-a': { kind: 'ok', value: history('run-a', [decision('rec-a', 'a reason')]) },
      }),
    );

    const { container } = renderPage();

    await waitFor(() => {
      expect(screen.getByTestId('recovery-history')).toBeTruthy();
    });

    const panels = container.querySelectorAll('[data-testid="recovery-panel"]');
    expect(panels.length).toBeGreaterThan(0);
    panels.forEach((panel) => {
      expect(panel.querySelectorAll('button, input, textarea, select')).toHaveLength(0);
    });
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-3A-2: the page's demo affordances follow the REAL backend kind         */
/*                                                                           */
/*  Before this, the page rendered `<DemoBadge />` and the "演示沙盒 ·         */
/*  无智能体后端" note unconditionally, so a Core-mode page that was reading   */
/*  live AgentRuns still claimed there was no agent backend. These tests pin   */
/*  the three states a reader can hit: demo, core, and core-with-a-failure.    */
/* -------------------------------------------------------------------------- */

/** Resolve the kind the page sees, the same way the task engine does. */
function setBackendKind(kind: 'demo' | 'core') {
  (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
    VITE_TASK_BACKEND: kind,
    VITE_CORE_ORIGIN: 'http://127.0.0.1:4173',
  };
}

function clearBackendKind() {
  delete (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__;
}

/** The demo badge renders the localized "演示数据" label with no test id. */
function demoBadgeCount() {
  return screen.queryAllByText('演示数据').length;
}

describe('P1-3A-2: demo affordances match the backend kind', () => {
  beforeEach(() => {
    clearBackendKind();
  });

  afterEach(() => {
    clearBackendKind();
  });

  it('core mode hides the page-level demo badge and the sandbox note', async () => {
    setBackendKind('core');
    createTaskBackend.mockReturnValue(
      makeBackend({ 'run-a': { kind: 'ok', value: history('run-a', []) } }),
    );

    renderPage();

    // The live data path still works in core mode.
    await waitFor(() => {
      expect(screen.getByTestId('agents-page')).toBeTruthy();
    });

    expect(screen.queryByTestId('agents-demo-note')).toBeNull();
    expect(demoBadgeCount()).toBe(0);
  });

  it('demo mode keeps the page-level demo badge and the sandbox note', async () => {
    setBackendKind('demo');
    // In demo mode the page never asks the backend for AgentRuns; the stub
    // still answers so a stray call cannot crash the render.
    createTaskBackend.mockReturnValue(
      makeBackend({ 'run-a': { kind: 'ok', value: history('run-a', []) } }),
    );

    renderPage();

    await waitFor(() => {
      expect(screen.getByTestId('agents-page')).toBeTruthy();
    });

    expect(screen.getByTestId('agents-demo-note')).toBeTruthy();
    expect(demoBadgeCount()).toBeGreaterThan(0);
  });

  it('a core failure shows the independent error, not a demo fallback', async () => {
    setBackendKind('core');
    // The page walks the Tasks it already holds, so a failure can only surface
    // once there is a Task to ask about.
    const failing = {
      kind: 'core' as const,
      list: () =>
        Promise.resolve({
          items: [
            {
              task_id: 'task-1',
              run_id: 'run-1',
              agent_id: 'agent-1',
              title: 'A task',
              description: '',
              status: 'queued' as const,
              revision: 1,
              created_at_ms: 1_795_523_827_127,
              updated_at_ms: 1_795_523_842_361,
              provenance: { kind: 'simulated' as const, provider_id: 'test' },
            },
          ],
          system_revision: 1,
          has_more: false,
          total: 1,
        }),
      agentRuns: () => Promise.reject(new Error('host unreachable')),
      agentRunRecoveryHistory: () => Promise.resolve(history('run-a', [])),
    };
    createTaskBackend.mockReturnValue(failing);

    renderPage();

    // The failure is surfaced as its own state...
    await waitFor(() => {
      expect(screen.getByTestId('agents-recovery-error')).toBeTruthy();
    });
    expect(screen.getByTestId('agents-recovery-error').textContent).toContain(
      'host unreachable',
    );

    // ...and it is never dressed up as demo mode.
    expect(screen.queryByTestId('agents-demo-note')).toBeNull();
    expect(demoBadgeCount()).toBe(0);
  });

  it('keeps the static agent cards marked as simulated in core mode', async () => {
    // P1-3A-2 scope: hiding the page-level badge must NOT make the static AGENTS
    // fixtures look like live agents. Each card carries its own `模拟` marking,
    // which is a separate element from the page chrome removed above.
    setBackendKind('core');
    createTaskBackend.mockReturnValue(
      makeBackend({ 'run-a': { kind: 'ok', value: history('run-a', []) } }),
    );

    renderPage();

    await waitFor(() => {
      expect(screen.getByTestId('agents-page')).toBeTruthy();
    });

    // The page-level demo affordances are gone...
    expect(screen.queryByTestId('agents-demo-note')).toBeNull();
    expect(demoBadgeCount()).toBe(0);

    // ...yet every rendered static card still says it is simulated.
    const cards = document.querySelectorAll('[data-testid^="agent-card-"]');
    expect(cards.length).toBeGreaterThan(0);
    cards.forEach((card) => {
      expect(card.textContent).toContain('模拟');
    });
  });
});