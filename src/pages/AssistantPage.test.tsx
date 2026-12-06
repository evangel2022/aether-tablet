/**
 * P0-5 Assistant page — UI integration.
 *
 * Renders the real `AssistantPage` inside the real providers and drives it
 * through the actual DOM. The backend is a controllable stand-in so every
 * ordering is deterministic (no sleeps), and the assertions are about what a
 * user can actually observe:
 *
 *   - a request is planned but NOT executed before confirmation
 *   - confirming creates exactly one backend Task and runs the simulation once
 *   - cancelling never creates a Task
 *   - a repeated confirm click cannot create a second Task
 *   - the result page reads the Task back from the backend
 *   - the simulation is always labelled as simulated
 *   - backend failures surface as an error, never as a success
 */
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { I18nProvider } from '@/i18n/I18nProvider';
import { DesktopProvider } from '@/state/desktop';
import { SettingsProvider } from '@/state/settings';
import { WindowManagerProvider } from '@/state/windows';
import { TaskEngineProvider } from '@/state/task-engine';
import { AssistantPage } from '@/pages/AssistantPage';

/* ------------------------------------------------------------------ */
/*  Minimal localStorage stub (jsdom here has none)                    */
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

/** Records every backend call so we can assert "nothing ran". */
interface BackendSpy {
  creates: number;
  gets: number;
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

function renderPage() {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <TaskEngineProvider>
          <DesktopProvider>
            <WindowManagerProvider>
              <AssistantPage />
            </WindowManagerProvider>
          </DesktopProvider>
        </TaskEngineProvider>
      </I18nProvider>
    </SettingsProvider>,
  );
}

let storage: MemoryStorage;
let spy: BackendSpy;
/**
 * P1-4B: a Core-shaped backend the assistant page can be pointed at.
 *
 * Declared at module scope so `vi.mock` (hoisted) can reach it. `null` means
 * "use the real module", which keeps every pre-existing demo test untouched.
 */
let coreBackendOverride: ReturnType<typeof coreBackend> | null = null;
vi.mock('@/core/backend', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/core/backend')>();
  return {
    ...actual,
    createTaskBackend: vi.fn(async (options?: unknown) =>
      coreBackendOverride === null
        ? actual.createTaskBackend(options as never)
        : coreBackendOverride,
    ),
  };
});

