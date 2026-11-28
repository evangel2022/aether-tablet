/**
 * Task backend abstraction (P0-3).
 *
 * The React UI and the task engine depend on this interface, never on a
 * concrete transport. Two implementations exist:
 *
 * - `DemoBackend`     — the browser-local deterministic demo store (default)
 * - `RustCoreBackend` — the real loopback HTTP client for the Rust Host
 *
 * Both speak the single authoritative Task contract from P0-2
 * (`aether_protocol::TaskSnapshot` → `@/core/protocol`). A backend must never
 * define its own Task shape.
 */

import type { TaskSnapshot } from '@/core/generated/protocol';

/* -------------------------------------------------------------------------- */
/*  Typed failures                                                            */
/* -------------------------------------------------------------------------- */

/**
 * Every failure a backend can produce is one of these kinds.
 *
 * The distinction matters: a caller must be able to tell "the Host is not
 * running" apart from "the task does not exist" without string matching, and
 * must never mistake a failure for an empty-but-successful result.
 */
export type TaskBackendErrorKind =
  | 'NetworkUnavailable'
  | 'HttpError'
  | 'NotFound'
  | 'Conflict'
  /** The request was understood but cannot be applied (HTTP 422). */
  | 'Unprocessable'
  | 'InvalidResponse'
  | 'ProtocolViolation';

export interface TaskBackendErrorDetail {
  /** HTTP status, when a response was actually received. */
  status?: number;
  /** Stable machine code from the Host error body, when present. */
  code?: string;
  /** Non-sensitive diagnostic message. Never contains credentials. */
  message?: string;
  /** Underlying cause, for logging/tests only. */
  cause?: unknown;
}

export class TaskBackendError extends Error {
  readonly kind: TaskBackendErrorKind;
  readonly status?: number;
  readonly code?: string;
  readonly cause?: unknown;

  constructor(kind: TaskBackendErrorKind, detail: TaskBackendErrorDetail = {}) {
    super(detail.message ?? kind);
    this.name = 'TaskBackendError';
    this.kind = kind;
    this.status = detail.status;
    this.code = detail.code;
    this.cause = detail.cause;
  }

  /** Whether retrying the identical call could plausibly succeed. */
  get retryable(): boolean {
    return this.kind === 'NetworkUnavailable';
  }
}

/* -------------------------------------------------------------------------- */
/*  Request / response shapes                                                 */
/* -------------------------------------------------------------------------- */

/** Input accepted by every backend's `create`. */
export interface CreateTaskRequest {
  /** Client-chosen Task identity. Must be unique within the Host store. */
  taskId: string;
  /** Client-chosen run identity for this Task. */
  runId: string;
  agentId: string;
  title: string;
  /** Stable idempotency key: the same key with the same payload replays. */
  idempotencyKey: string;
  /** Stable request identity used for command correlation. */
  requestId: string;
}

/** Filtering accepted by `list`. Mirrors the Host query parameters. */
export interface TaskListQuery {
  status?: TaskSnapshot['status'];
  limit?: number;
  cursor?: string;
}

/**
 * A Task list page.
 *
 * Returned as a page (not a bare array) because the Host reports
 * `system_revision`, `has_more` and `next_cursor` alongside the items; dropping
 * them would lose information the contract makes available.
 */
export interface TaskListPage {
  system_revision: number;
  items: TaskSnapshot[];
  has_more: boolean;
  next_cursor?: string | null;
  total: number;
}

/**
 * One durable event from the Host task journal, as reported by
 * `GET /api/v1/tasks/{id}/events`.
 *
 * P0-6: `detail` is the Host's typed envelope. For event types the Host has a
 * dedicated decoder for it carries a `kind` discriminator; for everything else
 * (including the `task.execution_step` events the Runtime writes) it carries
 * `{ kind: 'unsupported', event_type, schema_version, raw_payload }`. A caller
 * must therefore treat `raw_payload` as opaque JSON and never assume a shape.
 */
export interface TaskEventRecord {
  event_id: string;
  event_type: string;
  aggregate_sequence: number;
  global_sequence: number;
  created_at_ms: number;
  detail: unknown;
}

/* -------------------------------------------------------------------------- */
/*  AgentRun recovery projection (P1-2E-B2-6)                                 */
/* -------------------------------------------------------------------------- */

/**
 * The stored recovery marker of an AgentRun.
 *
 * `outcome_unknown` means the run's outcome could not be established and a
 * person has to decide. `retry_authorized` records that a person authorized a
 * retry. The Core may also store a marker this build does not know; treat any
 * other value as "not one we can act on" rather than mapping it to `null`.
 */
export type AgentRunRecoveryState =
  | 'outcome_unknown'
  | 'retry_authorized'
  | (string & {});

/**
 * One AgentRun as reported by `GET /api/v1/agent-runs/{id}` and
 * `GET /api/v1/tasks/{id}/agent-runs`.
 *
 * Mirrors the Host's `AgentRunView` JSON exactly. `recovery_state` and
 * `attempt_id` are the P1-2E-B2-6 additions: they are the only fields that tell
 * a caller whether the run is merely finished or is waiting for a person.
 */
export interface AgentRunSnapshot {
  agent_run_id: string;
  task_id: string;
  status: string;
  revision: number;
  cancel_requested: boolean;
  created_at_ms: number;
  updated_at_ms: number;
  started_at_ms: number | null;
  finished_at_ms: number | null;
  failure_code: string | null;
  metadata_json: string;
  /** `null` when no recovery decision is pending. */
  recovery_state: AgentRunRecoveryState | null;
  /** The attempt the run currently names, if any. */
  attempt_id: string | null;
}

