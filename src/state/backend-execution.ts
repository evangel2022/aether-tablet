/**
 * P0-6 backend execution reader.
 *
 * P0-5 simulated the plan locally. P0-6 removes that: after confirmation the
 * Task is created through the backend, the Rust Runtime executes it, and this
 * module only *reads back* what the backend persisted.
 *
 * The rules this module enforces:
 *
 * - Execution steps come exclusively from `task.execution_step` journal events.
 * - The timeline comes exclusively from the backend journal.
 * - A backend with no journal (the demo backend) reports "unavailable" rather
 *   than an empty-but-successful timeline.
 * - Nothing here can invent a step, a status or a result.
 */

import type { TaskEventPage, TaskEventRecord } from '@/core/backend/types';

/**
 * Step status as persisted by the backend.
 *
 * Superset of the P0-5 local `StepOutcome`: the backend also records `started`,
 * because a step's beginning is a real durable fact there.
 */
export type ExecutionStepStatus = 'started' | 'succeeded' | 'failed';

/** Journal event type the Core writes for every executed step. */
export const STEP_EVENT_TYPE = 'task.execution_step';

/** Journal event type written for the terminal execution result. */
export const TERMINAL_EVENT_TYPE = 'task.execution_completed';

/** One step, decoded from a durable backend event. */
export interface BackendStep {
  stepId: string;
  stepOrder: number;
  stepName: string;
  status: ExecutionStepStatus;
  inputSummary: string;
  outputSummary: string;
  startedAtMs: number;
  completedAtMs: number | null;
  error: string | null;
}

/** One entry on the backend event timeline. */
export interface BackendTimelineEntry {
  eventId: string;
  eventType: string;
  atMs: number;
  label: string;
}

/** Everything read back for one Task. */
export interface BackendExecutionView {
  /** False when the backend exposes no journal at all (e.g. demo backend). */
  available: boolean;
  steps: BackendStep[];
  timeline: BackendTimelineEntry[];
  /** Terminal status reported by the backend, when present. */
  outcome: 'completed' | 'failed' | null;
  /** Failure reason from the terminal event, when the backend recorded one. */
  failureReason: string | null;
  /** Deterministic result summary such as `3/3:succeeded`. */
  resultSummary: string | null;
}

const EMPTY_VIEW: BackendExecutionView = {
  available: false,
  steps: [],
  timeline: [],
  outcome: null,
  failureReason: null,
  resultSummary: null,
};

/**
 * The Host returns `detail: { kind: 'unsupported', raw_payload }` for event
 * types it has no decoder for — which is exactly the case for step events.
 * This reads the payload without trusting its shape.
 */
function rawPayload(event: TaskEventRecord): Record<string, unknown> | null {
  const detail = event.detail;
  if (typeof detail !== 'object' || detail === null) return null;
  const record = detail as Record<string, unknown>;
  const raw = record.raw_payload;
  if (typeof raw !== 'string') return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== 'object' || parsed === null) return null;
    return parsed as Record<string, unknown>;
  } catch {
    return null;
  }
}

function asString(value: unknown): string | null {
  return typeof value === 'string' ? value : null;
}

function asNumber(value: unknown): number | null {
  return typeof value === 'number' ? value : null;
}

/** Decode one `task.execution_step` event, or `null` if it is not one. */
export function decodeStep(event: TaskEventRecord): BackendStep | null {
  if (event.event_type !== STEP_EVENT_TYPE) return null;
  const payload = rawPayload(event);
  if (payload === null) return null;
  const rawStatus = asString(payload.status);
  if (rawStatus !== 'started' && rawStatus !== 'succeeded' && rawStatus !== 'failed') {
    return null;
  }
  return {
    stepId: asString(payload.step_id) ?? event.event_id,
    stepOrder: asNumber(payload.step_order) ?? 0,
    stepName: asString(payload.step_name) ?? '—',
    status: rawStatus,
    inputSummary: asString(payload.input_summary) ?? '',
    outputSummary: asString(payload.output_summary) ?? '',
    startedAtMs: asNumber(payload.started_at_ms) ?? event.created_at_ms,
    completedAtMs: asNumber(payload.completed_at_ms),
    error: asString(payload.error),
  };
}

/**
 * Turn a backend event page into the execution view.
 *
 * `available` is false only when the caller passes `null`, which is what the
 * engine returns for a backend without a journal.
 */
export function viewFromEventPage(
  page: TaskEventPage | null,
): BackendExecutionView {
  if (page === null) return EMPTY_VIEW;

  const steps: BackendStep[] = [];
  for (const event of page.events) {
    const step = decodeStep(event);
    if (step !== null) steps.push(step);
  }
  // The backend writes steps in plan order via aggregate_sequence.
  steps.sort((a, b) => a.stepOrder - b.stepOrder);

  const timeline: BackendTimelineEntry[] = page.events.map((event) => ({
    eventId: event.event_id,
    eventType: event.event_type,
    atMs: event.created_at_ms,
    label: event.event_type,
  }));

  let outcome: BackendExecutionView['outcome'] = null;
  let failureReason: string | null = null;
  let resultSummary: string | null = null;
  for (const event of page.events) {
    if (event.event_type !== TERMINAL_EVENT_TYPE) continue;
    const payload = rawPayload(event);
    const to = payload === null ? null : asString(payload.to);
    if (to === 'completed' || to === 'failed') outcome = to;
    if (payload !== null) failureReason = asString(payload.reason);
  }
  if (steps.length > 0) {
    const done = steps.filter((s) => s.status === 'succeeded').length;
    const failed = steps.some((s) => s.status === 'failed');
    resultSummary = `${done}/${steps.length}:${failed ? 'failed' : 'succeeded'}`;
  }

  return {
    available: true,
    steps,
    timeline,
    outcome,
    failureReason,
    resultSummary,
  };
}
