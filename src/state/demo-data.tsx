import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';
import { getAgent } from '@/data/agents';
import { INITIAL_MEMORIES } from '@/data/memories';
import { INITIAL_NOTIFICATIONS } from '@/data/notifications';
import { translate, translateAll } from '@/i18n/translate';
import {
  SIMULATED_STEP_MS,
  advanceCommandRun,
  buildCommandRun,
} from '@/lib/command-simulation';
import { createId, truncate } from '@/lib/format';
import { useTaskEngine, type TaskExecutionOutcome } from '@/state/task-engine';
import type { AppNotification, CommandRun, MemoryItem, TaskRecord } from '@/types';

function cloneMemories(source: MemoryItem[]): MemoryItem[] {
  return source.map((memory) => ({ ...memory, tags: [...memory.tags] }));
}

function cloneNotifications(source: AppNotification[]): AppNotification[] {
  return source.map((notification) => ({ ...notification }));
}

interface DemoDataContextValue {
  /** Read-only view of the authoritative task store (owned by TaskEngine). */
  tasks: TaskRecord[];
  memories: MemoryItem[];
  notifications: AppNotification[];
  unreadCount: number;
  activeRun: CommandRun | null;
  commandHistory: CommandRun[];
  /**
   * P1-3A-9: what the automatic agent run did for the last Core task the
   * Command Center submitted. `null` in demo mode and before any submission,
   * so "nothing has run" is never rendered as an outcome.
   */
  lastExecution: TaskExecutionOutcome | null;
  runCommand: (prompt: string) => CommandRun | null;
  cancelActiveRun: () => void;
  toggleMemoryPin: (memoryId: string) => void;
  markNotificationRead: (notificationId: string) => void;
  markAllNotificationsRead: () => void;
  clearNotifications: () => void;
  resetDemoData: () => void;
}

const DemoDataContext = createContext<DemoDataContextValue | null>(null);

/**
 * Demo concerns that are not Task lifecycle: memories, notifications and the
 * simulated Command Center run.
 *
 * Task state is owned by `TaskEngineProvider`; this provider reads it and can
 * append simulated tasks to it. It never keeps a second task copy.
 */
