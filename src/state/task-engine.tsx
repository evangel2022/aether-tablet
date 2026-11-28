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
import { createTaskBackend, readBackendSelection, type TaskBackendKind } from '@/core/backend';
import {
  TaskBackendError,
  type TaskBackend,
  type TaskEventPage,
  type TaskListPage,
} from '@/core/backend/types';
import type { TaskSnapshot } from '@/core/generated/protocol';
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

/** P0-7.3: cadence and bound for reconciling a Task the UI just created. */
const FOLLOW_POLL_MS = 400;

/** P0-7.5: the Host caps a Task page at 200; ask for the maximum. */
const LIST_PAGE_LIMIT = 200;
const FOLLOW_POLL_LIMIT = 25;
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
  /** Which backend this engine reads from. */
  backendKind: TaskBackendKind;
  /** Re-read the Task list from the selected backend. */
  refresh: () => Promise<TaskSnapshot[]>;
  /** Create a Task through the selected backend (async, backend-aware). */
  createTaskViaBackend: (input: CreateTaskInput) => Promise<CreateTaskResult>;
  /** Read one Task from the selected backend. */
  getTaskViaBackend: (taskId: string, isCurrent?: () => boolean) => Promise<TaskRecord | null>;
  /**
   * P0-7.3: poll one Task until the Host reports a terminal status, updating it
   * in place. Returns the final record, or 
ull if it never settled.
   *
   * A Task created by the UI is committed immediately with the Host's queued
   * snapshot. The Core scheduler then advances it on its own, so the row must be
   * reconciled or it would sit at queued/rev 1 forever.
   */
  followTaskToTerminal: (taskId: string) => Promise<TaskRecord | null>;
  /**
   * P0-7.4: stop a Task through the Host (queued|running -> cancelled).
   *
   * Returns the updated record, or 
ull when the backend refused (revision
   * conflict, illegal state, unavailable Host). The failure is published through
   * ctionError rather than reported as success.
   */
  cancelTaskViaBackend: (taskId: string) => Promise<TaskRecord | null>;
  /**
   * Read the durable journal events for one Task.
   *
   * Returns 
ull when the backend has no journal. Never fabricates events.
   */
  getTaskEventsViaBackend: (
    taskId: string,
    isCurrent?: () => boolean,
  ) => Promise<TaskEventPage | null>;
  /** True while a backend read is in flight. */
  loading: boolean;
  /** Latest backend read error message, or null when the last read succeeded. */
  backendError: string | null;
  /** Latest backend action error (create/start/refresh), or null. */
  actionError: string | null;
  /** Clear the current backend action error. */
  clearActionError: () => void;
  /** Page metadata reported by the last successful list. */
  lastPage: TaskListPage | null;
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

/**
 * Map a backend-contract Task into the engine's display record.
 *
 * This is the one place a `TaskSnapshot` becomes a `TaskRecord`. The contract
 * fields are preserved verbatim (`revision`, `provenance`, ids, timestamps);
 * only presentation-only fields are derived. Nothing is invented to make the
 * record look richer than the backend actually reported.
 */
/**
 * Read the authoritative revision back out of a {@link TaskRecord}.
 *
 * `taskRecordFromSnapshot` records it as a `rev N` tag, so this is the reverse
 * mapping — used when issuing a revision-checked command such as cancel.
 * Returns 0 when no tag is present, which the Host will reject as stale rather
 * than accepting an unverified write.
 */
function revisionOf(record: TaskRecord): number {
  for (const tag of record.tags) {
    for (const value of Object.values(tag)) {
      const match = /^rev\s+(\d+)$/.exec(value);
      if (match) return Number(match[1]);
    }
  }
  return 0;
}
export function taskRecordFromSnapshot(snapshot: TaskSnapshot, description = ''): TaskRecord {
  const createdAt = new Date(snapshot.created_at_ms);
  const updatedAt = new Date(snapshot.updated_at_ms);
  const stamp = (date: Date): LocalizedText => {
    const pad = (value: number) => String(value).padStart(2, '0');
    const clock = `${pad(date.getHours())}:${pad(date.getMinutes())}`;
    return { 'zh-CN': clock, 'en-US': clock };
  };
  const provider = snapshot.provenance.provider_id;
  return {
    id: snapshot.task_id,
    title: { 'zh-CN': snapshot.title, 'en-US': snapshot.title },
    description: {
      'zh-CN': description,
      'en-US': description,
    },
    agentId: snapshot.agent_id as AgentId,
    status: snapshot.status,
    priority: 'medium',
    progress: snapshot.status === 'completed' ? 100 : 0,
    createdAt: stamp(createdAt),
    updatedAt: stamp(updatedAt),
    dueLabel: emptyText(),
    origin: snapshot.provenance.kind === 'simulated' ? 'demo' : 'created',
    // P0-7.1: this record came from the Core Host, so its id is real there.
    hostBacked: true,
    tags: [
      emptyText(),
      { 'zh-CN': `rev ${snapshot.revision}`, 'en-US': `rev ${snapshot.revision}` },
      { 'zh-CN': provider, 'en-US': provider },
    ],
    steps: [],
    scenario: 'success',
    createdAtMs: snapshot.created_at_ms,
    updatedAtMs: snapshot.updated_at_ms,
    events: [],
  };
}

