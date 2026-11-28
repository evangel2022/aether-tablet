/**
 * P0-5 Assistant run state machine.
 *
 * This is the single place that decides whether a plan may execute. The
 * invariant it exists to guarantee:
 *
 *   **A plan never runs unless the user explicitly confirmed it, and it runs at
 *   most once.**
 *
 * It is a pure reducer so the guarantee is testable without a DOM or timers.
 * The React layer holds this state and feeds it actions; the backend/creation
 * side effects live in the provider, which is driven only by the phases here.
 */

import { planFor, type Plan, type PlanRejection } from '@/lib/planner';
import {
  simulatePlan,
  timelineFor,
  type FailAtStep,
  type SimulatedEvent,
  type SimulationResult,
} from '@/lib/simulation';

/** Lifecycle of one Assistant request. */
export type AssistantPhase =
  | 'idle'
  /** A plan is shown and awaiting an explicit confirm or cancel. */
  | 'awaiting-confirmation'
  /** The user confirmed; the backend task is being created. */
  | 'creating-task'
  /** The Task exists; the simulated steps are running. */
  | 'executing'
  | 'completed'
  | 'failed'
  | 'cancelled'
  /** The request could not be planned. */
  | 'rejected';

export interface AssistantState {
  readonly phase: AssistantPhase;
  /** The prompt that produced the current plan. */
  readonly prompt: string;
  readonly plan: Plan | null;
  readonly rejection: PlanRejection | null;
  /** Task id returned by the backend, once created. */
  readonly taskId: string | null;
  /** Per-step results so far (live during execution). */
  readonly steps: SimulationResult['steps'];
  readonly result: SimulationResult | null;
  readonly timeline: readonly SimulatedEvent[];
  /** Set when creating the backend Task failed. */
  readonly error: string | null;
  /**
   * Monotonic counter incremented on every confirmation. Used to prove that a
   * repeated click cannot start a second run.
   */
  readonly confirmationCount: number;
}

export const INITIAL_ASSISTANT_STATE: AssistantState = {
  phase: 'idle',
  prompt: '',
  plan: null,
  rejection: null,
  taskId: null,
  steps: [],
  result: null,
  timeline: [],
  error: null,
  confirmationCount: 0,
};

export type AssistantAction =
  | { readonly type: 'submit'; readonly prompt: string }
  | { readonly type: 'confirm' }
  | { readonly type: 'cancel' }
  | { readonly type: 'task-created'; readonly taskId: string }
  | { readonly type: 'task-create-failed'; readonly message: string }
  | { readonly type: 'step'; readonly result: SimulationResult['steps'][number] }
  | { readonly type: 'finished'; readonly result: SimulationResult; readonly baseMs: number }
  | { readonly type: 'reset' };

/** Phases in which a new submit is refused (a run is already in flight). */
const BUSY_PHASES: readonly AssistantPhase[] = [
  'creating-task',
  'executing',
  'awaiting-confirmation',
];

/**
 * Apply an action. Pure: no side effects, no clock, no randomness.
 *
 * Illegal transitions are ignored (state returned unchanged) rather than
 * throwing, so a stray double-click or stale event cannot corrupt the run.
 */
export function assistantReducer(
  state: AssistantState,
  action: AssistantAction,
): AssistantState {
  switch (action.type) {
    case 'submit': {
      // Refuse to replace a plan or a run that is already in progress.
      if (BUSY_PHASES.includes(state.phase)) return state;
      const planned = planFor(action.prompt);
      if (!planned.ok) {
        return {
          ...INITIAL_ASSISTANT_STATE,
          phase: 'rejected',
          prompt: action.prompt,
          rejection: planned,
        };
      }
      return {
        ...INITIAL_ASSISTANT_STATE,
        phase: 'awaiting-confirmation',
        prompt: action.prompt,
        plan: planned.plan,
      };
    }

    case 'confirm': {
      // The ONLY transition that may start work, and only from the awaiting
      // phase. A repeated confirm is a no-op because the phase has moved on.
      if (state.phase !== 'awaiting-confirmation' || state.plan === null) {
        return state;
      }
      return {
        ...state,
        phase: 'creating-task',
        confirmationCount: state.confirmationCount + 1,
        steps: [],
        result: null,
        timeline: [],
        error: null,
      };
    }

    case 'cancel': {
      if (state.phase !== 'awaiting-confirmation') return state;
      return { ...state, phase: 'cancelled' };
    }

    case 'task-created': {
      // Only valid immediately after a confirmation.
      if (state.phase !== 'creating-task') return state;
      return { ...state, phase: 'executing', taskId: action.taskId };
    }

    case 'task-create-failed': {
      if (state.phase !== 'creating-task') return state;
      return { ...state, phase: 'failed', error: action.message };
    }

    case 'step': {
      if (state.phase !== 'executing') return state;
      return { ...state, steps: [...state.steps, action.result] };
    }

    case 'finished': {
      if (state.phase !== 'executing') return state;
      return {
        ...state,
        phase: action.result.ok ? 'completed' : 'failed',
        result: action.result,
        steps: action.result.steps,
        timeline: timelineFor(action.result, action.baseMs),
        error: action.result.ok
          ? null
          : (action.result.failureReason ?? 'Simulation failed'),
      };
    }

    case 'reset':
      return INITIAL_ASSISTANT_STATE;

    default:
      return state;
  }
}

/**
 * Run the deterministic simulation for a confirmed state.
 *
 * Extracted so the provider and the tests share one call path. Returns `null`
 * when the state is not executing (i.e. nothing was confirmed).
 */
export function runSimulation(state: AssistantState, failAt: FailAtStep) {
  if (state.phase !== 'executing' || state.plan === null) return null;
  return simulatePlan(state.plan, failAt);
}

/** True when a confirm button must be disabled because work already started. */
export function isConfirmDisabled(state: AssistantState): boolean {
  return state.phase !== 'awaiting-confirmation';
}