export function DemoDataProvider({
  children,
  tasks,
  appendTask,
  backendKind = 'demo',
  createHostTask,
}: {
  children: ReactNode;
  tasks: TaskRecord[];
  appendTask: (task: TaskRecord) => void;
  /**
   * P0-7.1: the Command Center produces a purely local simulation. In core
   * mode that simulation has no counterpart in the Rust Host, so appending it
   * to the Task list would put a task on screen whose id the Host has never
   * heard of — opening it then fails with TASK_NOT_FOUND. The append is
   * therefore limited to demo mode.
   */
  backendKind?: 'demo' | 'core';
  /** P0-7.3: submit a confirmed plan to the active backend. */
  createHostTask?: (input: {
    title: string;
    description: string;
  }) => Promise<TaskExecutionOutcome | null>;
}) {
  const [memories, setMemories] = useState<MemoryItem[]>(() =>
    cloneMemories(INITIAL_MEMORIES),
  );
  const [notifications, setNotifications] = useState<AppNotification[]>(() =>
    cloneNotifications(INITIAL_NOTIFICATIONS),
  );
  const [activeRun, setActiveRun] = useState<CommandRun | null>(null);
  const [commandHistory, setCommandHistory] = useState<CommandRun[]>([]);
  /** P1-3A-9: outcome of the last Core task submitted from the Command Center. */
  const [lastExecution, setLastExecution] = useState<TaskExecutionOutcome | null>(null);
  const finalizedRuns = useRef<Set<string>>(new Set());

  /* Advance the local planning simulation one stage at a time. */
  useEffect(() => {
    if (!activeRun || activeRun.status !== 'running') return;
    const timer = window.setTimeout(() => {
      setActiveRun((current) => {
        if (!current || current.id !== activeRun.id || current.status !== 'running') {
          return current;
        }
        return advanceCommandRun(current);
      });
    }, SIMULATED_STEP_MS);
    return () => window.clearTimeout(timer);
  }, [activeRun]);

  /* Mirror history when a run completes or is stopped. */
  useEffect(() => {
    if (!activeRun) return;
    if (activeRun.status === 'running') return;
    setCommandHistory((current) => {
      const withoutRun = current.filter((run) => run.id !== activeRun.id);
      return [activeRun, ...withoutRun].slice(0, 4);
    });
  }, [activeRun]);

  /* A completed simulation appends an explicitly-labelled demo task. */
  useEffect(() => {
    if (!activeRun || activeRun.status !== 'ready') return;
    // P0-7.1: never fabricate a Task while the Host is the source of truth.
    if (backendKind === 'core') return;
    if (finalizedRuns.current.has(activeRun.id)) return;
    finalizedRuns.current.add(activeRun.id);

    const agent = getAgent(activeRun.agentId);
    const taskId = createId('task');
    const shortPrompt = truncate(
      activeRun.prompt.replace(/[。．.!?？！]+$/u, ''),
      110,
    );
    const shortTitle = {
      'zh-CN': truncate(activeRun.resultTitle['zh-CN'], 58),
      'en-US': truncate(activeRun.resultTitle['en-US'], 58),
    };
    const task: TaskRecord = {
      id: taskId,
      title: activeRun.resultTitle,
      description: translateAll('command.task.description', { prompt: shortPrompt }),
      agentId: activeRun.agentId,
      // P0-7.2: this Task is the *finished* record of a Command Center
      // simulation — its progress is 100 and every step is already `done`. It
      // used to be labelled `review`, which implied a human approval step that
      // does not exist for ordinary Tasks and made the list show a misleading
      // "needs review" badge. It is a completed simulation, so it is recorded
      // as one.
      status: 'completed',
      priority: 'medium',
      progress: 100,
      updatedAt: translateAll('common.justNow'),
      createdAt: translateAll('common.justNow'),
      dueLabel: translateAll('command.task.due'),
      origin: 'simulated',
      tags: [
        translateAll('command.task.tagCommandDemo'),
        translateAll('command.task.tagSimulated'),
      ],
      steps: activeRun.steps.map((step) => ({
        id: `cmd-${step.id}`,
        label: step.label,
        detail: step.detail,
        status: 'done' as const,
      })),
      output: translateAll('command.task.output'),
      scenario: 'success',
      createdAtMs: Date.now(),
      updatedAtMs: Date.now(),
      events: [],
    };

    const notificationTitle = translateAll('command.notification.title');
    // Demo runs use the static agents, but guard anyway: an unknown id must not
    // crash the demo data pipeline. The raw id is shown instead of a fake name.
    const agentName = agent
      ? agent.name
      : { 'zh-CN': activeRun.agentId, 'en-US': activeRun.agentId };
    const notificationBody = {
      'zh-CN': translate('zh-CN', 'command.notification.body', {
        agent: agentName['zh-CN'],
        title: shortTitle['zh-CN'],
      }),
      'en-US': translate('en-US', 'command.notification.body', {
        agent: agentName['en-US'],
        title: shortTitle['en-US'],
      }),
    };

    appendTask(task);
    setNotifications((current) => [
      {
        id: createId('note'),
        kind: 'task',
        title: notificationTitle,
        body: notificationBody,
        time: translateAll('common.justNow'),
        read: false,
      },
      ...current,
    ]);
  }, [activeRun, appendTask, backendKind]);

  const runCommand = useCallback(
    (prompt: string): CommandRun | null => {
      const trimmed = prompt.trim();
      if (!trimmed) return null;

      setActiveRun((current) => {
        if (!current || current.status !== 'running') return current;
        return { ...current, status: 'cancelled' };
      });

      const run = buildCommandRun(trimmed);
      setCommandHistory((current) =>
        [run, ...current.filter((item) => item.id !== run.id)].slice(0, 4),
      );
      setActiveRun(run);

      // P0-7.3: in `core` mode the Task must be created by the Rust Host, so it
      // enters the real execution queue and shows up in the Task list. The
      // local `run` above is only the immediate UI feedback for the narrative
      // steps; it is never mistaken for a Task.
      if (backendKind === 'core' && createHostTask) {
        // P1-3A-9: keep the outcome. A Task that was saved but never started must
        // not look like a Task the agents are working on.
        setLastExecution(null);
        void createHostTask({
          title: run.resultTitle['en-US'] || run.resultTitle['zh-CN'],
          description: trimmed,
        }).then((outcome) => setLastExecution(outcome));
      }

      return run;
    },
    [backendKind, createHostTask],
  );

  const cancelActiveRun = useCallback(() => {
    setActiveRun((current) =>
      current && current.status === 'running'
        ? { ...current, status: 'cancelled' }
        : current,
    );
  }, []);

  const toggleMemoryPin = useCallback((memoryId: string) => {
    setMemories((current) =>
      current.map((memory) =>
        memory.id === memoryId ? { ...memory, pinned: !memory.pinned } : memory,
      ),
    );
  }, []);

  const markNotificationRead = useCallback((notificationId: string) => {
    setNotifications((current) =>
      current.map((notification) =>
        notification.id === notificationId
          ? { ...notification, read: true }
          : notification,
      ),
    );
  }, []);

  const markAllNotificationsRead = useCallback(() => {
    setNotifications((current) =>
      current.map((notification) => ({ ...notification, read: true })),
    );
  }, []);

  const clearNotifications = useCallback(() => setNotifications([]), []);

  const resetDemoData = useCallback(() => {
    setMemories(cloneMemories(INITIAL_MEMORIES));
    setNotifications(cloneNotifications(INITIAL_NOTIFICATIONS));
    setActiveRun(null);
    setCommandHistory([]);
    finalizedRuns.current.clear();
  }, []);

  const unreadCount = notifications.filter((notification) => !notification.read).length;

  const value = useMemo<DemoDataContextValue>(
    () => ({
      tasks,
      memories,
      notifications,
      unreadCount,
      activeRun,
      commandHistory,
      lastExecution,
      runCommand,
      cancelActiveRun,
      toggleMemoryPin,
      markNotificationRead,
      markAllNotificationsRead,
      clearNotifications,
      resetDemoData,
    }),
    [
      tasks,
      memories,
      notifications,
      unreadCount,
      activeRun,
      commandHistory,
      lastExecution,
      runCommand,
      cancelActiveRun,
      toggleMemoryPin,
      markNotificationRead,
      markAllNotificationsRead,
      clearNotifications,
      resetDemoData,
    ],
  );

  return <DemoDataContext.Provider value={value}>{children}</DemoDataContext.Provider>;
}

export function useDemoData(): DemoDataContextValue {
  const context = useContext(DemoDataContext);
  if (!context) {
    throw new Error('useDemoData must be used inside DemoDataProvider');
  }
  return context;
}

/**
 * Reset both halves of the demo: Task lifecycle (TaskEngine) and the unrelated
 * demo concerns owned here.
 */
export function useResetDemo() {
  const demo = useDemoData();
  const engine = useTaskEngine();
  return useCallback(() => {
    engine.resetTasks();
    demo.resetDemoData();
  }, [demo, engine]);
}