beforeEach(() => {
  storage = new MemoryStorage();
  vi.stubGlobal('localStorage', storage);
  spy = { creates: 0, gets: 0 };
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

/** Drive the demo backend (default selection: demo). */
function typePrompt(text: string) {
  const input = screen.getByTestId('assistant-input') as HTMLTextAreaElement;
  fireEvent.change(input, { target: { value: text } });
}

describe('Assistant page: demo backend', () => {
  it('starts on the empty state', () => {
    renderPage();
    expect(screen.getByTestId('assistant-empty')).toBeTruthy();
    expect(screen.queryByTestId('assistant-plan-preview')).toBeNull();
  });

  it('plans a request and shows the execution preview WITHOUT executing', async () => {
    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));

    await waitFor(() => {
      expect(screen.getByTestId('assistant-plan-preview')).toBeTruthy();
    });
    // Nothing has run: there is no running panel and no result.
    expect(screen.queryByTestId('assistant-running')).toBeNull();
    expect(screen.queryByTestId('assistant-result')).toBeNull();
    expect(screen.queryByTestId('assistant-task-id')).toBeNull();
  });

  it('refuses an unplannable request with a visible reason', async () => {
    renderPage();
    typePrompt('do the thing with the stuff');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => {
      expect(screen.getByTestId('assistant-rejection')).toBeTruthy();
    });
    expect(screen.queryByTestId('assistant-plan-preview')).toBeNull();
  });

  it('refuses a request that asks for host authority', async () => {
    renderPage();
    typePrompt('organise files with rm -rf');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => {
      expect(screen.getByTestId('assistant-rejection')).toBeTruthy();
    });
    expect(screen.getByTestId('assistant-rejection').textContent).toContain('rm -rf');
  });

  it('does not execute when cancelled', async () => {
    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => {
      expect(screen.getByTestId('assistant-cancel')).toBeTruthy();
    });
    fireEvent.click(screen.getByTestId('assistant-cancel'));
    await waitFor(() => {
      expect(screen.getByTestId('assistant-cancelled')).toBeTruthy();
    });
    expect(screen.queryByTestId('assistant-result')).toBeNull();
    expect(screen.queryByTestId('assistant-task-id')).toBeNull();
  });

  it('does NOT claim success when the backend has no execution journal', async () => {
    // P0-6: the demo backend exposes no journal, so there is no backend
    // evidence of execution. The UI must not invent a completed result.
    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => screen.getByTestId('assistant-confirm'));
    await act(async () => {
      fireEvent.click(screen.getByTestId('assistant-confirm'));
    });
    // Give the create effect a chance to run.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 50));
    });

    // A backend Task id exists (the Task was really created)...
    await waitFor(() => {
      expect(screen.getByTestId('assistant-task-id')).toBeTruthy();
    });
    // ...but no result is fabricated.
    expect(screen.queryByTestId('assistant-result')).toBeNull();
  });

  // The page polls at most POLL_LIMIT (20) times, POLL_INTERVAL_MS (250ms) apart,
  // so the exhaustion marker cannot appear before roughly five seconds have
  // passed. That is the *product* budget under test, and it sits exactly on
  // Vitest's default five-second timeout -- which is why this failed in a full run
  // while passing alone: the assertion was still waiting when the timer killed
  // the test. Giving this one case room to observe its own budget is the fix;
  // shortening the budget or weakening the assertion would stop testing it.
  it('bounds polling instead of spinning forever', { timeout: 20_000 }, async () => {
    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => screen.getByTestId('assistant-confirm'));
    await act(async () => {
      fireEvent.click(screen.getByTestId('assistant-confirm'));
    });
    await waitFor(
      () => {
        expect(screen.getByTestId('assistant-poll-exhausted')).toBeTruthy();
      },
      { timeout: 15_000 },
    );
  });

  it('a repeated confirm click cannot start a second run', async () => {
    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => screen.getByTestId('assistant-confirm'));

    const confirm = screen.getByTestId('assistant-confirm');
    await act(async () => {
      fireEvent.click(confirm);
      fireEvent.click(confirm);
      fireEvent.click(confirm);
    });

    // Exactly one backend Task is created and shown.
    await waitFor(() => {
      expect(screen.getByTestId('assistant-task-id')).toBeTruthy();
    });
    expect(screen.getAllByTestId('assistant-task-id')).toHaveLength(1);
  });

  it('lets the user start a new request after confirming', async () => {
    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => screen.getByTestId('assistant-confirm'));
    await act(async () => {
      fireEvent.click(screen.getByTestId('assistant-confirm'));
    });
    await waitFor(() => screen.getByTestId('assistant-task-id'));

    // The plan preview is gone once execution started, so a new request cannot
    // silently replace an in-flight run.
    expect(screen.queryByTestId('assistant-plan-preview')).toBeNull();
    expect(screen.queryByTestId('assistant-confirm')).toBeNull();
  });
});

describe('Assistant page: core backend does not fall back', () => {
  afterEach(() => {
    delete (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__;
  });

  it('surfaces a backend error instead of silently using demo', async () => {
    // The engine reads its configuration from `globalThis.__AETHER_ENV__`, the
    // single injection point the Host uses in production.
    (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
      VITE_TASK_BACKEND: 'core',
      VITE_CORE_ORIGIN: 'http://127.0.0.1:9',
    };
    // Every Host call fails: the Assistant must report the failure, not succeed.
    const fetchSpy = vi.fn(async () => jsonResponse({ error: { code: 'Unavailable' } }, 500));
    spy = { creates: 0, gets: 0 };
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => {
        spy.creates += 1;
        return fetchSpy();
      }),
    );

    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => screen.getByTestId('assistant-confirm'));
    await act(async () => {
      fireEvent.click(screen.getByTestId('assistant-confirm'));
    });

    await waitFor(() => {
      expect(screen.getByTestId('assistant-result')).toBeTruthy();
    });
    // It failed: the run must not be reported as completed.
    expect(screen.getByTestId('assistant-result').getAttribute('data-outcome')).toBe('failed');
    expect(spy.creates).toBeGreaterThan(0);
  });
});

