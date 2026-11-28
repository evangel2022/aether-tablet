import { describe, expect, it } from 'vitest';
import {
  assistantReducer,
  INITIAL_ASSISTANT_STATE,
  isConfirmDisabled,
  runSimulation,
  type AssistantState,
} from '@/state/assistant-run';
import { simulatePlan } from '@/lib/simulation';

function submitted(prompt: string): AssistantState {
  return assistantReducer(INITIAL_ASSISTANT_STATE, { type: 'submit', prompt });
}

describe('assistant run: submission and planning', () => {
  it('starts idle', () => {
    expect(INITIAL_ASSISTANT_STATE.phase).toBe('idle');
    expect(isConfirmDisabled(INITIAL_ASSISTANT_STATE)).toBe(true);
  });

  it('moves to awaiting-confirmation for a plannable request', () => {
    const state = submitted('organise my workspace files');
    expect(state.phase).toBe('awaiting-confirmation');
    expect(state.plan?.intent).toBe('organize-files');
    expect(state.taskId).toBeNull();
    expect(isConfirmDisabled(state)).toBe(false);
  });

  it('rejects an unplannable request without producing a plan', () => {
    const state = submitted('do the thing with the stuff');
    expect(state.phase).toBe('rejected');
    expect(state.plan).toBeNull();
    expect(state.rejection?.reason).toBe('unrecognised');
  });

  it('rejects an unsafe request', () => {
    const state = submitted('organise files with rm -rf');
    expect(state.phase).toBe('rejected');
    expect(state.rejection?.reason).toBe('unsafe-instruction');
  });

  it('refuses to replace a plan that is awaiting confirmation', () => {
    const first = submitted('review my open tasks');
    const second = assistantReducer(first, { type: 'submit', prompt: 'summarise my notes' });
    expect(second).toBe(first);
    expect(second.plan?.intent).toBe('review-tasks');
  });
});

describe('assistant run: confirmation gate', () => {
  it('does NOT execute before confirmation', () => {
    const state = submitted('organise my workspace files');
    // No simulation may be produced while awaiting confirmation.
    expect(runSimulation(state, null)).toBeNull();
    // And no task id exists either.
    expect(state.taskId).toBeNull();
  });

  it('does NOT execute after cancellation', () => {
    const awaiting = submitted('organise my workspace files');
    const cancelled = assistantReducer(awaiting, { type: 'cancel' });
    expect(cancelled.phase).toBe('cancelled');
    expect(runSimulation(cancelled, null)).toBeNull();
    // A confirm arriving after cancel must be ignored.
    const afterConfirm = assistantReducer(cancelled, { type: 'confirm' });
    expect(afterConfirm.phase).toBe('cancelled');
    expect(afterConfirm.confirmationCount).toBe(0);
  });

  it('executes exactly once after confirmation', () => {
    const awaiting = submitted('organise my workspace files');
    const confirming = assistantReducer(awaiting, { type: 'confirm' });
    expect(confirming.phase).toBe('creating-task');
    expect(confirming.confirmationCount).toBe(1);

    const executing = assistantReducer(confirming, { type: 'task-created', taskId: 't-1' });
    expect(executing.phase).toBe('executing');
    expect(executing.taskId).toBe('t-1');

    const result = runSimulation(executing, null);
    expect(result).not.toBeNull();
    expect(result?.ok).toBe(true);
  });

  it('a repeated confirm click cannot start a second run', () => {
    const awaiting = submitted('organise my workspace files');
    const once = assistantReducer(awaiting, { type: 'confirm' });
    const twice = assistantReducer(once, { type: 'confirm' });
    const thrice = assistantReducer(twice, { type: 'confirm' });
    expect(once.confirmationCount).toBe(1);
    expect(twice.confirmationCount).toBe(1);
    expect(thrice.confirmationCount).toBe(1);
    expect(thrice.phase).toBe('creating-task');
  });

  it('a stale confirm after the run finished is ignored', () => {
    let state = submitted('review my open tasks');
    state = assistantReducer(state, { type: 'confirm' });
    state = assistantReducer(state, { type: 'task-created', taskId: 't-1' });
    const result = simulatePlan(state.plan!, null);
    state = assistantReducer(state, { type: 'finished', result, baseMs: 0 });
    expect(state.phase).toBe('completed');
    const stale = assistantReducer(state, { type: 'confirm' });
    expect(stale).toBe(state);
    expect(stale.confirmationCount).toBe(1);
  });

  it('disables the confirm control outside the awaiting phase', () => {
    const awaiting = submitted('review my open tasks');
    expect(isConfirmDisabled(awaiting)).toBe(false);
    const confirmed = assistantReducer(awaiting, { type: 'confirm' });
    expect(isConfirmDisabled(confirmed)).toBe(true);
  });
});

describe('assistant run: execution outcomes', () => {
  it('reaches completed and records the timeline', () => {
    let state = submitted('review my open tasks');
    state = assistantReducer(state, { type: 'confirm' });
    state = assistantReducer(state, { type: 'task-created', taskId: 't-9' });
    const result = simulatePlan(state.plan!, null);
    state = assistantReducer(state, { type: 'finished', result, baseMs: 10 });

    expect(state.phase).toBe('completed');
    expect(state.result?.ok).toBe(true);
    expect(state.timeline.at(-1)?.kind).toBe('completed');
    expect(state.taskId).toBe('t-9');
    expect(state.error).toBeNull();
  });

  it('reaches failed with a reason when a step fails', () => {
    let state = submitted('review my open tasks');
    state = assistantReducer(state, { type: 'confirm' });
    state = assistantReducer(state, { type: 'task-created', taskId: 't-9' });
    const result = simulatePlan(state.plan!, 1);
    state = assistantReducer(state, { type: 'finished', result, baseMs: 10 });

    expect(state.phase).toBe('failed');
    expect(state.result?.ok).toBe(false);
    expect(state.error).toContain('reported failure');
    expect(state.timeline.at(-1)?.kind).toBe('failed');
  });

  it('records a backend creation failure distinctly from a simulation failure', () => {
    let state = submitted('review my open tasks');
    state = assistantReducer(state, { type: 'confirm' });
    state = assistantReducer(state, { type: 'task-create-failed', message: 'NetworkUnavailable' });
    expect(state.phase).toBe('failed');
    expect(state.error).toBe('NetworkUnavailable');
    expect(state.taskId).toBeNull();
    expect(state.result).toBeNull();
  });

  it('ignores step results outside the executing phase', () => {
    const awaiting = submitted('review my open tasks');
    const bogus = assistantReducer(awaiting, {
      type: 'step',
      result: { stepId: 'x', title: 'x', outcome: 'succeeded', summary: 'x' },
    });
    expect(bogus).toBe(awaiting);
  });

  it('reset returns to the initial state', () => {
    let state = submitted('review my open tasks');
    state = assistantReducer(state, { type: 'reset' });
    expect(state).toEqual(INITIAL_ASSISTANT_STATE);
  });
});
