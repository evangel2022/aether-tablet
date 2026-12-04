/**
 * P0-7.3 regression tests — the two defects in the Command Center screenshots.
 *
 * 1. The Command Center showed the plan status as `可审核` ("Ready for review"),
 *    implying a human approval step that does not exist. A confirmed plan goes
 *    straight into the execution queue.
 *
 * 2. A plan submitted from the Command Center never appeared in the Task list,
 *    because `runCommand` only built a local UI narrative and never called the
 *    backend. In `core` mode that left the Host with no Task at all.
 */
import { render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { enUS } from '@/i18n/messages/en';
import { zhCN } from '@/i18n/messages/zh';
import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { DemoDataProvider, useDemoData } from '@/state/demo-data';
import type { TaskExecutionOutcome } from '@/state/task-engine';
import type { TaskRecord } from '@/types';

/* ------------------------------------------------------------------ */
/*  ical: no review wording on the Command Center surface             */
/* ------------------------------------------------------------------ */

describe('P0-7.3: the Command Center never implies an approval step', () => {
  const REVIEW_KEYS = [
    'command.plan.status.ready',
    'command.step.ready.label',
    'command.task.due',
    'command.notification.title',
  ] as const;

  it('uses submission language, not review language, in English', () => {
    for (const key of REVIEW_KEYS) {
      const value = (enUS as Record<string, string>)[key];
      expect(value, key).toBeTruthy();
      expect(value.toLowerCase(), key).not.toMatch(/review|approv/);
    }
    expect(enUS['command.plan.status.ready']).toBe('Submitted');
  });

  it('uses submission language, not review language, in Chinese', () => {
    for (const key of REVIEW_KEYS) {
      const value = (zhCN as Record<string, string>)[key];
      expect(value, key).toBeTruthy();
      expect(value, key).not.toMatch(/审核|批准/);
    }
    expect(zhCN['command.plan.status.ready']).toBe('已提交');
  });

  it('does not describe the resulting task as a reviewable plan', () => {
    expect((enUS as Record<string, string>)['command.task.description']).not.toMatch(/review/i);
    expect((zhCN as Record<string, string>)['command.task.description']).not.toMatch(/审核/);
  });
});

/* ------------------------------------------------------------------ */
/*  Submitting from the Command Center must reach the backend         */
/* ------------------------------------------------------------------ */

let submitSpy: ReturnType<typeof vi.fn>;

function renderProvider(backendKind: 'demo' | 'core') {
  let api: ReturnType<typeof useDemoData> | null = null;
  function Probe() {
    api = useDemoData();
    return <span data-testid="ready" />;
  }
  render(
    <SettingsProvider>
      <I18nProvider>
        <DemoDataProvider
          tasks={[] as TaskRecord[]}
          appendTask={() => undefined}
          backendKind={backendKind}
          createHostTask={submitSpy as unknown as (input: {
            title: string;
            description: string;
          }) => Promise<TaskExecutionOutcome | null>}
        >
          <Probe />
        </DemoDataProvider>
      </I18nProvider>
    </SettingsProvider>,
  );
  return () => api;
}

beforeEach(() => {
  submitSpy = vi.fn(async () => ({ kind: 'submitted', agentRunId: 'agentrun-1' }));
});

describe('P0-7.3: Command Center submission reaches the backend', () => {
  it('submits a real Task when the backend is core', async () => {
    const engine = renderProvider('core');
    await waitFor(() => expect(screen.getByTestId('ready')).toBeTruthy());

    engine()!.runCommand('写一篇论文');

    await waitFor(() => expect(submitSpy).toHaveBeenCalledTimes(1));
    const payload = submitSpy.mock.calls[0][0] as { title: string; description: string };
    // The prompt is carried through so the Host Task is traceable to the input.
    expect(payload.description).toBe('写一篇论文');
    expect(payload.title.length).toBeGreaterThan(0);
  });

  it('still builds the local narrative run for immediate feedback', async () => {
    const engine = renderProvider('core');
    await waitFor(() => expect(screen.getByTestId('ready')).toBeTruthy());

    const run = engine()!.runCommand('写一篇论文');
    expect(run).not.toBeNull();
    expect(run!.steps.length).toBeGreaterThan(0);
  });

  it('does not call the backend in demo mode', async () => {
    const engine = renderProvider('demo');
    await waitFor(() => expect(screen.getByTestId('ready')).toBeTruthy());

    engine()!.runCommand('写一篇论文');
    // Give any stray async call a chance to fire.
    await new Promise((r) => setTimeout(r, 30));
    expect(submitSpy).not.toHaveBeenCalled();
  });

  it('ignores an empty prompt', async () => {
    const engine = renderProvider('core');
    await waitFor(() => expect(screen.getByTestId('ready')).toBeTruthy());

    expect(engine()!.runCommand('   ')).toBeNull();
    await new Promise((r) => setTimeout(r, 20));
    expect(submitSpy).not.toHaveBeenCalled();
  });
});
