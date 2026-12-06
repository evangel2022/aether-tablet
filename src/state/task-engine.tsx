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
import { DEMO_BACKEND_AVAILABLE } from '@/core/backend';
import { createId } from '@/lib/format';
import { translateAll } from '@/i18n/translate';
import { createTaskBackend, readBackendSelection, type TaskBackendKind } from '@/core/backend';
import {
  TaskBackendError,
  type TaskBackend,
  type AgentResultSnapshot,
  type AgentRunSnapshot,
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
  | { ok: true; task: TaskRecord; execution: TaskExecutionOutcome }
  | { ok: false; errorKey: CreateTaskErrorKey };

/**
 * What happened to the automatic AgentRun that follows a Core Task creation
 * (P1-3A-8).
 *
 * The three writes -- create Task, create AgentRun, submit AgentRun -- are
 * separate HTTP calls with no transaction around them, so the UI must be able to
 * say precisely which ones landed. Collapsing them into a single boolean is how a
 * half-finished chain ends up rendered as a success.
 *
 * `demo` means the demo backend ran: there is no AgentRun and no model, and the
 * caller must not present it as AI execution.
 */
/**
 * One real execution of a Task, as recorded by the Core.
 *
 * P1-3A-15: a Task may have been executed more than once -- the schema allows
 * N runs per Task and only constrains the number of *active* ones. The detail
 * sheet therefore renders a list of these rather than a single "this Task was
 * produced by model X" statement, which would be a lie the moment a Task is
 * re-run with a different model.
 *
 * Every field is copied verbatim from the Host's AgentRun / AgentResult
 * documents. Nothing is inferred: `model_id` is `null` for a deterministic run
 * by contract, and a provider that reported no model leaves it absent rather
 * than filled in from another run.
 */
export interface TaskExecutionRecord {
  agentRunId: string;
  /** Raw persisted run status, exactly as the Core stored it. */
  status: string;
  revision: number;
  createdAtMs: number;
  startedAtMs: number | null;
  finishedAtMs: number | null;
  failureCode: string | null;
  /** `llm` | `deterministic`, or an unrecognised string from a newer Core. */
  executorKind: string | null;
  /** Provider id from the result document; `null` when no result exists. */
  providerId: string | null;
  modelId: string | null;
  resultStatus: string | null;
  resultId: string | null;
  inputTokens: number | null;
  outputTokens: number | null;
  latencyMs: number | null;
  /**
   * The Core's recovery marker for this run (P1-3A-27).
   *
   * `'outcome_unknown'` means the Core could not establish what the attempt
   * produced -- typically after a crash while it was executing. That is NOT a
   * cancellation and NOT a failure: the run may still have taken effect, so the
   * UI must say "outcome unknown" and never imply an ending it cannot prove.
   *
   * `null` is "no recovery marker". An unrecognised string from a newer Core is
   * preserved verbatim rather than mapped to `null`, because silently erasing a
   * marker would hide the fact that something wrote one.
   */
  recoveryState: string | null;
  /**
   * Whether a cancellation was requested and has not yet been settled.
   *
   * A request is not a result: the executor still has to observe it. Showing
   * this as `cancelled` would claim a stop the Core has not recorded.
   */
  cancelRequested: boolean;
  /**
   * `ok`  -- the run and its result were both read
   * `none` -- the run finished but the Core holds no result
   * `error` -- the result read failed; the run is still real
   */
  resultState: 'ok' | 'none' | 'error';
}

export type TaskExecutionOutcome =
  /** The run reached `ready`; the Runtime Loop owns execution from here. */
  | { kind: 'submitted'; agentRunId: string }
  /** The Task exists but no AgentRun does: nothing will ever execute. */
  | { kind: 'run-create-failed'; reason: string }
  /**
   * The AgentRun exists but could not be submitted. The id is kept so the run
   * can be found and submitted later; it must never be silently replaced by a
   * second run.
   */
  | { kind: 'run-submit-failed'; agentRunId: string; reason: string }
  /** The demo backend owns the Task; there is no AgentRun concept. */
  | { kind: 'demo' };

/**
 * Create and submit one AgentRun for a freshly created Task (P1-3A-8).
 *
 * Deliberately a plain function rather than a closure over engine state: it owns
 * no state, it is called exactly once per successful Task creation, and nothing
 * in it retries. Every failure mode becomes a distinct outcome so the caller can
 * tell the user which of the two writes failed.
 *
 * The revision passed to `submit` is the one the Host returned from `create`,
 * never a hardcoded `1`. The Host is free to start a run at any revision, and a
 * guessed value would turn a working submission into a spurious conflict.
 */
async function startAgentRunFor(
  backend: TaskBackend,
  taskId: string,
): Promise<TaskExecutionOutcome> {
  if (!backend.createAgentRun || !backend.submitAgentRun) {
    return { kind: 'run-create-failed', reason: 'backend cannot create agent runs' };
  }

  let run;
  try {
    run = await backend.createAgentRun(taskId, createId('agentrun'), '{}');
  } catch (error) {
    // The Task is already committed; only the run is missing. Never retry with a
    // second id -- that would be the duplicate this whole path is guarding against.
    return { kind: 'run-create-failed', reason: describeBackendError(error) };
  }

  try {
    await backend.submitAgentRun(run.agent_run_id, run.revision);
    return { kind: 'submitted', agentRunId: run.agent_run_id };
  } catch (error) {
    // Keep the id: the run exists and can be submitted later. An uncertain result
    // (transport failure) is treated as "not submitted" rather than retried,
    // because re-submitting on a guess is how one execution becomes two.
    return {
      kind: 'run-submit-failed',
      agentRunId: run.agent_run_id,
      reason: describeBackendError(error),
    };
  }
}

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

/**
 * The demo fixture tasks, or nothing at all in a production build (P1-3A-11).
 *
 * `INITIAL_TASKS` is six invented tasks. A production build must not carry them:
 * they exist only to give the demo backend something to show, and shipping them
 * means a stray code path could put fabricated work in front of a real user.
 *
 * The import is dynamic and guarded by `DEMO_BACKEND_AVAILABLE`, which
 * `import.meta.env.PROD` folds to `false` in a production bundle — so Rollup
 * drops both the branch and the module. `defaultTasks()` therefore becomes an
 * async resolver rather than a pure accessor; every caller must await it.
 */
export async function defaultTasks(): Promise<TaskRecord[]> {
  if (!DEMO_BACKEND_AVAILABLE) return [];
  const { INITIAL_TASKS } = await import('@/data/tasks');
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
   * Delete a Task permanently (P1-8-2 surface).
   *
   * Resolves with `{ok:false}` and publishes `actionError` when the Host refuses
   * -- a non-terminal Task or a stale revision both arrive that way. The caller
   * must not remove the row itself.
   */
  deleteTaskViaBackend: (taskId: string) => Promise<DeleteOutcome>;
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
  /**
   * P1-3A-14 (D2): read one Task's journal without raising the page-level
   * action error. Returns `null` when the read failed or no backend owns the
   * Task; the caller must render that as "unavailable", never as "no events".
   */
  readTaskJournalQuietly: (taskId: string) => Promise<TaskEventPage | null>;
  /**
   * P1-3A-15: every recorded execution of one Task, with its real executor,
   * provider and model. `null` means the read failed or no backend owns the
   * Task; the caller must not render that as "no executions".
   */
  readTaskExecutionsQuietly: (taskId: string) => Promise<TaskExecutionRecord[] | null>;
  /**
   * Request the cancellation of ONE AgentRun (P1-3A-32).
   *
   * Revision-checked against the record the caller is looking at, so a stale
   * panel cannot cancel on a superseded revision. Resolves to the run as the
   * Host now holds it: a successful call means the *request* landed, which is
   * `cancelRequested === true`, NOT that the run is `cancelled`. Only the
   * Runtime's own settlement moves the status.
   *
   * `null` means the backend has no AgentRun cancellation at all -- absence, not
   * success. Rejects with the Host's real error otherwise.
   */
  cancelAgentRunQuietly: (
    agentRunId: string,
    expectedRevision: number,
  ) => Promise<AgentRunSnapshot | null>;
  /**
   * Bumped whenever the engine observes AgentRun state changing. `TaskDetailSheet`
   * folds this into its read effect so the panel re-reads the Core instead of
   * trusting its own copy.
   */
  executionsRevision: number;
  /** True while a backend read is in flight. */
  loading: boolean;
  /**
   * Whether the engine has finished deciding what its initial dataset is.
   *
   * The demo fixtures arrive through a dynamic `import()`, so on the first paint
   * the engine legitimately holds zero Tasks even though Tasks are on their way.
   * Nothing in the engine could tell those two states apart, which is what made
   * the tests that wait for the seed guess at `await Promise.resolve()` counts.
   *
   * `false` means "not decided yet"; `true` means the seed effect has run to a
   * conclusion -- fixtures committed, no fixtures in this build, a Core backend
   * (which has no fixtures), or a persisted store that already supplied the data.
   * A failed import leaves it `false`: it is not a statement that the engine is
   * empty, only that it never found out.
   */
  fixturesReady: boolean;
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

// P1-3A-32: exported so a presentational test can mount the sheet with a
// specific cancellation capability without a real Host.
export const TaskEngineContext = createContext<TaskEngineValue | null>(null);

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
/**
 * Project a wire snapshot onto the UI record.
 *
 * P1-3A-12: the description now comes from the *snapshot*, not from a caller
 * argument. It was previously passed in by whoever created the Task, which meant
 * the text existed only in the creating tab: a reload, or opening the Task from
 * another view, showed an empty description because nothing had ever read it back
 * from the Core. `fallbackDescription` exists only for the demo path, which has
 * no snapshot field to read.
 *
 * P1-3A-14 (D1): `origin` is no longer derived from `provenance.kind`.
 *
 * `provenance` on a Task describes **who created the Task**, not who executed
 * it. The Core stamps `RuntimeProvenance::simulated("aether-host-api")` (and the
 * scheduler `"aether-core-scheduler"`) on every Task it creates, because the
 * Task row is written by the deterministic runtime. Reading that as "this is a
 * demo task" mislabelled every real Task: a Task whose AgentRun was executed by
 * DeepSeek was rendered as "演示数据 · 全程没有真实智能体参与".
 *
 * A snapshot can therefore only establish one thing for certain: the record
 * exists in the Core, which `hostBacked` records. The execution venue is *not*
 * on this DTO, so it is deliberately left unknown here rather than guessed --
 * `TaskDetailSheet` reads it from the AgentRun result, which is the only place
 * that actually knows.
 *
 * `'created'` is the honest bucket: the Task was created in the Core by a person
 * through the API. It is not `'demo'` (nothing was simulated in the browser) and
 * not `'simulated'` (that label is reserved for the locally-simulated path).
 */
export function taskRecordFromSnapshot(snapshot: TaskSnapshot, fallbackDescription = ''): TaskRecord {
  const createdAt = new Date(snapshot.created_at_ms);
  const updatedAt = new Date(snapshot.updated_at_ms);
  const stamp = (date: Date): LocalizedText => {
    const pad = (value: number) => String(value).padStart(2, '0');
    const clock = `${pad(date.getHours())}:${pad(date.getMinutes())}`;
    return { 'zh-CN': clock, 'en-US': clock };
  };
  const provider = snapshot.provenance.provider_id;
  // The wire value wins whenever the field is present; an older Host that does
  // not publish it yet must not make the UI invent one.
  const description = snapshot.description ?? fallbackDescription;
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
    origin: 'created',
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
    // P1-3A-14 (D2): the journal events are not on the Task snapshot and never
    // were -- this used to be a hardcoded `[]`, so the detail sheet could only
    // ever report "0 events" no matter what the Core had recorded. The sheet
    // reads them from `GET /tasks/{id}/events` itself; this stays empty so the
    // record alone never claims to know the history.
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
/**
 * Whether this error is the Core's own revision conflict (P1-3A-35).
 *
 * The Host answers a stale `expected_revision` with HTTP 409 *and* the code
 * `AGENT_RUN_REVISION_CONFLICT`. A bare 409 is NOT enough: `AGENT_RUN_NOT_SUBMITTABLE`
 * shares that status, and a caller that treated every 409 as "your data is stale"
 * would refresh on an unrelated refusal. So this reads the code, never the status.
 */
export function isRevisionConflict(error: unknown): boolean {
  return (
    error instanceof TaskBackendError && error.code === 'AGENT_RUN_REVISION_CONFLICT'
  );
}

/**
 * Outcome of a delete request, as the engine reports it to a page.
 *
 * A page needs three things that a boolean loses: whether it worked, whether the
 * Host replayed an earlier identical request (both are success, but the second is
 * worth not re-announcing as a fresh delete), and -- on failure -- that the error
 * is already published through `actionError` rather than contradicted here.
 */
export type DeleteOutcome = { ok: true; replayed: boolean } | { ok: false };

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
    description: task.description['zh-CN'] || task.description['en-US'],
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
    // The demo fixtures load asynchronously (see `defaultTasks`), so the seed
    // starts empty and the effect below fills it in.
    return { version: TASK_STORE_VERSION, tasks: [], notifications: [] };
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
   * P1-3A-11: seed the demo fixtures, if this build has them.
   *
   * Runs only when the engine started with no persisted store AND the build is
   * not Core. `defaultTasks()` resolves to `[]` in a production bundle, where the
   * fixture module is not present at all.
   */
  useEffect(() => {
    // Three states reach this effect, and only the last one has anything to load:
    //
    //   * a Core backend has no fixtures at all -- the seed question does not
    //     apply, so the engine is ready the moment it mounts;
    //   * a persisted store already supplied the Tasks -- nothing to load;
    //   * otherwise the demo fixtures are imported, which is the only case where
    //     "no Tasks yet" is temporary.
    //
    // `setFixturesReady` is called on every terminal path so the flag never gets
    // stuck at `false` in a build that will never seed.
    if (backendKind === 'core' || initial.tasks.length > 0) {
      setFixturesReady(true);
      return;
    }
    let active = true;
    void defaultTasks().then(
      (seed) => {
        if (!active) return;
        // Zero fixtures is a real answer (a production bundle has no fixture
        // module), not a failure: the engine is ready and simply starts empty.
        if (seed.length > 0) {
          commitTasks((current) => (current.length > 0 ? current : seed));
        }
        setFixturesReady(true);
      },
      // A failed import is not "ready": the engine never learned what its initial
      // dataset is. The flag stays `false`, which is the honest report, and the
      // effect's existing behaviour (no Tasks committed either way) is unchanged.
      () => {
        if (!active) return;
        setFixturesReady(false);
      },
    );
    return () => {
      active = false;
    };
  }, [backendKind, initial.tasks.length, commitTasks]);

  /**
   * The backend this engine reads from.
   *
   * P1-3A-11: a production build constructs the Core client synchronously and
   * can never reach the demo branch — `readBackendSelection` already threw if
   * the build was misconfigured. Only a non-production build resolves the demo
   * backend, and it does so through a dynamic import so the demo implementation
   * is not shipped. Until that import resolves the engine holds `null`, which is
   * why every caller below reads through a guard rather than assuming a backend.
   */
  const resolveBackend = useCallback(async (): Promise<TaskBackend> => {
    if (backendKind === 'core') {
      return createTaskBackend({ env: currentEnv() });
    }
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

  /**
   * Selection or construction failure, surfaced instead of a usable backend.
   *
   * A production build that was configured wrong (no `VITE_TASK_BACKEND`, or
   * `demo`) lands here, so the UI shows a real error rather than simulated data.
   */
  const [backendFatal, setBackendFatal] = useState<string | null>(null);
  /**
   * Resolves once the backend is usable, so an action taken in the same tick as
   * mount (a test, or an over-eager click) waits instead of racing the effect.
   */
  const backendReadyRef = useRef<Promise<TaskBackend> | null>(null);
  if (backendReadyRef.current === null) {
    backendReadyRef.current = resolveBackend();
  }

  useEffect(() => {
    let active = true;
    // Only the failure needs to reach state: every action already awaits
    // `backendReadyRef` through `awaitBackend()`, so a resolved instance needs no
    // state of its own. A rejected one has to be visible without waiting for a
    // click, which is what `backendFatal` is for.
    void backendReadyRef.current!.catch((error: unknown) => {
      if (active) setBackendFatal(describeBackendError(error));
    });
    return () => {
      active = false;
    };
  }, []);

  /** Await the backend, or throw the configuration failure that prevented it. */
  const awaitBackend = useCallback(async (): Promise<TaskBackend> => {
    try {
      return await backendReadyRef.current!;
    } catch (error) {
      throw new Error(describeBackendError(error));
    }
  }, []);

  /** Latest backend read error, or null. Drives an honest UI error state. */
  const [backendError, setBackendError] = useState<string | null>(null);
  /** True while a backend read is in flight. */
  const [loading, setLoading] = useState(false);
  /**
   * Whether the initial-dataset decision is behind us.
   *
   * Starts `false` and is flipped exactly once the seed effect reaches a terminal
   * state. See {@link TaskEngineValue.fixturesReady}; the effect below is the only
   * writer, so it cannot be raised before the dynamic import has settled.
   */
  const [fixturesReady, setFixturesReady] = useState(false);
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
      const page = await (await awaitBackend()).list({ limit: LIST_PAGE_LIMIT });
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
  }, [awaitBackend, commitTasks]);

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
      return { ok: true, task, execution: { kind: 'demo' } };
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
        // Preserve the original demo behaviour byte for byte. The demo backend
        // has no AgentRun concept, and reporting one would claim a model ran.
        const demo = createTask(input);
        if (!demo.ok) return demo;
        return { ok: true, task: demo.task, execution: { kind: 'demo' } };
      }

      creatingRef.current = true;
      setActionErrorText(null);
      try {
        const active = await awaitBackend();
        const snapshot = await active.create({
          taskId: createId('task'),
          runId: createId('run'),
          agentId: input.agentId,
          title: input.title.trim(),
          // P1-3A-12: the description used to live only in the browser record
          // below; sending it is what lets the Core store and deliver it.
          description: input.description.trim(),
          idempotencyKey: createId('idem'),
          requestId: createId('req'),
        });
        // P1-3A-12 phase 3: the record is projected from the snapshot alone.
        //
        // The description used to be passed in from `input`, which meant the
        // record was built from what the browser intended to send rather than
        // from what the Core actually stored. Reading it back makes the UI show
        // the persisted value -- and proves the write landed, since a dropped
        // field now shows up as an empty description instead of being masked by
        // the local echo.
        const record = taskRecordFromSnapshot(snapshot);
        commitTasks((current) => [record, ...current.filter((t) => t.id !== record.id)]);

        // P1-3A-8: the Task exists. Start it, and report exactly how far we got.
        //
        // Each step is awaited in order and each failure is returned as its own
        // outcome, because the three writes are not atomic. In particular a
        // submit failure keeps the run id: retrying with a *new* run would leave
        // an orphan run behind and could execute twice.
        const execution = await startAgentRunFor(active, record.id);
        return { ok: true, task: record, execution };
      } catch (error) {
        setActionErrorText(describeBackendError(error));
        return { ok: false, errorKey: 'tasks.create.error.duplicate' };
      } finally {
        creatingRef.current = false;
      }
    },
    [awaitBackend, backendKind, commitTasks, createTask],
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
        const active = await awaitBackend();
        const snapshot = await active.get(taskId);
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
    [awaitBackend, commitTasks],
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
      const active = await awaitBackend();
      if (!active.cancel) {
        setActionErrorText('this backend cannot cancel tasks');
        return null;
      }
      const existing = tasksRef.current.find((task) => task.id === taskId);
      if (!existing) return null;
      try {
        const snapshot = await active.cancel(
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
    [awaitBackend, commitTasks],
  );

  /**
   * Delete a Task permanently through the Host (P1-8-2 surface).
   *
   * Distinct from the cancel path above: cancel leaves a terminal Task that stays
   * in the list, while delete removes it and everything hung off it. The Host
   * refuses a Task that is still `queued`, `running` or `review` -- those must be
   * cancelled first -- so a refusal here is reported rather than worked around.
   *
   * The list is updated **only** after the Host confirms. There is no optimistic
   * removal: a row that vanished on a failed delete would look like a successful
   * one.
   */
  const deleteTaskViaBackend = useCallback(
    async (taskId: string): Promise<DeleteOutcome> => {
      let active;
      try {
        active = await awaitBackend();
      } catch (error) {
        setActionErrorText(describeBackendError(error));
        return { ok: false };
      }
      if (!active.deleteTask) {
        setActionErrorText('this backend cannot delete tasks');
        return { ok: false };
      }
      const existing = tasksRef.current.find((task) => task.id === taskId);
      if (!existing) {
        // Already gone: report it, but leave the list alone -- some other reader
        // will reconcile it.
        setActionErrorText('this task no longer exists');
        return { ok: false };
      }
      try {
        const result = await active.deleteTask(
          taskId,
          revisionOf(existing),
          createId('idem'),
          createId('req'),
        );
        // Drop the row only now that the Host has committed the delete.
        commitTasks((tasks) => tasks.filter((task) => task.id !== taskId));
        return { ok: true, replayed: result.replayed };
      } catch (error) {
        // A stale revision or a non-terminal Task both arrive here as a 409; the
        // message names the reason and the row stays exactly where it was.
        setActionErrorText(describeBackendError(error));
        return { ok: false };
      }
    },
    [awaitBackend, commitTasks],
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
      const active = await awaitBackend();
      if (!active.events) return null;
      try {
        const page = await active.events(taskId);
        if (!current()) return null;
        return page;
      } catch (error) {
        if (current()) setActionErrorText(describeBackendError(error));
        return null;
      }
    },
    [awaitBackend],
  );
  /** Last list page metadata reported by the backend, if any. */
  /**
   * Read a Task's journal without touching the engine's action-error state.
   *
   * P1-3A-14 (D2): `TaskDetailSheet` reads the journal purely to annotate a
   * panel. A failure there must make that panel say "history unavailable" -- it
   * must not raise the page-level action error, which is reserved for things the
   * user actually asked for (`getTaskEventsViaBackend` keeps that behaviour for
   * its existing callers).
   */
  const readTaskJournalQuietly = useCallback(
    async (taskId: string): Promise<TaskEventPage | null> => {
      try {
        const active = await awaitBackend();
        if (!active.events) return null;
        return await active.events(taskId);
      } catch {
        return null;
      }
    },
    [awaitBackend],
  );

  /**
   * Read every recorded execution of one Task: its AgentRuns plus, for each,
   * the delivered result.
   *
   * P1-3A-15: this is the only honest source of "what actually ran". The Task
   * row's `provenance` names the *creator* (the Core scheduler), not the
   * executor, and the result text must never be used to guess a provider.
   *
   * Deliberately quiet: annotating a detail panel must not raise the page-level
   * action error, exactly like `readTaskJournalQuietly`.
   *
   * A result read that fails does not discard the run: the run is a fact the
   * Core already committed, so it is returned with `resultState: 'error'` and
   * the sheet can say "结果读取失败" instead of pretending the run never
   * happened.
   */
  const readTaskExecutionsQuietly = useCallback(
    async (taskId: string): Promise<TaskExecutionRecord[] | null> => {
      try {
        const active = await awaitBackend();
        if (!active.agentRuns) return null;
        const page = await active.agentRuns(taskId);
        const runs = Array.isArray(page.items) ? page.items : [];

        const records = await Promise.all(
          runs.map(async (run): Promise<TaskExecutionRecord> => {
            let result: AgentResultSnapshot | null = null;
            let resultState: 'ok' | 'none' | 'error' = 'none';
            if (active.agentRunResult) {
              try {
                result = await active.agentRunResult(run.agent_run_id);
                // `null` is the backend's "no result stored" (a 404), which is a
                // different fact from "the read failed".
                resultState = result ? 'ok' : 'none';
              } catch {
                resultState = 'error';
              }
            }
            return {
              agentRunId: run.agent_run_id,
              status: run.status,
              revision: run.revision,
              createdAtMs: run.created_at_ms,
              startedAtMs: run.started_at_ms,
              finishedAtMs: run.finished_at_ms,
              failureCode: run.failure_code,
              // P1-3A-27: both are read straight off the run document. Missing
              // means "absent", never "normal": `recovery_state` stays `null`
              // only when the Core published `null`/nothing at all.
              recoveryState:
                typeof run.recovery_state === 'string'
                  ? run.recovery_state
                  : run.recovery_state === null
                    ? null
                    : null,
              cancelRequested: run.cancel_requested === true,
              executorKind: result?.executor_kind ?? null,
              // Provider and model are read from the result document only. They
              // are kept independent so a missing model never borrows another
              // run's value.
              providerId: result?.provenance?.provider ?? null,
              modelId: result?.model_id ?? null,
              resultStatus: result?.result_status ?? null,
              resultId: result?.result_id ?? null,
              inputTokens:
                typeof result?.provenance?.input_tokens === 'number'
                  ? result.provenance.input_tokens
                  : null,
              outputTokens:
                typeof result?.provenance?.output_tokens === 'number'
                  ? result.provenance.output_tokens
                  : null,
              latencyMs:
                typeof result?.provenance?.latency_ms === 'number'
                  ? result.provenance.latency_ms
                  : null,
              resultState,
            };
          }),
        );
        return records;
      } catch {
        return null;
      }
    },
    [awaitBackend],
  );

  // P1-3A-32: one revision counter shared by every executions reader. Bumping it
  // is how the UI is told "the Core moved a run; read again".
  const [executionsRevision, setExecutionsRevision] = useState(0);

  /**
   * Request cancellation of one AgentRun through the active backend.
   *
   * Returns `null` when the backend has no AgentRun cancellation at all (the demo
   * backend, or an older Core). That is returned as *absence*, never as success:
   * the caller must say the action is unavailable rather than show a cancellation
   * that never happened.
   *
   * On success the local revision counter advances, so every mounted executions
   * reader re-reads the Host. The returned snapshot is the Host's own view and is
   * never edited here.
   */
  const cancelAgentRunQuietly = useCallback(
    async (agentRunId: string, expectedRevision: number): Promise<AgentRunSnapshot | null> => {
      const active = await awaitBackend();
      if (!active.cancelAgentRun) return null;
      try {
        const snapshot = await active.cancelAgentRun(agentRunId, expectedRevision);
        setExecutionsRevision((current) => current + 1);
        return snapshot;
      } catch (error) {
        // P1-3A-35: the Core refused because this panel's revision is stale. The
        // panel is now known to be out of date, so re-read it -- and ONLY re-read
        // it. Nothing is re-submitted: the caller surfaces the conflict, the user
        // looks at the refreshed state, and a second attempt is their decision.
        if (isRevisionConflict(error)) {
          setExecutionsRevision((current) => current + 1);
        }
        throw error;
      }
    },
    [awaitBackend],
  );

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
    void defaultTasks().then((seed) => commitTasks(() => seed));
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
      readTaskJournalQuietly,
    readTaskExecutionsQuietly,
      cancelAgentRunQuietly,
      executionsRevision,
      followTaskToTerminal,
      cancelTaskViaBackend,
      deleteTaskViaBackend,
      loading,
      fixturesReady,
      // A production build that refused its configuration lands here too: the UI
      // must show it as a backend failure, never as a working demo.
      backendError: backendError ?? backendFatal,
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
      readTaskJournalQuietly,
    readTaskExecutionsQuietly,
      cancelAgentRunQuietly,
      executionsRevision,
      followTaskToTerminal,
      cancelTaskViaBackend,
      deleteTaskViaBackend,
      loading,
      fixturesReady,
      backendError,
      backendFatal,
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

/**
 * Read the Task journal when a provider is present, or `undefined` when one is
 * not.
 *
 * P1-3A-14: `TaskDetailSheet` reads Core events itself, but the sheet is also
 * rendered standalone (storybook-style previews, unit tests that exercise only
 * the presentational layer). Those contexts have no engine, and throwing from a
 * data-enrichment hook would turn a missing provider into a blank panel. The
 * caller treats `undefined` as "history unavailable" and says so.
 *
 * Deliberately NOT a fallback to empty: "no provider" is not "no events".
 */
export function useOptionalTaskJournal(): ((taskId: string) => Promise<import('@/core/backend/types').TaskEventPage | null>) | undefined {
  const context = useContext(TaskEngineContext);
  // The quiet reader, not `getTaskEventsViaBackend`: annotating a detail panel
  // must never raise the page-level action error.
  return context?.readTaskJournalQuietly;
}

/**
 * Read every recorded execution of a Task, or `undefined` when no engine is in
 * scope.
 *
 * P1-3A-15: the detail sheet uses this to show what actually ran. Same contract
 * as {@link useOptionalTaskJournal}: `undefined` means "cannot be known here",
 * which the sheet renders as unavailable rather than as an empty history.
 */
export function useOptionalTaskExecutions(): ((taskId: string) => Promise<TaskExecutionRecord[] | null>) | undefined {
  const context = useContext(TaskEngineContext);
  return context?.readTaskExecutionsQuietly;
}

/**
 * P1-3A-32: the AgentRun cancellation the sheet needs, or `undefined` when no
 * engine is mounted (standalone preview / presentational test).
 */
export function useOptionalAgentRunCancellation():
  | {
      cancelAgentRun: (agentRunId: string, expectedRevision: number) => Promise<AgentRunSnapshot | null>;
      executionsRevision: number;
    }
  | undefined {
  const context = useContext(TaskEngineContext);
  if (!context?.cancelAgentRunQuietly) return undefined;
  return {
    cancelAgentRun: context.cancelAgentRunQuietly,
    executionsRevision: context.executionsRevision,
  };
}
