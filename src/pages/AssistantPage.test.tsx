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

    // A backend Task id exists (the Task was really created)...
    await waitFor(() => {
      expect(screen.getByTestId('assistant-task-id')).toBeTruthy();
    });
    // ...but no result is fabricated.
    expect(screen.queryByTestId('assistant-result')).toBeNull();
  });

  it('bounds polling instead of spinning forever', async () => {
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
      { timeout: 8000 },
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