/** A page of AgentRuns for one Task (`GET /api/v1/tasks/{id}/agent-runs`). */
export interface AgentRunListPage {
  items: AgentRunSnapshot[];
  truncated: boolean;
}

/**
 * Who recorded a recovery decision.
 *
 * `automatic` is startup recovery acting on its own; `human` is an operator
 * decision submitted through the recovery endpoint. This says nothing about
 * *who* the operator is — the Host authenticates a session, not a person.
 */
export type RecoveryDecisionActor = 'automatic' | 'human' | (string & {});

/**
 * One recorded recovery decision
 * (`GET /api/v1/agent-runs/{id}/recovery-history`).
 *
 * Field-for-field the `agent_run_recovery` row. `evidence_json` is the raw
 * recorded string: it is opaque evidence, not verified fact, and must never be
 * rendered as markup.
 */
export interface RecoveryDecisionRecord {
  recovery_id: string;
  attempt_id: string | null;
  from_status: string;
  to_status: string;
  actor: RecoveryDecisionActor;
  decision: string;
  reason: string;
  /** Raw evidence JSON exactly as stored, or `null` when none was recorded. */
  evidence_json: string | null;
  /**
   * The stored operator string, e.g. `system:startup_recovery` or
   * `local-session`. Never a user identity — see the Host's `LOCAL_OPERATOR`.
   */
  operator: string;
  from_revision: number;
  decided_at_ms: number;
}

/** The recovery decision history of one AgentRun, newest first. */
export interface AgentRunRecoveryHistory {
  agent_run_id: string;
  task_id: string;
  /** Newest first, at most 100 entries. */
  decisions: RecoveryDecisionRecord[];
  /** True when the history hit the read cap and is therefore incomplete. */
  truncated: boolean;
}
/** A page of Task journal events. */
export interface TaskEventPage {
  task_id: string;
  events: TaskEventRecord[];
}

/**
 * The backend contract.
 *
 * All methods reject with {@link TaskBackendError}; none returns an empty
 * success to hide a failure.
 */
export interface TaskBackend {
  /** Stable identifier used for diagnostics and for backend assertions. */
  readonly kind: 'demo' | 'core';

  create(request: CreateTaskRequest): Promise<TaskSnapshot>;
  list(query?: TaskListQuery): Promise<TaskListPage>;
  get(taskId: string): Promise<TaskSnapshot>;

  /**
   * Read the durable journal events for one Task.
   *
   * Optional: a backend that has no journal must omit it rather than return an
   * empty list, so a caller can tell "no events" from "cannot read events".
   */
  events?(taskId: string, limit?: number): Promise<TaskEventPage>;

  /**
   * Cancel a Task: `queued|running -> cancelled`.
   *
   * This is the Host's only user-reachable termination command. It is
   * revision-checked and idempotent exactly like every other transition, so a
   * stale or duplicated request is rejected rather than applied twice.
   *
   * Optional: a backend without it omits the method rather than pretending to
   * have cancelled something.
   */
  cancel?(
    taskId: string,
    expectedRevision: number,
    idempotencyKey: string,
    requestId: string,
  ): Promise<TaskSnapshot>;

  /**
   * List the AgentRuns of one Task, oldest first (P1-2E-B2-6).
   *
   * Read-only. Each item carries `recovery_state`, which is how a UI tells a
   * finished run from one waiting for a person.
   *
   * Optional: a backend with no AgentRun concept omits it rather than returning
   * an empty list, so a caller can tell "no runs" from "cannot list runs".
   */
  agentRuns?(taskId: string, limit?: number): Promise<AgentRunListPage>;

  /**
   * Read one AgentRun, including its recovery projection (P1-2E-B2-6).
   *
   * Read-only. Optional for the same reason as `agentRuns`.
   */
  agentRun?(agentRunId: string): Promise<AgentRunSnapshot>;

  /**
   * Read the recorded recovery decisions of one AgentRun (P1-2E-B2-7).
   *
   * Read-only: it never submits a decision. A run with no decisions resolves to
   * an empty list, not an error. Optional for the same reason as `agentRuns`.
   */
  agentRunRecoveryHistory?(agentRunId: string): Promise<AgentRunRecoveryHistory>;
}

/* -------------------------------------------------------------------------- */
/*  Shared helpers                                                            */
/* -------------------------------------------------------------------------- */

/**
 * Map an HTTP status to the matching typed error kind.
 *
 * P1-2E-B2-6: `422` gets its own kind. The Host uses it for "the request was
 * understood but cannot be applied" -- a recovery decision refused for want of
 * evidence, or for a status that cannot reach the requested one. Folding it into
 * `HttpError` would tell a caller "something went wrong on the server" when the
 * truth is "this run cannot be decided that way".
 */
export function errorKindForStatus(status: number): TaskBackendErrorKind {
  if (status === 404) return 'NotFound';
  if (status === 409) return 'Conflict';
  if (status === 422) return 'Unprocessable';
  return 'HttpError';
}

/**
 * Build a `TaskBackendError` from an already-parsed Host error body.
 *
 * The Host emits `{ error: { code, message, retryable, detail? } }`. Only the
 * machine code is retained; the human message is derived locally so a backend
 * never injects remote text into the UI or logs.
 */
export function errorFromHostBody(status: number, body: unknown): TaskBackendError {
  let code: string | undefined;
  if (typeof body === 'object' && body !== null && 'error' in body) {
    const envelope = (body as { error?: unknown }).error;
    if (typeof envelope === 'object' && envelope !== null && 'code' in envelope) {
      const raw = (envelope as { code?: unknown }).code;
      if (typeof raw === 'string') code = raw;
    }
  }
  const kind = errorKindForStatus(status);
  return new TaskBackendError(kind, {
    status,
    code,
    message: code ? `${kind} (${code})` : kind,
  });
}