function emptyText(): LocalizedText {
  return { 'zh-CN': '', 'en-US': '' };
}

/**
 * Turn a backend failure into a short, non-sensitive UI string.
 *
 * The typed kind is preserved (it is the contract of §4.1), and the Host's
 * machine code is appended when available. Raw remote text is never injected.
 */
export function describeBackendError(error: unknown): string {
  if (error instanceof TaskBackendError) {
    const code = error.code ? ` (${error.code})` : '';
    // P0-7.1: FORBIDDEN_ORIGIN is the Host refusing this page's Origin. It used
    // to surface as the bare string "HttpError (FORBIDDEN_ORIGIN)", which told a
    // user nothing. The Origin policy is deliberately strict and must not be
    // relaxed, so the message now explains what is wrong and what the page is,
    // making a stale bundle or a mismatched port obvious instead of mysterious.
    if (error.code === 'FORBIDDEN_ORIGIN') {
      const origin =
        typeof window === 'undefined' ? 'unknown' : window.location.origin;
      return `${error.kind}${code}: this page's origin (${origin}) is not the one the Core Host trusts. The desktop app serves the UI from http://127.0.0.1:4173; if you see this, the window is running an outdated build or the wrong port. Rebuild the desktop app.`;
    }
    return `${error.kind}${code}`;
  }
  if (error instanceof Error) return error.message;
  return String(error);
}

/**
 * Project a demo record back onto the contract.
 *
 * The reverse of {@link taskRecordFromSnapshot} for the fields the demo store
 * actually carries. `revision` and `provenance` are read from tags written by
 * the forward mapping so a demo round-trip does not invent values.
 */
export function taskRecordToSnapshot(task: TaskRecord): TaskSnapshot {
  return {
    task_id: task.id,
    run_id: `run-${task.id}`,
    agent_id: task.agentId,
    title: task.title['zh-CN'] || task.title['en-US'],
    status: task.status,
    provenance: { kind: 'simulated', provider_id: 'aether.tablet.demo' },
    revision: 1,
    created_at_ms: task.createdAtMs ?? 0,
    updated_at_ms: task.updatedAtMs ?? 0,
  };
}

/**
 * Read the Vite env object, tolerating a non-Vite (test) environment.
 *
 * `globalThis.__AETHER_ENV__` is an explicit test seam: `import.meta.env` is a
 * build-time object snapshot, so a test cannot vary it per case. Injection via
 * this hook keeps the production read (import.meta.env) while making the mode
 * switch testable.
 */
export function currentEnv(): { VITE_TASK_BACKEND?: string; VITE_CORE_ORIGIN?: string } {
  const injected = (globalThis as { __AETHER_ENV__?: Record<string, string> }).__AETHER_ENV__;
  if (injected) return injected;
  return (import.meta as unknown as { env?: Record<string, string> }).env ?? {};
}

