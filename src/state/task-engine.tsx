/**
 * Demo task lifecycle engine (CP1-B).
 *
 * This is the single authoritative frontend Task store. It implements the
 * unified six-state TaskStatus, the deterministic demo executor and versioned
 * local persistence.
 *
 * This is a browser simulation. No AI model, agent runtime, network request or
 * real filesystem access happens here.
 */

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
import { INITIAL_TASKS } from '@/data/tasks';
import { createId } from '@/lib/format';
import { translateAll } from '@/i18n/translate';
import type {
  AgentId,
  LocalizedText,
  TaskExecutionEvent,
  TaskRecord,
  TaskScenario,
  TaskStatus,
} from '@/types';

/* -------------------------------------------------------------------------- */
/*  Constants                                                                 */
/* -------------------------------------------------------------------------- */

export const TASK_STORE_VERSION = 1;
const STORAGE_KEY = 'aether.demo.tasks.v1';

/** Delay between simulated lifecycle steps. Deterministic, not random. */
export const DEMO_STEP_MS = 900;

/** Terminal states never transition again. */
const TERMINAL: ReadonlySet<TaskStatus> = new Set<TaskStatus>([
  'completed',
  'cancelled',
  'failed',
]);

/** Allowed demo transitions, mirroring the Core's transition matrix. */
const ALLOWED_TRANSITIONS: Readonly<Record<TaskStatus, readonly TaskStatus[]>> = {
  queued: ['running', 'cancelled'],
  running: ['review', 'completed', 'failed', 'cancelled'],
  review: ['running', 'completed', 'failed', 'cancelled'],
  completed: [],
  cancelled: [],
  failed: [],
};

const ALL_STATUSES: readonly TaskStatus[] = [
  'queued',
  'running',
  'review',
  'completed',
  'cancelled',
  'failed',
];

/* -------------------------------------------------------------------------- */
/*  Pure transition + validation helpers (unit-testable)                      */
/* -------------------------------------------------------------------------- */

export function isTerminalStatus(status: TaskStatus): boolean {
  return TERMINAL.has(status);
}

export function canTransition(from: TaskStatus, to: TaskStatus): boolean {
  return ALLOWED_TRANSITIONS[from].includes(to);
}

export const TASK_SCENARIOS: readonly TaskScenario[] = [
  'success',
  'failure',
  'timeout',
];

export const TASK_STATUSES: readonly TaskStatus[] = ALL_STATUSES;

export type CreateTaskInput = {
  title: string;
  description: string;
  agentId: string;
  scenario: TaskScenario;
};

export type CreateTaskResult =
  | { ok: true; task: TaskRecord }
  | { ok: false; errorKey: CreateTaskErrorKey };

export type CreateTaskErrorKey =
  | 'tasks.create.error.titleRequired'
  | 'tasks.create.error.titleTooLong'
  | 'tasks.create.error.agentRequired'
  | 'tasks.create.error.agentInvalid'
  | 'tasks.create.error.duplicate';

export const TASK_TITLE_MAX = 120;

/** Validate creation input without touching state. */
export function validateCreateInput(input: CreateTaskInput): CreateTaskErrorKey | null {
  const title = input.title.trim();
  if (!title) return 'tasks.create.error.titleRequired';
  if (title.length > TASK_TITLE_MAX) return 'tasks.create.error.titleTooLong';
  const agentId = input.agentId.trim();
  if (!agentId) return 'tasks.create.error.agentRequired';
  if (!getAgent(agentId as AgentId)) return 'tasks.create.error.agentInvalid';
  return null;
}

/* -------------------------------------------------------------------------- */
/*  Persistence                                                               */
/* -------------------------------------------------------------------------- */

export interface PersistedTaskStore {
  version: number;
  tasks: TaskRecord[];
  notifications: PersistedNotification[];
}