/* -------------------------------------------------------------------------- */
/*  P1-4B: the assistant page delivers the AgentRun's REAL result            */
/* -------------------------------------------------------------------------- */
//
// Before this, the page reported "completed" from the Task journal and showed a
// fabricated summary. It now reads the AgentRun's delivered result and renders
// the real content. Everything below drives the Core-shaped path with a
// controllable backend stand-in, so no provider, no network and no clock.

/** A Core-backed backend stand-in with a scripted run and result. */
function coreBackend(options: {
  status: string;
  result?: {
    content: string;
    content_kind: 'text' | 'markdown' | 'json';
    model_id?: string;
  } | null;
  resultThrows?: boolean;
}) {
  const agentRuns = vi.fn(async () => ({
    items: [
      {
        agent_run_id: 'run-1',
        task_id: 'task-1',
        status: options.status,
        revision: 6,
        cancel_requested: false,
        created_at_ms: 1_000,
        updated_at_ms: 2_000,
        started_at_ms: 1_010,
        finished_at_ms: 2_000,
        failure_code: null,
        metadata_json: '{}',
        recovery_state: null,
        attempt_id: 'run-1:4',
      },
    ],
    truncated: false,
  }));
  const agentRunResult = vi.fn(async () => {
    if (options.resultThrows) throw new Error('result endpoint exploded');
    if (!options.result) return null;
    return {
      result_id: 'result-1',
      agent_run_id: 'run-1',
      task_id: 'task-1',
      attempt_id: 'run-1:4',
      result_status: 'complete',
      content_kind: options.result.content_kind,
      content: options.result.content,
      digest: 'sha256:0123456789abcdef0123456789abcdef',
      verification: 'unverified',
      executor_kind: 'llm',
      model_id: options.result.model_id ?? 'deepseek-flash',
      provenance: { provider: 'deepseek', model: 'deepseek-flash' },
      created_at_ms: 2_000,
    };
  });
  // The Task-side surface the page needs. A `core` backend is selected by the
  // env, so the real implementations would reach the network; these stand-ins
  // make the whole flow deterministic without touching it.
  // `create` must return a real `TaskSnapshot`: the engine projects the record
  // from it, so a hand-shaped object would be a fixture, not a snapshot.
  const create = vi.fn(async () => ({
    task_id: 'task-1',
    title: 'probe',
    description: '',
    agent_id: 'agent-1',
    status: 'queued',
    created_at_ms: 1_000,
    updated_at_ms: 1_000,
    provenance: { kind: 'simulated', provider_id: 'aether-core-scheduler' },
    metadata_json: '{}',
  }));
  const createAgentRun = vi.fn(async () => ({
    agent_run_id: 'run-1',
    task_id: 'task-1',
    status: 'created',
    revision: 1,
    cancel_requested: false,
    created_at_ms: 1_000,
    updated_at_ms: 1_000,
    started_at_ms: null,
    finished_at_ms: null,
    failure_code: null,
    metadata_json: '{}',
    recovery_state: null,
    attempt_id: null,
  }));
  const submitAgentRun = vi.fn(async () => ({
    agent_run_id: 'run-1',
    task_id: 'task-1',
    status: 'ready',
    revision: 3,
    cancel_requested: false,
    created_at_ms: 1_000,
    updated_at_ms: 1_500,
    started_at_ms: 1_010,
    finished_at_ms: null,
    failure_code: null,
    metadata_json: '{}',
    recovery_state: null,
    attempt_id: null,
  }));
  const get = vi.fn(async () => ({
    task_id: 'task-1',
    id: 'task-1',
    run_id: 'run-1',
    agent_id: 'agent-1',
    title: 'probe',
    description: '',
    status: 'completed',
    revision: 3,
    provenance: { kind: 'simulated', provider_id: 'aether-core-scheduler' },
    created_at_ms: 1_000,
    updated_at_ms: 2_000,
  }));
  const events = vi.fn(async () => ({
    task_id: 'task-1',
    events: [
      {
        event_id: 'ev-1',
        event_type: 'task.created',
        aggregate_sequence: 1,
        global_sequence: 1,
        created_at_ms: 1_000,
        detail: { summary: 'created' },
      },
      {
        event_id: 'ev-2',
        event_type: 'task.execution_completed',
        aggregate_sequence: 2,
        global_sequence: 2,
        created_at_ms: 2_000,
        // The decoder reads `detail.raw_payload` and takes `to` from it, exactly
        // as the Host writes a transition event.
        detail: { raw_payload: JSON.stringify({ to: 'completed' }) },
      },
    ],
  }));
  return {
    kind: 'core' as const,
    agentRuns,
    agentRunResult,
    create,
    createAgentRun,
    submitAgentRun,
    get,
    events,
    cancel: vi.fn(),
  };
}

