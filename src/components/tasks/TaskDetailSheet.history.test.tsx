import { render, screen, within } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import type { ReactNode } from 'react';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { TaskDetailSheet } from '@/components/tasks/TaskDetailSheet';
import { AGENTS } from '@/data/agents';
import type { TaskRecord, TaskStatus } from '@/types';

function wrapper({ children }: { children: ReactNode }) {
  return (
    <SettingsProvider>
      <I18nProvider>{children}</I18nProvider>
    </SettingsProvider>
  );
}

const baseTask: TaskRecord = {
  id: 'task-history',
  title: { 'zh-CN': '演示任务', 'en-US': 'Demo task' },
  description: { 'zh-CN': '描述', 'en-US': 'Description' },
  agentId: AGENTS[0].id,
  status: 'completed',
  priority: 'medium',
  progress: 100,
  updatedAt: { 'zh-CN': '刚刚', 'en-US': 'just now' },
  createdAt: { 'zh-CN': '刚刚', 'en-US': 'just now' },
  dueLabel: { 'zh-CN': '今天', 'en-US': 'today' },
  origin: 'created',
  tags: [],
  steps: [],
  events: [],
};

function event(
  id: string,
  status: TaskStatus,
  atMs: number,
  message?: { 'zh-CN': string; 'en-US': string },
) {
  return { id, kind: 'status' as const, status, atMs, message };
}

describe('R1 task execution history', () => {
  it('renders the recorded event history from task.events', () => {
    const task: TaskRecord = {
      ...baseTask,
      events: [
        event('e1', 'queued', 1_700_000_000_000),
        event('e2', 'running', 1_700_000_001_000),
        event('e3', 'completed', 1_700_000_002_000),
      ],
    };

    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });

    const history = screen.getByTestId('task-execution-history');
    expect(history).toBeInTheDocument();
    const list = within(history).getByTestId('task-execution-history-list');
    const items = list.querySelectorAll('li');
    expect(items).toHaveLength(3);
    expect(items[0]).toHaveAttribute('data-status', 'queued');
    expect(items[1]).toHaveAttribute('data-status', 'running');
    expect(items[2]).toHaveAttribute('data-status', 'completed');
    // Timestamps are rendered for each event.
    expect(within(history).getAllByText(/\d{2}:\d{2}:\d{2}/)).toHaveLength(3);
  });

  it('shows the empty state when there is no history', () => {
    render(<TaskDetailSheet task={baseTask} open onClose={() => {}} />, { wrapper });
    expect(screen.getByTestId('task-execution-history-empty')).toBeInTheDocument();
    expect(screen.queryByTestId('task-execution-history-list')).not.toBeInTheDocument();
  });

  it('shows the failure reason for a failed execution', () => {
    const task: TaskRecord = {
      ...baseTask,
      status: 'failed',
      failureReason: { 'zh-CN': '演示执行超时。', 'en-US': 'Demo execution timed out.' },
      events: [event('e1', 'queued', 1), event('e2', 'running', 2), event('e3', 'failed', 3)],
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });
    const reason = screen.getByTestId('task-execution-history-reason');
    expect(reason).toBeInTheDocument();
    expect(reason.textContent?.length).toBeGreaterThan(0);
  });

  it('renders a cancellation event without a failure reason', () => {
    const task: TaskRecord = {
      ...baseTask,
      status: 'cancelled',
      events: [event('e1', 'queued', 1), event('e2', 'cancelled', 2)],
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });
    const items = screen
      .getByTestId('task-execution-history-list')
      .querySelectorAll('li');
    expect(items).toHaveLength(2);
    expect(items[1]).toHaveAttribute('data-status', 'cancelled');
    expect(screen.queryByTestId('task-execution-history-reason')).not.toBeInTheDocument();
  });

  it('does not synthesise events it was not given', () => {
    const task: TaskRecord = {
      ...baseTask,
      status: 'failed',
      events: [event('e1', 'queued', 1)],
    };
    render(<TaskDetailSheet task={task} open onClose={() => {}} />, { wrapper });
    const items = screen
      .getByTestId('task-execution-history-list')
      .querySelectorAll('li');
    // Only the single stored event is rendered; nothing inferred from status.
    expect(items).toHaveLength(1);
    expect(items[0]).toHaveAttribute('data-status', 'queued');
  });
});
