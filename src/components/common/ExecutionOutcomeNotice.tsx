import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import type { TaskExecutionOutcome } from '@/state/task-engine';

/**
 * P1-3A-9: report what the automatic AgentRun did, without overclaiming.
 *
 * Creating a Task in Core mode fires three writes -- Task, AgentRun, submit --
 * that are not a transaction. The four outcomes below are genuinely different
 * and a user needs to tell them apart:
 *
 * - `submitted`          the run reached the runtime and will execute;
 * - `run-create-failed`  the Task exists but nothing will *ever* execute;
 * - `run-submit-failed`  a run exists and can still be recovered;
 * - `demo`               no model is involved at all.
 *
 * Rendering these as one "something went wrong" banner would hide the only
 * difference that changes what the user can do next, so each gets its own
 * wording and tone.
 *
 * The tone follows the same rule the rest of the product uses: a model is only
 * ever involved in `submitted`, so that is the only outcome allowed to say the
 * agent runtime is working on it. `demo` says so explicitly rather than letting
 * a simulated completion read as real AI output.
 */
export function ExecutionOutcomeNotice({ outcome }: { outcome: TaskExecutionOutcome }) {
  const { t } = useI18n();

  const presentation = {
    submitted: {
      tone: 'accent',
      title: 'assistant.execution.submitted.title',
      body: 'assistant.execution.submitted.body',
    },
    'run-create-failed': {
      tone: 'danger',
      title: 'assistant.execution.runCreateFailed.title',
      body: 'assistant.execution.runCreateFailed.body',
    },
    'run-submit-failed': {
      tone: 'warning',
      title: 'assistant.execution.runSubmitFailed.title',
      body: 'assistant.execution.runSubmitFailed.body',
    },
    demo: {
      tone: 'neutral',
      title: 'assistant.execution.demo.title',
      body: 'assistant.execution.demo.body',
    },
  } as const;

  const view = presentation[outcome.kind];
  const frame = {
    accent: 'border-accent/25 bg-accent/[0.07] text-accent',
    danger: 'border-rose-500/30 bg-rose-500/[0.07] text-rose-800',
    warning: 'border-amber-500/30 bg-amber-500/[0.09] text-amber-800',
    neutral: 'border-line/15 bg-surface/60 text-muted',
  }[view.tone];

  const carriesReason =
    outcome.kind === 'run-create-failed' || outcome.kind === 'run-submit-failed';

  return (
    <section
      aria-label={t('assistant.execution.aria')}
      data-testid="execution-outcome"
      data-execution={outcome.kind}
      className={cn('rounded-[20px] border p-3.5', frame)}
    >
      <h2 className="text-[11.5px] font-semibold" data-testid="execution-outcome-title">
        {t(view.title)}
      </h2>
      <p
        className="mt-1 max-w-[60ch] text-[10px] leading-relaxed"
        data-testid="execution-outcome-body"
      >
        {t(view.body)}
      </p>
      {outcome.kind === 'run-submit-failed' && (
        <p className="mt-1.5 text-[9.5px]">
          {t('assistant.execution.runSubmitFailed.runId')}:{' '}
          <span data-testid="execution-outcome-run-id" className="font-mono">
            {outcome.agentRunId}
          </span>
        </p>
      )}
      {carriesReason && (
        <p
          className="mt-1.5 break-words text-[9.5px] opacity-80"
          data-testid="execution-outcome-reason"
        >
          {outcome.reason}
        </p>
      )}
    </section>
  );
}