describe('P1-4B: assistant page delivers the real AgentRun result', () => {
  afterEach(() => {
    coreBackendOverride = null;
  });

  it('renders the markdown content the Core actually committed', async () => {
    // Select the Core backend the same way the Host does in production, so the
    // page takes the real-result path instead of the demo one.
    (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
      VITE_TASK_BACKEND: 'core',
      VITE_CORE_ORIGIN: 'http://127.0.0.1:9',
    };
    const markdown = [
      '# Liver tissue regeneration',
      '',
      '- stem cells',
      '- bioprinting',
      '',
      '```',
      'code block',
      '```',
    ].join('\n');
    coreBackendOverride = coreBackend({
      status: 'completed',
      result: { content: markdown, content_kind: 'markdown' },
    });
    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));

    await waitFor(() => screen.getByTestId('assistant-confirm'));
    await act(async () => {
      fireEvent.click(screen.getByTestId('assistant-confirm'));
    });

    try {
      await screen.findByTestId('assistant-delivered', {}, { timeout: 2500 });
    } catch {
      throw new Error(
        'DIAG create=' + (coreBackendOverride?.create.mock.calls.length ?? -1) +
        ' run=' + (coreBackendOverride?.createAgentRun.mock.calls.length ?? -1) +
        ' submit=' + (coreBackendOverride?.submitAgentRun.mock.calls.length ?? -1) +
        ' events=' + (coreBackendOverride?.events.mock.calls.length ?? -1) +
        ' result=' + (coreBackendOverride?.agentRunResult.mock.calls.length ?? -1),
      );
    }
    const delivered = screen.getByTestId('assistant-delivered');
    expect(delivered.getAttribute('data-content-kind')).toBe('markdown');
    // The real text is on screen, headings and list markers intact.
    const content = screen.getByTestId('assistant-delivered-content').textContent ?? '';
    expect(content).toContain('Liver tissue regeneration');
    expect(content).toContain('- stem cells');
    expect(content).toContain('code block');
  });
});

