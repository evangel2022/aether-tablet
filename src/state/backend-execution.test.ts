/**
 * P0-6: backend execution reader.
 *
 * These tests pin the P0-6 invariant that replaced P0-5 local simulation:
 * execution steps and the timeline come ONLY from persisted backend journal
 * events, and a backend with no journal yields `available: false` rather than
 * an empty-but-successful timeline.
 */
import { describe, expect, it } from 'vitest';
import type { TaskEventPage, TaskEventRecord } from '@/core/backend/types';
import {
  STEP_EVENT_TYPE,
  TERMINAL_EVENT_TYPE,
  decodeStep,
  viewFromEventPage,
} from '@/state/backend-execution';

/** Build a step event the way the Core writes it. */
function stepEvent(
  seq: number,
  stepOrder: number,
  name: string,
  status: 'started' | 'succeeded' | 'failed',
  error: string | null = null,
): TaskEventRecord {
  const payload = {
    step_id: `task-1-step-${stepOrder}`,
    task_id: 'task-1',
    step_order: stepOrder,
    step_name: name,
    input_summary: `input-${stepOrder}`,
    status,
    started_at_ms: 1000 + stepOrder,
    completed_at_ms: status === 'started' ? null : 1000 + stepOrder,
    output_summary: `output-${stepOrder}`,
    error,
  };
  return {
    event_id: `evt-step-${seq}`,
    event_type: STEP_EVENT_TYPE,
    aggregate_sequence: seq,
    global_sequence: seq,
    created_at_ms: 1000 + stepOrder,
    // This is exactly what the Host emits for a type it has no decoder for.
    detail: {
      kind: 'unsupported',
      event_type: STEP_EVENT_TYPE,
      schema_version: 1,
      raw_payload: JSON.stringify(payload),
    },
  };
}

function terminalEvent(to: 'completed' | 'failed', reason?: string): TaskEventRecord {
  return {
    event_id: 'evt-terminal',
    event_type: TERMINAL_EVENT_TYPE,
    aggregate_sequence: 99,
    global_sequence: 99,
    created_at_ms: 2000,
    detail: {
      kind: 'unsupported',
      event_type: TERMINAL_EVENT_TYPE,
      schema_version: 1,
      raw_payload: JSON.stringify({
        task_id: 'task-1',
        from: 'running',
        to,
        revision: 4,
        ...(reason === undefined ? {} : { reason }),
      }),
    },
  };
}

function page(events: TaskEventRecord[]): TaskEventPage {
  return { task_id: 'task-1', events };
}

describe('viewFromEventPage: no journal is not an empty success', () => {
  it('reports unavailable for a null page', () => {
    const view = viewFromEventPage(null);
    expect(view.available).toBe(false);
    expect(view.steps).toEqual([]);
    expect(view.timeline).toEqual([]);
    expect(view.outcome).toBeNull();
    expect(view.resultSummary).toBeNull();
  });

  it('reports available for a real page even when it has no steps', () => {
    const view = viewFromEventPage(page([]));
    expect(view.available).toBe(true);
    expect(view.steps).toEqual([]);
    expect(view.outcome).toBeNull();
  });
});

describe('viewFromEventPage: steps come from the journal', () => {
  it('decodes ordered steps and a successful outcome', () => {
    const view = viewFromEventPage(
      page([
        stepEvent(1, 1, 'validate_input', 'succeeded'),
        stepEvent(2, 2, 'compute_plan', 'succeeded'),
        stepEvent(3, 3, 'apply_result', 'succeeded'),
        terminalEvent('completed'),
      ]),
    );
    expect(view.available).toBe(true);
    expect(view.steps).toHaveLength(3);
    expect(view.steps.map((s) => s.stepOrder)).toEqual([1, 2, 3]);
    expect(view.steps.map((s) => s.stepName)).toEqual([
      'validate_input',
      'compute_plan',
      'apply_result',
    ]);
    expect(view.outcome).toBe('completed');
    expect(view.failureReason).toBeNull();
    expect(view.resultSummary).toBe('3/3:succeeded');
  });

  it('decodes a failure and carries the backend reason', () => {
    const view = viewFromEventPage(
      page([
        stepEvent(1, 1, 'validate_input', 'succeeded'),
        stepEvent(2, 2, 'compute_plan', 'failed', 'deterministic failure fixture'),
        terminalEvent('failed', 'deterministic failure fixture'),
      ]),
    );
    expect(view.outcome).toBe('failed');
    expect(view.failureReason).toBe('deterministic failure fixture');
    expect(view.steps[1].status).toBe('failed');
    expect(view.steps[1].error).toBe('deterministic failure fixture');
    expect(view.resultSummary).toBe('1/2:failed');
  });

  it('sorts steps by step_order even if events arrive out of order', () => {
    const view = viewFromEventPage(
      page([
        stepEvent(1, 2, 'compute_plan', 'succeeded'),
        stepEvent(2, 1, 'validate_input', 'succeeded'),
      ]),
    );
    expect(view.steps.map((s) => s.stepName)).toEqual(['validate_input', 'compute_plan']);
  });

  it('keeps every journal event on the timeline, in backend order', () => {
    const view = viewFromEventPage(
      page([
        stepEvent(1, 1, 'validate_input', 'succeeded'),
        stepEvent(2, 2, 'compute_plan', 'succeeded'),
        terminalEvent('completed'),
      ]),
    );
    expect(view.timeline).toHaveLength(3);
    expect(view.timeline[0].eventType).toBe(STEP_EVENT_TYPE);
    expect(view.timeline.at(-1)?.eventType).toBe(TERMINAL_EVENT_TYPE);
    // Timeline entries keep the backend event id, not a synthesised one.
    expect(view.timeline[0].eventId).toBe('evt-step-1');
  });
});

describe('decodeStep: malformed data is rejected, never guessed', () => {
  it('returns null for a non-step event', () => {
    expect(decodeStep(terminalEvent('completed'))).toBeNull();
  });

  it('returns null when the payload is not valid JSON', () => {
    const broken: TaskEventRecord = {
      ...stepEvent(1, 1, 'x', 'succeeded'),
      detail: { kind: 'unsupported', raw_payload: 'not json' },
    };
    expect(decodeStep(broken)).toBeNull();
  });

  it('returns null for an unknown status', () => {
    const payload = JSON.parse(
      (stepEvent(1, 1, 'x', 'succeeded').detail as { raw_payload: string }).raw_payload,
    ) as Record<string, unknown>;
    payload.status = 'exploded';
    const event: TaskEventRecord = {
      ...stepEvent(1, 1, 'x', 'succeeded'),
      detail: { kind: 'unsupported', raw_payload: JSON.stringify(payload) },
    };
    expect(decodeStep(event)).toBeNull();
  });

  it('returns null when detail is missing entirely', () => {
    const event: TaskEventRecord = { ...stepEvent(1, 1, 'x', 'succeeded'), detail: null };
    expect(decodeStep(event)).toBeNull();
  });
});