export interface PersistedNotification {
  id: string;
  kind: 'task';
  title: LocalizedText;
  body: LocalizedText;
  time: LocalizedText;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function isLocalizedText(value: unknown): value is LocalizedText {
  return (
    isRecord(value) &&
    typeof value['zh-CN'] === 'string' &&
    typeof value['en-US'] === 'string'
  );
}

function isTaskStatus(value: unknown): value is TaskStatus {
  return typeof value === 'string' && (ALL_STATUSES as readonly string[]).includes(value);
}

function isScenario(value: unknown): value is TaskScenario {
  return typeof value === 'string' && (TASK_SCENARIOS as readonly string[]).includes(value);
}

function parseTask(value: unknown): TaskRecord | null {
  if (!isRecord(value)) return null;
  if (typeof value.id !== 'string' || !value.id) return null;
  if (!isLocalizedText(value.title) || !isLocalizedText(value.description)) return null;
  if (typeof value.agentId !== 'string' || !value.agentId) return null;
  if (!isTaskStatus(value.status)) return null;
  if (typeof value.priority !== 'string') return null;
  const events: TaskExecutionEvent[] = [];
  if (Array.isArray(value.events)) {
    for (const raw of value.events) {
      if (!isRecord(raw)) continue;
      if (typeof raw.id !== 'string') continue;
      if (raw.kind !== 'status' && raw.kind !== 'log') continue;
      const status = isTaskStatus(raw.status) ? raw.status : undefined;
      const message = isLocalizedText(raw.message) ? raw.message : undefined;
      events.push({
        id: raw.id,
        kind: raw.kind,
        status,
        message,
        atMs: typeof raw.atMs === 'number' ? raw.atMs : 0,
      });
    }
  }
  return {
    ...(value as unknown as TaskRecord),
    events,
    scenario: isScenario(value.scenario) ? value.scenario : undefined,
  };
}

/**
 * Parse persisted demo state. Returns `null` for malformed JSON, an unsupported
 * version, or a structurally invalid payload so the caller can fall back to the
 * deterministic default dataset.
 */
export function parsePersistedStore(raw: string | null): PersistedTaskStore | null {
  if (!raw) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!isRecord(parsed)) return null;
  if (parsed.version !== TASK_STORE_VERSION) return null;
  if (!Array.isArray(parsed.tasks)) return null;
  const tasks: TaskRecord[] = [];
  for (const entry of parsed.tasks) {
    const task = parseTask(entry);
    if (task) tasks.push(task);
  }
  const notifications: PersistedNotification[] = [];
  if (Array.isArray(parsed.notifications)) {
    for (const entry of parsed.notifications) {
      if (!isRecord(entry)) continue;
      if (typeof entry.id !== 'string') continue;
      if (!isLocalizedText(entry.title) || !isLocalizedText(entry.body)) continue;
      if (!isLocalizedText(entry.time)) continue;
      notifications.push({
        id: entry.id,
        kind: 'task',
        title: entry.title,
        body: entry.body,
        time: entry.time,
      });
    }
  }
  return { version: TASK_STORE_VERSION, tasks, notifications };
}

/* -------------------------------------------------------------------------- */
/*  Default dataset                                                           */
/* -------------------------------------------------------------------------- */

export function defaultTasks(): TaskRecord[] {
  return INITIAL_TASKS.map((task: TaskRecord) => ({
    ...task,
    tags: [...task.tags],
    steps: task.steps.map((step: TaskRecord['steps'][number]) => ({ ...step })),
    events: [],
    createdAtMs: 0,
    updatedAtMs: 0,
  }));
}

/* -------------------------------------------------------------------------- */
/*  Engine                                                                    */
/* -------------------------------------------------------------------------- */

