/**
 * P0-5 deterministic simulated execution.
 *
 * Every step of a confirmed plan is executed by *simulating* it. Nothing here
 * touches the host: no process spawn, no filesystem, no network. The module is
 * pure data transformation plus a caller-supplied scheduler, so tests can drive
 * the clock without real timers.
 *
 * The simulation is honest about itself: every produced event and result carries
 * `simulated: true`, and the UI is required to label it. A caller cannot obtain a
 * result that claims to be a real host effect.
 */

import type { Plan } from '@/lib/planner';

/** Per-step simulated outcome. */
export type StepOutcome = 'succeeded' | 'failed';

export interface SimulatedStepResult {
  readonly stepId: string;
  readonly title: string;
  readonly outcome: StepOutcome;
  /** Deterministic, human-readable description of what the step "did". */
  readonly summary: string;
}

export interface SimulationResult {
  readonly ok: boolean;
  /** True always: this is a simulation, never a real host operation. */
  readonly simulated: true;
  readonly steps: readonly SimulatedStepResult[];
  /** Present only when `ok` is false. */
  readonly failureReason?: string;
  /** Deterministic digest shown on the result page. */
  readonly digest: string;
}

/**
 * Which step (by index) is forced to fail. `null` means the whole run succeeds.
 * Chosen by the caller, never inferred — so a deterministic test can exercise
 * the failure path exactly.
 */
export type FailAtStep = number | null;

/**
 * Decide whether a step fails. Deterministic: depends only on the plan and the
 * injected `failAt`.
 */
function stepFails(index: number, failAt: FailAtStep): boolean {
  return failAt !== null && index === failAt;
}

/**
 * Run the simulation for a plan.
 *
 * `onStep` is invoked once per completed step so the caller can drive observable
 * UI progress. It is *not* awaited to keep the pure core synchronous; the React
 * layer wraps this in its own scheduler.
 */
export function simulatePlan(
  plan: Plan,
  failAt: FailAtStep,
  onStep?: (result: SimulatedStepResult, index: number) => void,
): SimulationResult {
  const steps: SimulatedStepResult[] = [];
  let failureReason: string | undefined;

  for (const [index, step] of plan.steps.entries()) {
    if (stepFails(index, failAt)) {
      const failed: SimulatedStepResult = {
        stepId: step.id,
        title: step.title,
        outcome: 'failed',
        summary: `Simulated failure while executing "${step.title}". Nothing was changed on the host.`,
      };
      steps.push(failed);
      onStep?.(failed, index);
      failureReason = `Simulated step "${step.title}" reported failure.`;
      break;
    }
    const ok: SimulatedStepResult = {
      stepId: step.id,
      title: step.title,
      outcome: 'succeeded',
      summary: `Simulated "${step.title}": produced ${step.expectedOutput.toLowerCase()}.`,
    };
    steps.push(ok);
    onStep?.(ok, index);
  }

  const completed = steps.filter((s) => s.outcome === 'succeeded').length;
  const ok = failureReason === undefined;
  return {
    ok,
    simulated: true,
    steps,
    ...(failureReason === undefined ? {} : { failureReason }),
    digest: `${plan.intent}:${completed}/${plan.steps.length}:${ok ? 'ok' : 'failed'}`,
  };
}

/**
 * Choose the deterministic failure index for a prompt.
 *
 * P0-5 has no real executor, so a failure cannot come from the environment.
 * Instead the demo surface offers an explicit "force failure" control; this
 * helper only encodes that choice. It never guesses.
 */
export function failAtForStep(plan: Plan, stepId: string | null): FailAtStep {
  if (stepId === null) return null;
  const index = plan.steps.findIndex((step) => step.id === stepId);
  return index < 0 ? null : index;
}

/** Events produced by a simulation, in order. */
export interface SimulatedEvent {
  readonly at: number;
  readonly kind: 'step' | 'completed' | 'failed';
  readonly label: string;
  readonly simulated: true;
}

/**
 * Build the event timeline for a finished simulation.
 *
 * Times are synthetic (step index), not wall-clock, so the timeline is stable
 * across runs and can be asserted in tests.
 */
export function timelineFor(
  result: SimulationResult,
  baseMs: number,
): readonly SimulatedEvent[] {
  const events: SimulatedEvent[] = [];
  result.steps.forEach((step, index) => {
    events.push({
      at: baseMs + index,
      kind: 'step',
      label: `${step.outcome === 'failed' ? 'Failed' : 'Completed'}: ${step.title}`,
      simulated: true,
    });
  });
  events.push({
    at: baseMs + result.steps.length,
    kind: result.ok ? 'completed' : 'failed',
    label: result.ok ? 'Simulation finished' : 'Simulation stopped on failure',
    simulated: true,
  });
  return events;
}
