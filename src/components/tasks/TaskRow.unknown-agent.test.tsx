/**
 * Page-level regression: a task row whose agent id is unknown.
 *
 * TaskRow receives its task as a prop, so it can be driven with exactly the data
 * that crashed the app: `agentId: 'b26u-agent'`, an id the static agent registry
 * does not know. Before the fix, getAgent returned undefined and AgentAvatar
 * threw while reading `.name`, taking down the whole React tree.
 */

import { describe, expect, it, vi } from 'vitest';
import { render, screen } from '@testing-library/react';
import { TaskRow } from '@/components/tasks/TaskRow';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { localized } from '@/i18n/localized';
import type { TaskRecord, AgentId } from '@/types';

function wrapper({ children }: { children: React.ReactNode }) {
  return (
    <SettingsProvider>
      <I18nProvider>{children}</I18nProvider>
    </SettingsProvider>
  );
}

const now = Date.now();

/** Build a task record whose agent id is cast the way task-engine does it. */
function task(id: string, agentId: string, title: string): TaskRecord {
  return {
    id,
    agentId: agentId as AgentId,
    title: localized(title, title),
    description: localized('desc', 'desc'),
    status: 'running',
    origin: 'created',
    priority: 'medium',
    progress: 40,
    steps: [],
    tags: [],
    createdAt: localized('just now', 'just now'),
    updatedAt: localized('just now', 'just now'),
    dueLabel: localized('none', 'none'),
    createdAtMs: now,
    updatedAtMs: now,
  };
}

const noop = () => undefined;
const handlers = { onOpen: noop, onStart: noop, onCancel: noop };

describe('TaskRow — unknown agent resilience', () => {
  it('renders a known-agent task', () => {
    const { container } = render(
      <TaskRow task={task('t1', 'research', 'Known task')} {...handlers} />,
      { wrapper },
    );
    expect(screen.getByText('Known task')).toBeTruthy();
    expect(container.querySelectorAll('[data-unknown-agent="true"]')).toHaveLength(0);
  });

  it('renders an unknown-agent task without throwing', () => {
    expect(() =>
      render(
        <TaskRow task={task('t2', 'b26u-agent', 'Unknown task')} {...handlers} />,
        { wrapper },
      ),
    ).not.toThrow();
  });

  it('shows the raw agent id for an unknown agent and invents no name', () => {
    const { container } = render(
      <TaskRow task={task('t2', 'b26u-agent', 'Unknown task')} {...handlers} />,
      { wrapper },
    );
    expect(container.querySelectorAll('[data-unknown-agent="true"]')).toHaveLength(1);
    // The original id survives into the rendered text.
    expect(container.textContent).toContain('b26u-agent');
  });

  it('renders a mixed list of known and unknown agent rows', () => {
    const rows = [
      task('t1', 'research', 'Known A'),
      task('t2', 'b26u-agent', 'Unknown B'),
      task('t3', 'coding', 'Known C'),
    ];
    const { container } = render(
      <div>
        {rows.map((t) => (
          <TaskRow key={t.id} task={t} {...handlers} />
        ))}
      </div>,
      { wrapper },
    );
    expect(screen.getByText('Known A')).toBeTruthy();
    expect(screen.getByText('Unknown B')).toBeTruthy();
    expect(screen.getByText('Known C')).toBeTruthy();
    expect(container.querySelectorAll('[data-unknown-agent="true"]')).toHaveLength(1);
  });

  it('renders a list of only unknown agent rows', () => {
    const rows = [task('t1', 'b26u-agent', 'Unknown A'), task('t2', '??', 'Unknown B')];
    const { container } = render(
      <div>
        {rows.map((t) => (
          <TaskRow key={t.id} task={t} {...handlers} />
        ))}
      </div>,
      { wrapper },
    );
    expect(screen.getByText('Unknown A')).toBeTruthy();
    expect(screen.getByText('Unknown B')).toBeTruthy();
    expect(container.querySelectorAll('[data-unknown-agent="true"]')).toHaveLength(2);
  });

  it('does not write to the task record while rendering', () => {
    const original = task('t2', 'b26u-agent', 'Unknown task');
    const snapshot = JSON.stringify(original);
    render(<TaskRow task={original} {...handlers} />, { wrapper });
    expect(JSON.stringify(original)).toBe(snapshot);
    expect(vi.isMockFunction(noop)).toBe(false);
  });
});