export interface TaskEngineValue {
  tasks: TaskRecord[];
  notifications: PersistedNotification[];
  /** Monotonic demo session generation; reset increments it. */
  generation: number;
  createTask: (input: CreateTaskInput) => CreateTaskResult;
  startTask: (taskId: string) => boolean;
  cancelTask: (taskId: string) => boolean;
  getTask: (taskId: string) => TaskRecord | undefined;
  listTasks: () => TaskRecord[];
  appendTask: (task: TaskRecord) => void;
  resetTasks: () => void;
  /** True while any task is `running` (drives loading affordances). */
  anyRunning: boolean;
  dismissNotification: (id: string) => void;
  clearNotifications: () => void;
}

const TaskEngineContext = createContext<TaskEngineValue | null>(null);

function scenarioFor(task: TaskRecord): TaskScenario {
  return task.scenario ?? 'success';
}

/** Events that a scenario produces after `running`. */
function terminalFor(scenario: TaskScenario): {
  status: TaskStatus;
  eventKey:
    | 'tasks.events.completed'
    | 'tasks.events.failed'
    | 'tasks.events.timeout';
  reasonKey?: 'tasks.reason.failed' | 'tasks.reason.timeout';
} {
  switch (scenario) {
    case 'failure':
      return {
        status: 'failed',
        eventKey: 'tasks.events.failed',
        reasonKey: 'tasks.reason.failed',
      };
    case 'timeout':
      return {
        status: 'failed',
        eventKey: 'tasks.events.timeout',
        reasonKey: 'tasks.reason.timeout',
      };
    case 'success':
    default:
      return { status: 'completed', eventKey: 'tasks.events.completed' };
  }
}

