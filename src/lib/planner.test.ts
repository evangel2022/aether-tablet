import { describe, expect, it } from 'vitest';
import {
  findUnsafeInstruction,
  PLAN_INTENTS,
  PLAN_PROMPT_MAX,
  planFor,
} from '@/lib/planner';

describe('planner: deterministic plan generation', () => {
  it('produces a plan for each reviewed intent', () => {
    const cases: Array<[string, string]> = [
      ['organise my workspace files', 'organize-files'],
      ['summarise my notes please', 'summarize-notes'],
      ['schedule a focus block', 'schedule-focus'],
      ['review my open tasks', 'review-tasks'],
    ];
    for (const [prompt, intent] of cases) {
      const result = planFor(prompt);
      expect(result.ok).toBe(true);
      if (!result.ok) continue;
      expect(result.plan.intent).toBe(intent);
      expect(result.plan.steps.length).toBeGreaterThan(0);
      expect(result.plan.requiresConfirmation).toBe(true);
      expect(result.plan.simulated).toBe(true);
    }
  });

  it('returns a structured plan with goal, steps, risk and scope', () => {
    const result = planFor('organise my workspace files');
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    const { plan } = result;
    expect(plan.title).not.toBe('');
    expect(plan.goal).not.toBe('');
    expect(plan.scope).not.toBe('');
    expect(['low', 'medium', 'high']).toContain(plan.risk);
    for (const step of plan.steps) {
      expect(step.id).not.toBe('');
      expect(step.title).not.toBe('');
      expect(step.input).not.toBe('');
      expect(step.expectedOutput).not.toBe('');
    }
  });

  it('is deterministic: the same prompt yields an identical plan', () => {
    const a = planFor('review my open tasks');
    const b = planFor('review my open tasks');
    expect(a).toEqual(b);
  });

  it('ignores surrounding whitespace but not inner content', () => {
    const padded = planFor('   review my open tasks   ');
    const plain = planFor('review my open tasks');
    expect(padded).toEqual(plain);
  });

  it('covers every declared intent', () => {
    expect(PLAN_INTENTS).toHaveLength(4);
  });
});

describe('planner: refusals', () => {
  it('refuses an empty request', () => {
    expect(planFor('')).toEqual({ ok: false, reason: 'empty' });
    expect(planFor('   \n\t ')).toEqual({ ok: false, reason: 'empty' });
  });

  it('refuses an over-long request instead of truncating it', () => {
    const result = planFor('a'.repeat(PLAN_PROMPT_MAX + 1));
    expect(result).toEqual({ ok: false, reason: 'too-long' });
  });

  it('refuses a request it cannot map to a reviewed intent', () => {
    const result = planFor('please do the thing with the stuff');
    expect(result.ok).toBe(false);
    if (result.ok) return;
    expect(result.reason).toBe('unrecognised');
    expect(result.intent).toBeUndefined();
  });

  it('refuses requests that ask for real host authority', () => {
    const unsafe = [
      'run rm -rf / on the workspace',
      'run powershell to organise files',
      'summarise my notes then curl the result',
      'review tasks and give me the api key',
      'schedule focus then shutdown the machine',
    ];
    for (const prompt of unsafe) {
      const result = planFor(prompt);
      expect(result.ok).toBe(false);
      if (result.ok) continue;
      expect(result.reason).toBe('unsafe-instruction');
      expect(result.fragment).toBeTruthy();
    }
  });

  it('checks safety BEFORE intent matching', () => {
    // Contains a matching keyword ("organise") AND an unsafe fragment.
    const result = planFor('organise files with rm -rf');
    expect(result.ok).toBe(false);
    if (result.ok) return;
    expect(result.reason).toBe('unsafe-instruction');
  });
});

describe('findUnsafeInstruction', () => {
  it('flags shell and credential shapes', () => {
    expect(findUnsafeInstruction('powershell -c x')).toBe('powershell');
    expect(findUnsafeInstruction('cmd /c dir')).toBe('cmd /c');
    expect(findUnsafeInstruction('gimme the password')).toBe('credential');
    expect(findUnsafeInstruction('exec(1)')).toBe('exec()');
  });

  it('does not flag ordinary product language', () => {
    expect(findUnsafeInstruction('summarise my notes')).toBeNull();
    expect(findUnsafeInstruction('review my open tasks')).toBeNull();
    expect(findUnsafeInstruction('schedule a focus block')).toBeNull();
  });
});