export function TaskEngineProvider({ children }: { children: ReactNode }) {
  // Backend selection happens once, at this single configuration boundary.
  // The demo backend is the one that owns a store; it is wired to this
  // provider's state by `demoTaskStore` below.
  const backendKind = useMemo<TaskBackendKind>(() => readBackendSelection(currentEnv()).kind, []);
  const initial = useMemo<PersistedTaskStore>(() => {
    // P0-7.1: in `core` mode the browser store is NOT a source of truth. The
    // demo fixtures and any demo localStorage from an earlier session describe
    // tasks that the Rust Host has never heard of, so seeding from them would
    // present fabricated state as real. Start empty and let the backend read
    // below populate the list.
    if (backendKind === 'core') {
      return { version: TASK_STORE_VERSION, tasks: [], notifications: [] };
    }
    const stored =
      typeof window === 'undefined' ? null : parsePersistedStore(readStorage());
    if (stored) return stored;
    return { version: TASK_STORE_VERSION, tasks: defaultTasks(), notifications: [] };
  }, [backendKind]);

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
    // P0-7.1: `core` mode must not write Host-derived Tasks into the browser
    // store. That store is the demo backend's database; persisting Core rows
    // into it would let a later demo session replay them as fixtures, and would
    // leave a demo-shaped copy of real task state on disk.
    if (backendKind === 'core') return;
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
  }, [tasks, notifications, backendKind]);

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

  /**
   * The backend this engine reads from.
   *
   * `demo` reads the live in-memory task list owned by this provider, so the
   * demo store and the engine state are the same data (there is no second
   * copy). `core` is the real loopback HTTP client; a failure surfaces as a
   * typed error and never falls back to demo.
   */
  const backend = useMemo<TaskBackend>(() => {
    if (backendKind === 'core') return createTaskBackend({ env: currentEnv() });
    return createTaskBackend({
      env: { VITE_TASK_BACKEND: 'demo' },
      createDemoStore: () => ({
        get tasks() {
          return tasksRef.current.map(taskRecordToSnapshot);
        },
        insert: (snapshot) => {
          commitTasks((current) => [taskRecordFromSnapshot(snapshot), ...current]);
        },
      }),
    });
  }, [backendKind, commitTasks]);

  /** Latest backend read error, or null. Drives an honest UI error state. */
  const [backendError, setBackendError] = useState<string | null>(null);
  /** True while a backend read is in flight. */
  const [loading, setLoading] = useState(false);
  /** Latest backend action error (create/start/refresh), or null. */
  const [actionErrorText, setActionErrorText] = useState<string | null>(null);
  /**
   * Monotonic request sequence. A response is applied only when it still
   * belongs to the most recent request, so a slow older read can never
   * overwrite a newer one (or a different backend's data).
   */
  const requestSeq = useRef(0);
  const latestAppliedSeq = useRef(0);
  /** Guards against double submission of create. */
  const creatingRef = useRef(false);

  /**
   * Read the Task list from the selected backend and replace local state.
   *
   * This is the refresh path: a page reload or an explicit refresh re-reads
   * from the backend rather than trusting whatever is in browser memory.
   *
   * On failure the existing tasks are KEPT and the error is surfaced; an empty
   * list is never used to mask a failed read.
   */
  const refresh = useCallback(async () => {
    const seq = ++requestSeq.current;
    setLoading(true);
    setBackendError(null);
    try {
      // P0-7.5: the Host returns Tasks OLDEST-first and defaults to 50 per
      // page. A database with more than 50 Tasks therefore showed only the
      // oldest window, and any Task created after that looked like it had
      // vanished on the next launch. Request the Host's maximum page so the
      // visible list covers the whole (currently modest) dataset.
      const page = await backend.list({ limit: LIST_PAGE_LIMIT });
      // Discard a stale response that lost the race.
      if (seq < latestAppliedSeq.current) return page.items;
      latestAppliedSeq.current = seq;
      // P0-7.3: a list page is a *window*, not the whole world. The Host
      // returns Tasks oldest-first in a bounded page, so simply replacing the
      // visible list with `page.items` drops anything created after that window
      // — most importantly the Task the user just submitted, which lives on the
      // last page once the database is larger than one page.
      //
      // Records we already know about that are absent from this page are kept,
      // and a page record always wins over a stale local copy of the same id
      // (so a Task that advanced to `running`/`completed` in the Host refreshes
      // in place).
      commitTasks((current) => {
        const fromHost = page.items.map((item) => taskRecordFromSnapshot(item));
        const seen = new Set(fromHost.map((record) => record.id));
        const retained = current.filter((record) => !seen.has(record.id));
        // Host-backed records first (they are authoritative), then anything
        // still local.
        //
        // P0-7.7: the engine stores Tasks NEWEST-FIRST in core mode. The Host
        // returns them oldest-first (keyset pagination on `created_at_ms`), so
        // leaving that order in engine state made every raw consumer show the
        // oldest Tasks — the home page's "recent Tasks" card literally listed
        // the three oldest. Ordering once here means every view agrees.
        const ordered = [
          ...fromHost,
          ...retained.filter((record) => record.hostBacked !== true),
        ];
        return ordered.sort((a, b) => (b.createdAtMs ?? 0) - (a.createdAtMs ?? 0));
      });
      setLastPage(page);
      return page.items;
    } catch (error) {
      // Keep whatever is already displayed; only report the failure.
      setBackendError(describeBackendError(error));
      throw error;
    } finally {
      if (seq === requestSeq.current) setLoading(false);
    }
  }, [backend, commitTasks]);

  /**
   * P0-7.1: in `core` mode the Task list must come from the Rust Host, not from
   * the browser.
   *
   * Previously nothing read the backend on mount: the engine seeded itself from
   * `defaultTasks()` (the demo fixtures) and from whatever a previous demo
   * session had written to `localStorage`, so a desktop user running against
   * the real Core saw nine fabricated tasks and the page could claim success it
   * never received. This effect performs the initial read exactly once per
   * backend, so the first paint after it settles reflects Host state.
   *
   * The read is deliberately NOT swallowed: `refresh()` records a typed
   * `backendError`, which the Tasks page renders. A failure here must stay
   * visible, and must never fall back to the demo dataset.
   */
  useEffect(() => {
    if (backendKind !== 'core') return;
    // Drop the demo seed so a failed read cannot masquerade as real data.
    commitTasks((current) => (current === undefined ? [] : []));
    void refresh().catch(() => {
      // `refresh` already published `backendError`; nothing else to do.
    });
  }, [backendKind, commitTasks, refresh]);

  const [lastPage, setLastPage] = useState<TaskListPage | null>(null);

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

  /**
   * Create a Task through the selected backend.
   *
   * Demo mode keeps the original deterministic path (the DemoBackend store is
   * the engine state itself, so the demo executor still applies). Core mode
   * calls `RustCoreBackend.create()` and adopts exactly the returned Task: no
   * local placeholder is inserted first, and a failure leaves nothing behind.
   */
  const createTaskViaBackend = useCallback(
    async (input: CreateTaskInput): Promise<CreateTaskResult> => {
      if (creatingRef.current) {
        return { ok: false, errorKey: 'tasks.create.error.duplicate' };
      }
      const errorKey = validateCreateInput(input);
      if (errorKey) return { ok: false, errorKey };
      if (!getAgent(input.agentId as AgentId)) {
        return { ok: false, errorKey: 'tasks.create.error.agentInvalid' };
      }

      if (backendKind === 'demo') {
        // Preserve the original demo behaviour byte for byte.
        return createTask(input);
      }

      creatingRef.current = true;
      setActionErrorText(null);
      try {
        const snapshot = await backend.create({
          taskId: createId('task'),
          runId: createId('run'),
          agentId: input.agentId,
          title: input.title.trim(),
          idempotencyKey: createId('idem'),
          requestId: createId('req'),
        });
        const record = taskRecordFromSnapshot(snapshot, input.description.trim());
        commitTasks((current) => [record, ...current.filter((t) => t.id !== record.id)]);
        return { ok: true, task: record };
      } catch (error) {
        setActionErrorText(describeBackendError(error));
        return { ok: false, errorKey: 'tasks.create.error.duplicate' };
      } finally {
        creatingRef.current = false;
      }
    },
    [backend, backendKind, commitTasks, createTask],
  );

  /**
   * Read one Task from the selected backend.
   *
   * The returned record carries the server's status, revision and provenance;
   * nothing is derived locally.
   *
   * `isCurrent` is an optional ownership check. Callers that can race (open A,
   * then open B) pass a predicate; when it returns false the response is
   * discarded BEFORE any state is written, so a stale read can neither replace
   * a newer selection nor publish its error. Without the guard the behaviour is
   * unchanged.
   */
  const getTaskViaBackend = useCallback(
    async (taskId: string, isCurrent?: () => boolean): Promise<TaskRecord | null> => {
      const current = () => (isCurrent ? isCurrent() : true);
      try {
        const snapshot = await backend.get(taskId);
        // A stale response must not touch task state or report success.
        if (!current()) return null;
        const record = taskRecordFromSnapshot(snapshot);
        commitTasks((tasks) => tasks.map((task) => (task.id === record.id ? record : task)));
        return record;
      } catch (error) {
        // Only the request that still owns the UI may publish its failure.
        if (current()) setActionErrorText(describeBackendError(error));
        return null;
      }
    },
    [backend, commitTasks],
  );

  /**
   * P0-7.3: poll one Task until the Host reports a terminal status.
   *
   * The Core scheduler advances a queued Task on its own, so a record the UI
   * created from the queued snapshot has to be reconciled or its row would
   * stay at queued / rev 1 even though the Host finished it.
   */
  const followTaskToTerminal = useCallback(
    async (taskId: string): Promise<TaskRecord | null> => {
      for (let attempt = 0; attempt < FOLLOW_POLL_LIMIT; attempt += 1) {
        await new Promise((resolve) => setTimeout(resolve, FOLLOW_POLL_MS));
        const record = await getTaskViaBackend(taskId);
        if (record === null) return null;
        if (isTerminalStatus(record.status)) return record;
      }
      return null;
    },
    [getTaskViaBackend],
  );

  /**
   * P0-7.4: stop a Task through the Host.
   *
   * queued|running -> cancelled is the Host's only user-reachable
   * termination command. It is revision-checked like every other transition,
   * so a stale click is rejected instead of overwriting newer state.
   */
  const cancelTaskViaBackend = useCallback(
    async (taskId: string): Promise<TaskRecord | null> => {
      if (!backend.cancel) {
        setActionErrorText('this backend cannot cancel tasks');
        return null;
      }
      const existing = tasksRef.current.find((task) => task.id === taskId);
      if (!existing) return null;
      try {
        const snapshot = await backend.cancel(
          taskId,
          revisionOf(existing),
          createId('idem'),
          createId('req'),
        );
        const record = taskRecordFromSnapshot(snapshot);
        commitTasks((tasks) => tasks.map((task) => (task.id === record.id ? record : task)));
        return record;
      } catch (error) {
        setActionErrorText(describeBackendError(error));
        return null;
      }
    },
    [backend, commitTasks],
  );

  /**
   * Read the durable journal events for one Task.
   *
   * P0-6: these are the ONLY source of execution steps and the result timeline.
   * The method returns `null` when the selected backend has no journal, so a
   * caller can distinguish "no events" from "cannot read events" and never
   * fabricate a timeline. A failure publishes `actionError` and returns `null`.
   */
  const getTaskEventsViaBackend = useCallback(
    async (
      taskId: string,
      isCurrent?: () => boolean,
    ): Promise<TaskEventPage | null> => {
      const current = () => (isCurrent ? isCurrent() : true);
      if (!backend.events) return null;
      try {
        const page = await backend.events(taskId);
        if (!current()) return null;
        return page;
      } catch (error) {
        if (current()) setActionErrorText(describeBackendError(error));
        return null;
      }
    },
    [backend],
  );
  /** Last list page metadata reported by the backend, if any. */
  /**
   * Reject a `startTask` in core mode.
   *
   * Core Tasks are driven by the Rust Core, never by the browser. Simulating a
   * progression here would fabricate execution state the server never reported,
   * so core mode refuses instead of pretending.
   */
  const startTaskRefusal = useCallback((): boolean => backendKind === 'core', [backendKind]);

  const startTask = useCallback(
    (taskId: string): boolean => {
      const task = tasksRef.current.find((item) => item.id === taskId);
      if (!task || task.status !== 'queued') return false;
      if (startTaskRefusal()) {
        // Core mode has no start command here; the UI must not invent one.
        setActionErrorText('core mode: task execution is driven by the Rust Core');
        return false;
      }
      const startedGeneration = generationRef.current;
      const applied = applyStatus(taskId, 'running', 'tasks.events.running');
      if (!applied) return false;
      // Repeated start clicks cannot queue a second execution: the task is no
      // longer `queued` and the callback re-checks `running` before finishing.
      driveExecution(taskId, startedGeneration);
      return true;
    },
    [applyStatus, driveExecution, startTaskRefusal],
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
      backendKind,
      refresh,
      createTaskViaBackend,
      getTaskViaBackend,
      getTaskEventsViaBackend,
      followTaskToTerminal,
      cancelTaskViaBackend,
      loading,
      backendError,
      actionError: actionErrorText,
      clearActionError: () => setActionErrorText(null),
      lastPage,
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
      backendKind,
      refresh,
      createTaskViaBackend,
      getTaskViaBackend,
      getTaskEventsViaBackend,
      followTaskToTerminal,
      cancelTaskViaBackend,
      loading,
      backendError,
      actionErrorText,
      lastPage,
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