export function TaskEngineProvider({ children }: { children: ReactNode }) {
  const initial = useMemo<PersistedTaskStore>(() => {
    const stored =
      typeof window === 'undefined' ? null : parsePersistedStore(readStorage());
    if (stored) return stored;
    return { version: TASK_STORE_VERSION, tasks: defaultTasks(), notifications: [] };
  }, []);

  const [tasks, setTasks] = useState<TaskRecord[]>(initial.tasks);
  const [notifications, setNotifications] = useState<PersistedNotification[]>(
    initial.notifications,
  );
  const [generation, setGeneration] = useState(0);
  const timers = useRef<Set<number>>(new Set());
  const creating = useRef(false);

  /* Persist on every change. Runtime-only handles are never persisted. */
  useEffect(() => {
    if (typeof window === 'undefined') return;
    try {
      const payload: PersistedTaskStore = {
        version: TASK_STORE_VERSION,
        tasks,
        notifications,
      };
      window.localStorage.setItem(STORAGE_KEY, JSON.stringify(payload));
    } catch {
      // Storage can be unavailable; the demo still works in memory.
    }
  }, [tasks, notifications]);

  /* Clear every pending simulated callback on unmount. */
  useEffect(
    () => () => {
      for (const handle of timers.current) window.clearTimeout(handle);
      timers.current.clear();
    },
    [],
  );

  const clearTimers = useCallback(() => {
    for (const handle of timers.current) window.clearTimeout(handle);
    timers.current.clear();
  }, []);

  /**
   * Schedule one simulated step. The callback is bound to the generation it was
   * created in, so a reset invalidates it.
   */
  const schedule = useCallback(
    (generationAtSchedule: number, delayMs: number, run: () => void) => {
      const handle = window.setTimeout(() => {
        timers.current.delete(handle);
        if (generationRef.current !== generationAtSchedule) return;
        run();
      }, delayMs);
      timers.current.add(handle);
    },
    [],
  );

  const generationRef = useRef(0);
  generationRef.current = generation;

  const tasksRef = useRef(tasks);
  tasksRef.current = tasks;

  /**
   * Authoritative write. Updates the ref synchronously so sequential calls in
   * the same React batch (create then start) observe the latest state.
   */
  const commitTasks = useCallback(
    (updater: (current: TaskRecord[]) => TaskRecord[]) => {
      const next = updater(tasksRef.current);
      tasksRef.current = next;
      setTasks(next);
    },
    [],
  );

  const appendEvent = useCallback(
    (
      task: TaskRecord,
      entry: Omit<TaskExecutionEvent, 'id' | 'atMs'>,
      nowMs: number,
    ): TaskRecord => ({
      ...task,
      events: [
        ...(task.events ?? []),
        { ...entry, id: createId('evt'), atMs: nowMs },
      ],
      updatedAtMs: nowMs,
      updatedAt: translateAll('common.justNow'),
    }),
    [],
  );

  const pushNotification = useCallback((task: TaskRecord, bodyKey: 'tasks.events.completed' | 'tasks.events.failed' | 'tasks.events.timeout' | 'tasks.events.cancelled') => {
    setNotifications((current) => [
      {
        id: createId('note'),
        kind: 'task',
        title: task.title,
        body: translateAll(bodyKey),
        time: translateAll('common.justNow'),
      },
      ...current,
    ]);
  }, []);

  const applyStatus = useCallback(
    (taskId: string, next: TaskStatus, eventKey: Parameters<typeof appendEvent>[1] extends never ? never : 'tasks.events.queued' | 'tasks.events.running' | 'tasks.events.review' | 'tasks.events.completed' | 'tasks.events.failed' | 'tasks.events.cancelled' | 'tasks.events.timeout', reasonKey?: 'tasks.reason.failed' | 'tasks.reason.timeout') => {
      const nowMs = Date.now();
      let applied = false;
      commitTasks((current) =>
        current.map((task) => {
          if (task.id !== taskId) return task;
          if (!canTransition(task.status, next)) return task;
          applied = true;
          let updated = appendEvent(
            { ...task, status: next },
            { kind: 'status', status: next, message: translateAll(eventKey) },
            nowMs,
          );
          if (reasonKey) {
            updated = {
              ...updated,
              failureReason: translateAll(reasonKey),
              progress: 100,
            };
          }
          if (next === 'completed') {
            updated = {
              ...updated,
              progress: 100,
              output: updated.output ?? translateAll('tasks.events.completed'),
            };
          }
          if (next === 'running') updated = { ...updated, progress: 55 };
          if (next === 'review') updated = { ...updated, progress: 90 };
          return updated;
        }),
      );
      return applied;
    },
    [appendEvent, commitTasks],
  );

  /** Drive one task from `running` to its deterministic terminal outcome. */
  const driveExecution = useCallback(
    (taskId: string, generationAtSchedule: number) => {
      schedule(generationAtSchedule, DEMO_STEP_MS, () => {
        const task = tasksRef.current.find((item) => item.id === taskId);
        if (!task || task.status !== 'running') return;
        const terminal = terminalFor(scenarioFor(task));
        if (terminal.status === 'completed') {
          applyStatus(taskId, 'completed', terminal.eventKey);
        } else {
          applyStatus(taskId, 'failed', terminal.eventKey, terminal.reasonKey);
        }
        const finished = tasksRef.current.find((item) => item.id === taskId);
        if (finished) {
          pushNotification(finished, terminal.eventKey);
        }
      });
    },
    [applyStatus, pushNotification, schedule],
  );


  const createTask = useCallback((input: CreateTaskInput): CreateTaskResult => {
    if (creating.current) {
      return { ok: false, errorKey: 'tasks.create.error.duplicate' };
    }
    const errorKey = validateCreateInput(input);
    if (errorKey) return { ok: false, errorKey };
    creating.current = true;
    try {
      const agent = getAgent(input.agentId as AgentId);
      if (!agent) return { ok: false, errorKey: 'tasks.create.error.agentInvalid' };
      const nowMs = Date.now();
      const title = input.title.trim();
      const description = input.description.trim();
      const task: TaskRecord = {
        id: createId('task'),
        title: { 'zh-CN': title, 'en-US': title },
        description: { 'zh-CN': description, 'en-US': description },
        agentId: input.agentId as AgentId,
        status: 'queued',
        priority: 'medium',
        progress: 0,
        updatedAt: translateAll('common.justNow'),
        createdAt: translateAll('common.justNow'),
        dueLabel: translateAll('tasks.create.action'),
        origin: 'created',
        tags: [translateAll('tasks.origin.demoTask')],
        steps: [
          {
            id: createId('step'),
            label: translateAll('tasks.events.queued'),
            detail: translateAll('tasks.events.queued'),
            status: 'done',
          },
          {
            id: createId('step'),
            label: translateAll('tasks.events.running'),
            detail: translateAll('tasks.events.running'),
            status: 'pending',
          },
        ],
        scenario: input.scenario,
        createdAtMs: nowMs,
        updatedAtMs: nowMs,
        events: [
          {
            id: createId('evt'),
            kind: 'status',
            status: 'queued',
            message: translateAll('tasks.events.queued'),
            atMs: nowMs,
          },
        ],
      };
      commitTasks((current) => [task, ...current]);
      return { ok: true, task };
    } finally {
      creating.current = false;
    }
  }, [commitTasks]);

  const startTask = useCallback(
    (taskId: string): boolean => {
      const task = tasksRef.current.find((item) => item.id === taskId);
      if (!task || task.status !== 'queued') return false;
      const startedGeneration = generationRef.current;
      const applied = applyStatus(taskId, 'running', 'tasks.events.running');
      if (!applied) return false;
      // Repeated start clicks cannot queue a second execution: the task is no
      // longer `queued` and the callback re-checks `running` before finishing.
      driveExecution(taskId, startedGeneration);
      return true;
    },
    [applyStatus, driveExecution],
  );

  const cancelTask = useCallback(
    (taskId: string): boolean => {
      const task = tasksRef.current.find((item) => item.id === taskId);
      if (!task || isTerminalStatus(task.status)) return false;
      const applied = applyStatus(taskId, 'cancelled', 'tasks.events.cancelled');
      if (applied) {
        const cancelled = tasksRef.current.find((item) => item.id === taskId);
        if (cancelled) pushNotification(cancelled, 'tasks.events.cancelled');
      }
      return applied;
    },
    [applyStatus, pushNotification],
  );

  const resetTasks = useCallback(() => {
    clearTimers();
    setGeneration((current) => {
      const nextGeneration = current + 1;
      generationRef.current = nextGeneration;
      return nextGeneration;
    });
    commitTasks(() => defaultTasks());
    setNotifications([]);
  }, [clearTimers, commitTasks]);

  const appendTask = useCallback(
    (task: TaskRecord) => {
      commitTasks((current) => [task, ...current]);
    },
    [commitTasks],
  );

  const getTask = useCallback(
    (taskId: string) => tasksRef.current.find((task) => task.id === taskId),
    [],
  );

  const listTasks = useCallback(() => tasksRef.current, []);

  const dismissNotification = useCallback((id: string) => {
    setNotifications((current) => current.filter((item) => item.id !== id));
  }, []);

  const clearNotifications = useCallback(() => setNotifications([]), []);

  const anyRunning = tasks.some((task) => task.status === 'running');

  const value = useMemo<TaskEngineValue>(
    () => ({
      tasks,
      notifications,
      generation,
      anyRunning,
      createTask,
      startTask,
      cancelTask,
      appendTask,
      getTask,
      listTasks,
      resetTasks,
      dismissNotification,
      clearNotifications,
    }),
    [
      tasks,
      notifications,
      generation,
      anyRunning,
      createTask,
      startTask,
      cancelTask,
      appendTask,
      getTask,
      listTasks,
      resetTasks,
      dismissNotification,
      clearNotifications,
    ],
  );

  return <TaskEngineContext.Provider value={value}>{children}</TaskEngineContext.Provider>;
}

function readStorage(): string | null {
  try {
    return window.localStorage.getItem(STORAGE_KEY);
  } catch {
    return null;
  }
}

export function useTaskEngine(): TaskEngineValue {
  const context = useContext(TaskEngineContext);
  if (!context) {
    throw new Error('useTaskEngine must be used inside TaskEngineProvider');
  }
  return context;
}
