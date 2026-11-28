import { describe, expect, it, vi } from 'vitest';
import { planFor, type Plan } from '@/lib/planner';
import { failAtForStep, simulatePlan, timelineFor } from '@/lib/simulation';

function plan(intentPrompt: string): Plan {
  const result = planFor(intentPrompt);
  if (!result.ok) throw new Error(`expected a plan for ${intentPrompt}`);
  return result.plan;
}

describe('simulation: success path', () => {
  it('runs every step and reports success', () => {
    const p = plan('organise my workspace files');
    const result = simulatePlan(p, null);
    expect(result.ok).toBe(true);
    expect(result.simulated).toBe(true);
    expect(result.steps).toHaveLength(p.steps.length);
    expect(result.steps.every((s) => s.outcome === 'succeeded')).toBe(true);
    expect(result.failureReason).toBeUndefined();
  });

  it('is deterministic for the same input', () => {
    const p = plan('review my open tasks');
    expect(simulatePlan(p, null)).toEqual(simulatePlan(p, null));
  });

  it('reports each step to the caller exactly once, in order', () => {
    const p = plan('summarise my notes');
    const seen: string[] = [];
    simulatePlan(p, null, (step, index) => {
      expect(index).toBe(seen.length);
      seen.push(step.stepId);
    });
    expect(seen).toEqual(p.steps.map((s) => s.id));
  });

  it('never claims to have touched the host', () => {
    const result = simulatePlan(plan('schedule a focus block'), null);
    for (const step of result.steps) {
      expect(step.summary.toLowerCase()).toContain('simulated');
    }
  });
});

describe('simulation: failure path', () => {
  it('stops at the forced step and reports the reason', () => {
    const p = plan('organise my workspace files');
    const result = simulatePlan(p, 1);
    expect(result.ok).toBe(false);
    expect(result.steps).toHaveLength(2);
    expect(result.steps[0].outcome).toBe('succeeded');
    expect(result.steps[1].outcome).toBe('failed');
    expect(result.failureReason).toContain('reported failure');
    expect(result.simulated).toBe(true);
  });

  it('does not run steps after the failing one', () => {
    const p = plan('organise my workspace files');
    const result = simulatePlan(p, 0);
    expect(result.steps).toHaveLength(1);
    expect(result.steps[0].outcome).toBe('failed');
  });

  it('failAtForStep maps a step id to its index and rejects unknown ids', () => {
    const p = plan('review my open tasks');
    expect(failAtForStep(p, p.steps[1].id)).toBe(1);
    expect(failAtForStep(p, null)).toBeNull();
    expect(failAtForStep(p, 'nope')).toBeNull();
  });
});

describe('timeline', () => {
  it('emits one event per step plus a terminal event', () => {
    const p = plan('review my open tasks');
    const result = simulatePlan(p, null);
    const timeline = timelineFor(result, 100);
    expect(timeline).toHaveLength(p.steps.length + 1);
    expect(timeline.at(-1)?.kind).toBe('completed');
    expect(timeline.every((e) => e.simulated)).toBe(true);
  });

  it('marks the terminal event as failed when the run failed', () => {
    const p = plan('review my open tasks');
    const timeline = timelineFor(simulatePlan(p, 0), 0);
    expect(timeline.at(-1)?.kind).toBe('failed');
  });
});

describe('simulation: no host capability', () => {
  it('does not call any timer or global side effect', () => {
    const timeoutSpy = vi.spyOn(globalThis, 'setTimeout');
    simulatePlan(plan('review my open tasks'), null);
    expect(timeoutSpy).not.toHaveBeenCalled();
    timeoutSpy.mockRestore();
  });
});