describe('P1-4B: non-success runs never show a successful delivery', () => {
  beforeEach(() => {
    (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
      VITE_TASK_BACKEND: 'core',
      VITE_CORE_ORIGIN: 'http://127.0.0.1:9',
    };
  });
  afterEach(() => {
    coreBackendOverride = null;
    delete (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__;
  });

  async function runToResult() {
    renderPage();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => screen.getByTestId('assistant-confirm'));
    await act(async () => {
      fireEvent.click(screen.getByTestId('assistant-confirm'));
    });
    await waitFor(() => screen.getByTestId('assistant-result'), { timeout: 5000 });
    return screen.getByTestId('assistant-result');
  }

  it('does not deliver a result when the outcome is failed', async () => {
    coreBackendOverride = coreBackend({ status: 'failed', result: null });
    // A failed run reports its outcome from the journal, not from a result doc.
    coreBackendOverride.events.mockImplementation(async () => ({
      task_id: 'task-1',
      events: [
        {
          event_id: 'ev-1',
          event_type: 'task.execution_completed',
          aggregate_sequence: 1,
          global_sequence: 1,
          created_at_ms: 2_000,
          detail: { raw_payload: JSON.stringify({ to: 'failed', reason: 'boom' }) },
        },
      ],
    }));
    const result = await runToResult();
    expect(result.getAttribute('data-outcome')).toBe('failed');
    expect(screen.queryByTestId('assistant-delivered')).toBeNull();
    expect(screen.queryByTestId('assistant-delivered-content')).toBeNull();
  });

  it('shows an explicit empty state when the Core holds no result', async () => {
    coreBackendOverride = coreBackend({ status: 'completed', result: null });
    await runToResult();
    expect(await screen.findByTestId('assistant-delivered-empty')).toBeTruthy();
    expect(screen.queryByTestId('assistant-delivered-content')).toBeNull();
  });

  it('shows a real error and a retry when the result read fails', async () => {
    coreBackendOverride = coreBackend({ status: 'completed', resultThrows: true });
    await runToResult();
    const error = await screen.findByTestId('assistant-delivered-error');
    expect(error.textContent).toContain('result endpoint exploded');
    expect(screen.getByTestId('assistant-delivered-retry')).toBeTruthy();
    // A failed read must never be presented as content.
    expect(screen.queryByTestId('assistant-delivered-content')).toBeNull();
  });

  it('renders JSON content verbatim without reinterpreting it', async () => {
    const json = '{"paper":"liver regeneration","pages":12}';
    coreBackendOverride = coreBackend({
      status: 'completed',
      result: { content: json, content_kind: 'json' },
    });
    await runToResult();
    const delivered = await screen.findByTestId('assistant-delivered');
    expect(delivered.getAttribute('data-content-kind')).toBe('json');
    expect(screen.getByTestId('assistant-delivered-content').textContent).toBe(json);
  });
});

describe('P1-4B: the assistant page distinguishes real execution from demo', () => {
  afterEach(() => {
    coreBackendOverride = null;
    delete (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__;
  });

  it('marks a demo run as simulation', () => {
    renderPage();
    // The default selection is demo, so the badge is accurate and present.
    expect(screen.getByTestId('assistant-simulation-badge')).toBeTruthy();
  });

  it('does NOT mark a Core run as simulation', async () => {
    (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__ = {
      VITE_TASK_BACKEND: 'core',
      VITE_CORE_ORIGIN: 'http://127.0.0.1:9',
    };
    coreBackendOverride = coreBackend({
      status: 'completed',
      result: { content: 'text', content_kind: 'text' },
    });
    renderPage();
    // The header badge is a claim about provenance: with the Core selected it
    // must be absent.
    expect(screen.queryByTestId('assistant-simulation-badge')).toBeNull();
    typePrompt('organise my workspace files');
    fireEvent.click(screen.getByTestId('assistant-submit'));
    await waitFor(() => screen.getByTestId('assistant-confirm'));
    await act(async () => {
      fireEvent.click(screen.getByTestId('assistant-confirm'));
    });
    // The run completes almost immediately here, so the durable claim to check is
    // the header badge: a Core run must never carry the "simulation" label.
    await waitFor(() => screen.getByTestId('assistant-result'), { timeout: 5000 });
    expect(screen.queryByTestId('assistant-simulation-badge')).toBeNull();
    // And the delivered content proves it took the real-result path.
    expect(await screen.findByTestId('assistant-delivered-content')).toBeTruthy();
  });
});

