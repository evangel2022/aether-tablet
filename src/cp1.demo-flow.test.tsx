import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import App from '@/App';

/* jsdom has no localStorage in this environment. */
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
});

afterEach(() => {
  vi.useRealTimers();
  window.localStorage.clear();
});

async function goToTasks(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByTestId('nav-tasks'));
  await screen.findByTestId('tasks-page');
}

describe('CP1 customer demo flow', () => {
  it('renders the desktop shell with the launch navigation', async () => {
    render(<App />);
    expect(await screen.findByTestId('desktop-shell')).toBeInTheDocument();
    // The rail lists every page of the shell, in its original order.
    for (const id of [
      'home',
      'command',
      'assistant',
      'chat',
      'agents',
      'tasks',
      'apps',
      'files',
      'memory',
      'settings',
    ]) {
      expect(screen.getByTestId(`nav-${id}`)).toBeInTheDocument();
    }
  });

  it('opens on Home', async () => {
    render(<App />);
    expect(await screen.findByTestId('home-page')).toBeInTheDocument();
  });

  it('creates a demo task from the Tasks page and runs it to completion', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
    render(<App />);
    await goToTasks(user);

    await user.click(screen.getByTestId('tasks-new-plan'));
    const dialog = await screen.findByTestId('task-create-dialog');
    expect(dialog).toBeInTheDocument();

    await user.type(screen.getByTestId('task-create-title'), 'Quarterly demo brief');
    await user.selectOptions(screen.getByTestId('task-create-agent'), 'research');
    await user.click(screen.getByTestId('task-create-submit'));

    // The dialog closes and the task appears in the list.
    await waitFor(() => {
      expect(screen.queryByTestId('task-create-dialog')).not.toBeInTheDocument();
    });
    expect(await screen.findByText('Quarterly demo brief')).toBeInTheDocument();

    // The new task starts in the queued state and can be started.
    const startButtons = screen.getAllByTestId(/^task-start-/);
    expect(startButtons.length).toBeGreaterThan(0);
    await user.click(startButtons[0]);

    // Deterministic lifecycle completes after the simulated step.
    await act(async () => {
      vi.advanceTimersByTime(3000);
    });
    await waitFor(() => {
      expect(screen.queryAllByTestId(/^task-start-/).length).toBeLessThan(
        startButtons.length,
      );
    });
  });

  it('shows a validation error for a blank title', async () => {
    const user = userEvent.setup();
    render(<App />);
    await goToTasks(user);
    await user.click(screen.getByTestId('tasks-new-plan'));
    await screen.findByTestId('task-create-dialog');
    // Submit stays disabled until a title and agent exist.
    expect(screen.getByTestId('task-create-submit')).toBeDisabled();
    await user.selectOptions(screen.getByTestId('task-create-agent'), 'research');
    // Title still blank: submission remains blocked.
    expect(screen.getByTestId('task-create-submit')).toBeDisabled();
  });

  it('offers the status filters a user can actually need', async () => {
    const user = userEvent.setup();
    render(<App />);
    await goToTasks(user);
    const filters = screen.getByTestId('task-filters');
    const pills = filters.querySelectorAll('button');
    // One 'all' pill plus the five reachable statuses.
    //
    // P0-7.3: review is deliberately absent. Ordinary Tasks are never
    // routed through human review, so offering that filter would advertise
    // a step the product cannot perform.
    expect(pills.length).toBe(6);
    expect(filters.textContent ?? '').not.toMatch(/Needs review/);
  });
});
