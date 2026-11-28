import { ArrowUp, ListChecks, RotateCcw, Sparkles } from 'lucide-react';
import { useCallback, useEffect, useReducer, useRef, useState } from 'react';
import { AssistantPlanPreview } from '@/components/assistant/AssistantPlanPreview';
import { PageHeader } from '@/components/ui/PageHeader';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import {
  STEP_EVENT_TYPE,
  TERMINAL_EVENT_TYPE,
  viewFromEventPage,
  type BackendExecutionView,
} from '@/state/backend-execution';
import { useDesktop } from '@/state/desktop';
import {
  assistantReducer,
  INITIAL_ASSISTANT_STATE,
  isConfirmDisabled,
} from '@/state/assistant-run';
import { useTaskEngine } from '@/state/task-engine';
import { useWindows } from '@/state/windows';
import type { AgentId } from '@/types';

const SUGGESTIONS = [
  'assistant.composer.suggestion.files',
  'assistant.composer.suggestion.notes',
  'assistant.composer.suggestion.focus',
  'assistant.composer.suggestion.tasks',
] as const;

/** Agent used for Assistant-originated tasks. */
const ASSISTANT_AGENT_ID: AgentId = 'research';

/**
 * P0-6: how long to keep reading the backend journal before giving up.
 *
 * The Rust Runtime finishes a deterministic plan in milliseconds, so a handful
 * of attempts is ample. The bound exists so a Host that never answers cannot
 * leave the UI spinning and cannot be mistaken for a completed run.
 */
const POLL_INTERVAL_MS = 250;
const POLL_LIMIT = 20;

/**
 * P0-5 Assistant surface.
 *
 * The confirmation gate, duplicate protection, and simulation are all owned by
 * `assistant-run.ts`; this component only renders that state and forwards user
 * intent. Task creation goes through the active backend via
 * `createTaskViaBackend`, so demo and core behave differently but honestly.
 */
export function AssistantPage({ embedded = false }: { embedded?: boolean }) {
  const { t } = useI18n();
  const { navigate } = useDesktop();
  const { openApp } = useWindows();
  const {
    createTaskViaBackend,
    getTaskViaBackend,
    getTaskEventsViaBackend,
    backendKind,
    refresh,
  } = useTaskEngine();

  const [state, dispatch] = useReducer(assistantReducer, INITIAL_ASSISTANT_STATE);
  const [prompt, setPrompt] = useState('');
  const [failStepId, setFailStepId] = useState<string | null>(null);
  const [freshTask, setFreshTask] = useState<string | null>(null);
  // P0-6: everything below is read back from the backend journal.
  const [execution, setExecution] = useState<BackendExecutionView | null>(null);
  const [pollExhausted, setPollExhausted] = useState(false);
  const runStartedRef = useRef(false);

  const busy = state.phase === 'creating-task' || state.phase === 'executing';

  const submit = useCallback(() => {
    if (busy || prompt.trim() === '') return;
    dispatch({ type: 'submit', prompt });
  }, [busy, prompt]);

  /**
   * Confirm → create the Task through the backend → run the simulation.
   *
   * `confirmationCount` is incremented by the reducer exactly once; this effect
   * is keyed on the resulting phase and guarded by `runStartedRef`, so a double
   * click cannot create two Tasks.
   */
  useEffect(() => {
    if (state.phase !== 'creating-task') {
      runStartedRef.current = false;
      return;
    }
    if (runStartedRef.current) return;
    runStartedRef.current = true;

    const plan = state.plan;
    if (!plan) return;

    void (async () => {
      const created = await createTaskViaBackend({
        title: plan.title,
        description: state.prompt,
        agentId: ASSISTANT_AGENT_ID,
        scenario: 'success',
      });
      if (!created.ok) {
        dispatch({ type: 'task-create-failed', message: created.errorKey });
        return;
      }
      // P0-6: the Task now exists in the backend. The Rust Runtime owns the
      // execution from here; this component only reads it back. We hand the
      // task id to the reducer and let the reader effect below poll the journal.
      dispatch({ type: 'task-created', taskId: created.task.id });
    })();
  }, [state.phase, state.plan, state.prompt, createTaskViaBackend]);

  /**
   * P0-6: read the persisted execution state until the backend reports a
   * terminal outcome.
   *
   * Every value shown afterwards comes from this reader. There is no local
   * simulation and no locally invented step: if the backend has no journal the
   * view reports "unavailable", and if the backend never reaches a terminal
   * state the UI keeps showing `running` — it never claims success.
   */
  useEffect(() => {
    if (state.phase !== 'executing' || state.taskId === null) return;
    let active = true;
    let attempts = 0;

    const poll = async () => {
      if (!active) return;
      attempts += 1;
      const page = await getTaskEventsViaBackend(state.taskId!, () => active);
      if (!active) return;
      const view = viewFromEventPage(page);
      setExecution(view);
      if (view.outcome === 'completed' || view.outcome === 'failed') {
        dispatch({
          type: 'finished',
          result: {
            ok: view.outcome === 'completed',
            simulated: true,
            steps: view.steps.map((step) => ({
              stepId: step.stepId,
              title: step.stepName,
              outcome: step.status === 'failed' ? 'failed' : 'succeeded',
              summary: step.outputSummary,
            })),
            ...(view.failureReason === null ? {} : { failureReason: view.failureReason }),
            digest: view.resultSummary ?? 'unknown',
          },
          baseMs: 0,
        });
        return;
      }
      // Bounded polling: the deterministic runtime completes in milliseconds,
      // but a Host that is down must not spin forever.
      if (attempts < POLL_LIMIT) {
        timer = setTimeout(() => void poll(), POLL_INTERVAL_MS);
      } else {
        setPollExhausted(true);
      }
    };

    let timer: ReturnType<typeof setTimeout> | undefined;
    void poll();
    return () => {
      active = false;
      if (timer !== undefined) clearTimeout(timer);
    };
  }, [state.phase, state.taskId, getTaskEventsViaBackend]);

  /**
   * After a run finishes, re-read the Task from the backend.
   *
   * This is what proves the Task is genuinely persisted: the record shown on the
   * result page comes from a fresh backend read, not from the value we created
   * earlier.
   */
  useEffect(() => {
    if (state.phase !== 'completed' && state.phase !== 'failed') return;
    if (state.taskId === null) return;
    let active = true;
    void getTaskViaBackend(state.taskId).then((record) => {
      if (!active || record === null) return;
      // `TaskRecord` carries the authoritative revision inside `tags` (see
      // `taskRecordFromSnapshot`); read it back rather than re-deriving it.
      const revisionTag = record.tags
        .map((tag) => tag['en-US'])
        .find((value) => value.startsWith('rev '));
      setFreshTask(
        revisionTag === undefined
          ? record.status
          : `${record.status} · ${revisionTag}`,
      );
    });
    return () => {
      active = false;
    };
  }, [state.phase, state.taskId, getTaskViaBackend]);

  const openTasks = useCallback(() => {
    void refresh();
    if (embedded) openApp('tasks');
    else navigate('tasks');
  }, [embedded, navigate, openApp, refresh]);

  const reset = useCallback(() => {
    dispatch({ type: 'reset' });
    setPrompt('');
    setFreshTask(null);
    setFailStepId(null);
    setExecution(null);
    setPollExhausted(false);
  }, []);

  // P0-6: the timeline is the backend journal, never a locally built one.
  const timeline = execution?.timeline ?? [];

  return (
    <div className="aether-scroll h-full overflow-y-auto">
      <div className={cn('page-pad', embedded ? 'pb-5 pt-4' : 'pb-8 pt-6')}>
        {!embedded && (
          <PageHeader
            eyebrow={t('assistant.eyebrow')}
            title={t('assistant.title')}
            description={t('assistant.description')}
            actions={
              <>
                <span className="rounded-full bg-amber-500/12 px-2.5 py-1 text-[9px] font-semibold uppercase tracking-[0.08em] text-amber-700">
                  {t('assistant.simulationBadge')}
                </span>
                <span className="rounded-full border border-line/10 px-2.5 py-1 text-[9px] font-medium text-muted">
                  {backendKind === 'core'
                    ? t('assistant.backend.core')
                    : t('assistant.backend.demo')}
                </span>
              </>
            }
          />
        )}

        <div className="mt-4 grid grid-cols-1 gap-3.5">
          {/* ---- composer ---- */}
          <section
            aria-label={t('assistant.composer.aria')}
            className="rounded-[24px] border border-line/[0.075] bg-surface/45 p-4 backdrop-blur-xl"
          >
            <div className="flex items-center justify-between gap-2">
              <label
                htmlFor="assistant-prompt"
                className="text-[11.5px] font-semibold tracking-[-0.01em] text-ink"
              >
                {t('assistant.composer.label')}
              </label>
              <span className="text-[9px] text-muted">{t('assistant.simulationNotice')}</span>
            </div>
            <div className="mt-2.5 flex items-end gap-2">
              <textarea
                id="assistant-prompt"
                data-testid="assistant-input"
                value={prompt}
                onChange={(event) => setPrompt(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === 'Enter' && !event.shiftKey) {
                    event.preventDefault();
                    submit();
                  }
                }}
                placeholder={t('assistant.composer.placeholder')}
                rows={2}
                disabled={busy}
                className="min-h-[52px] w-full resize-none rounded-[16px] border border-line/10 bg-surface/70 px-3.5 py-2.5 text-[12px] leading-relaxed text-ink outline-none transition-colors duration-200 placeholder:text-muted/70 focus:border-accent/40 disabled:opacity-60"
              />
              <button
                type="button"
                data-testid="assistant-submit"
                onClick={submit}
                disabled={busy || prompt.trim() === ''}
                className="flex size-10 shrink-0 items-center justify-center rounded-full bg-accent text-white transition-all duration-200 ease-aether hover:brightness-95 active:scale-95 disabled:cursor-not-allowed disabled:opacity-40"
                aria-label={t('assistant.composer.submit')}
              >
                <ArrowUp className="size-4" strokeWidth={2.2} />
              </button>
            </div>

            <div className="mt-3 flex flex-wrap items-center gap-1.5">
              <span className="text-[9px] font-semibold uppercase tracking-[0.1em] text-muted">
                {t('assistant.composer.suggestions')}
              </span>
              {SUGGESTIONS.map((key) => (
                <button
                  key={key}
                  type="button"
                  disabled={busy}
                  onClick={() => setPrompt(t(key))}
                  className="rounded-full border border-line/[0.08] bg-surface/60 px-2.5 py-1 text-[9.5px] text-ink transition-colors duration-200 hover:border-line/15 hover:bg-surface/90 disabled:opacity-50"
                >
                  {t(key)}
                </button>
              ))}
            </div>
          </section>

          {/* ---- rejection ---- */}
          {state.phase === 'rejected' && state.rejection && (
            <section
              aria-label={t('assistant.rejection.aria')}
              data-testid="assistant-rejection"
              className="rounded-[24px] border border-amber-500/25 bg-amber-500/[0.07] p-4"
            >
              <div className="flex items-center gap-2">
                <Sparkles className="size-3.5 text-amber-700" strokeWidth={1.8} />
                <h2 className="text-[12px] font-semibold text-ink">
                  {t('assistant.rejection.title')}
                </h2>
              </div>
              <p className="mt-1.5 text-[11px] leading-relaxed text-ink/80">
                {state.rejection.reason === 'empty'
                  ? t('assistant.rejection.empty')
                  : state.rejection.reason === 'too-long'
                    ? t('assistant.rejection.tooLong')
                    : state.rejection.reason === 'unsafe-instruction'
                      ? t('assistant.rejection.unsafe')
                      : t('assistant.rejection.unrecognised')}
              </p>
              {state.rejection.fragment && (
                <p className="mt-1.5 text-[10px] text-muted">
                  {t('assistant.rejection.fragment')}:{' '}
                  <code className="rounded bg-surface/80 px-1 py-0.5 text-[10px] text-ink">
                    {state.rejection.fragment}
                  </code>
                </p>
              )}
            </section>
          )}

          {/* ---- plan preview / confirm gate ---- */}
          {state.phase === 'awaiting-confirmation' && state.plan && (
            <>
              <AssistantPlanPreview
                plan={state.plan}
                busy={isConfirmDisabled(state)}
                onConfirm={() => dispatch({ type: 'confirm' })}
                onCancel={() => dispatch({ type: 'cancel' })}
              />
              <div className="flex flex-wrap items-center gap-2 rounded-[16px] border border-line/[0.06] bg-surface/40 px-3 py-2">
                <label htmlFor="assistant-fail-step" className="text-[9.5px] text-muted">
                  {t('assistant.run.forceFailure')}
                </label>
                <select
                  id="assistant-fail-step"
                  data-testid="assistant-fail-step"
                  value={failStepId ?? ''}
                  onChange={(event) => setFailStepId(event.target.value || null)}
                  className="rounded-lg border border-line/10 bg-surface/70 px-2 py-1 text-[9.5px] text-ink outline-none"
                >
                  <option value="">—</option>
                  {state.plan.steps.map((step) => (
                    <option key={step.id} value={step.id}>
                      {step.title}
                    </option>
                  ))}
                </select>
              </div>
            </>
          )}

          {/* ---- cancelled ---- */}
          {state.phase === 'cancelled' && (
            <section
              data-testid="assistant-cancelled"
              className="rounded-[24px] border border-line/[0.08] bg-surface/50 p-4"
            >
              <h2 className="text-[12px] font-semibold text-ink">
                {t('assistant.state.cancelled.title')}
              </h2>
              <p className="mt-1 text-[11px] text-muted">{t('assistant.state.cancelled.body')}</p>
              <button
                type="button"
                onClick={reset}
                className="mt-3 rounded-full border border-line/10 px-3 py-1.5 text-[10px] font-medium text-ink hover:bg-surface/80"
              >
                {t('assistant.result.newRequest')}
              </button>
            </section>
          )}

          {/* ---- executing ---- */}
          {(state.phase === 'creating-task' || state.phase === 'executing') && (
            <section
              aria-label={t('assistant.run.aria')}
              data-testid="assistant-running"
              className="rounded-[24px] border border-line/[0.08] bg-surface/55 p-4"
            >
              <div className="flex items-center justify-between gap-2">
                <h2 className="text-[12px] font-semibold text-ink">{t('assistant.run.title')}</h2>
                <span className="rounded-full bg-amber-500/12 px-2 py-0.5 text-[8.5px] font-semibold uppercase tracking-[0.08em] text-amber-700">
                  {t('assistant.simulationBadge')}
                </span>
              </div>
              {state.taskId && (
                <p className="mt-1 text-[9.5px] text-muted">
                  {t('assistant.run.taskId')}:{' '}
                  <span data-testid="assistant-task-id" className="text-ink">
                    {state.taskId}
                  </span>
                </p>
              )}
              {state.phase === 'creating-task' && (
                <p className="mt-2 text-[10.5px] text-muted">{t('assistant.run.preparing')}</p>
              )}
              {/* P0-6: live step status, read from the backend journal. */}
              {execution !== null && execution.steps.length > 0 && (
                <ol
                  data-testid="assistant-live-steps"
                  className="mt-2.5 space-y-1.5"
                >
                  {execution.steps.map((step) => (
                    <li
                      key={step.stepId}
                      data-step-status={step.status}
                      className="flex items-start gap-2 text-[10.5px]"
                    >
                      <span
                        className={cn(
                          'mt-1 size-1.5 shrink-0 rounded-full',
                          step.status === 'failed'
                            ? 'bg-rose-500'
                            : step.status === 'succeeded'
                              ? 'bg-emerald-500'
                              : 'bg-accent/60',
                        )}
                      />
                      <span className="text-ink">
                        {step.stepOrder}. {step.stepName}
                      </span>
                      <span className="text-muted">{step.status}</span>
                    </li>
                  ))}
                </ol>
              )}
              {pollExhausted && (
                <p
                  data-testid="assistant-poll-exhausted"
                  className="mt-2 rounded-[12px] bg-amber-500/[0.09] p-2 text-[10px] text-amber-800"
                >
                  {t('assistant.run.pollExhausted')}
                </p>
              )}
            </section>
          )}

          {/* ---- backend failure before any simulation ran ---- */}
          {state.phase === 'failed' && state.result === null && (
            <section
              aria-label={t('assistant.state.error')}
              data-testid="assistant-result"
              data-outcome="failed"
              className="rounded-[24px] border border-rose-500/25 bg-rose-500/[0.06] p-4"
            >
              <h2 className="text-[12px] font-semibold text-ink">
                {t('assistant.state.error')}
              </h2>
              <p data-testid="assistant-error" className="mt-1 text-[10.5px] text-rose-700">
                {t('assistant.state.backendError')}: {state.error ?? '—'}
              </p>
              <button
                type="button"
                data-testid="assistant-new"
                onClick={reset}
                className="mt-3 inline-flex items-center gap-1.5 rounded-full border border-line/10 px-3 py-1.5 text-[10px] font-medium text-ink hover:bg-surface/80"
              >
                <RotateCcw className="size-3" strokeWidth={1.8} />
                {t('assistant.result.newRequest')}
              </button>
            </section>
          )}

          {/* ---- result ---- */}
          {state.result && (
            <section
              aria-label={t('assistant.result.aria')}
              data-testid="assistant-result"
              data-outcome={state.result.ok ? 'ok' : 'failed'}
              className={cn(
                'rounded-[24px] border p-4',
                state.result.ok
                  ? 'border-emerald-500/25 bg-emerald-500/[0.06]'
                  : 'border-rose-500/25 bg-rose-500/[0.06]',
              )}
            >
              <h2 className="text-[12px] font-semibold text-ink">
                {state.result.ok
                  ? t('assistant.result.completed')
                  : t('assistant.result.failed')}
              </h2>
              <p className="mt-1 text-[10px] text-muted">
                {t('assistant.result.finalResult')}: {state.result.digest}
              </p>
              {state.error && (
                <p data-testid="assistant-error" className="mt-1 text-[10.5px] text-rose-700">
                  {t('assistant.result.failureReason')}: {state.error}
                </p>
              )}

              <dl className="mt-3 space-y-1.5 text-[10px]">
                <div className="flex gap-2">
                  <dt className="w-24 shrink-0 text-muted">{t('assistant.result.taskId')}</dt>
                  <dd data-testid="assistant-result-task" className="text-ink">
                    {state.taskId ?? '—'}
                  </dd>
                </div>
                <div className="flex gap-2">
                  <dt className="w-24 shrink-0 text-muted">
                    {t('assistant.result.backendResult')}
                  </dt>
                  <dd data-testid="assistant-backend-result" className="text-ink">
                    {freshTask ?? t('assistant.result.backendResultUnavailable')}
                  </dd>
                </div>
                <div className="flex gap-2">
                  <dt className="w-24 shrink-0 text-muted">{t('assistant.result.timeline')}</dt>
                  <dd className="text-muted">
                    {execution?.available
                      ? `${timeline.length} events`
                      : t('assistant.result.timelineUnavailable')}
                  </dd>
                </div>
                <div className="flex gap-2">
                  <dt className="w-24 shrink-0 text-muted">
                    {t('assistant.result.executionSteps')}
                  </dt>
                  <dd data-testid="assistant-steps-source" className="text-ink">
                    {execution?.available
                      ? t('assistant.result.stepsFromBackend')
                      : t('assistant.result.backendResultUnavailable')}
                  </dd>
                </div>
              </dl>

              {/* P0-6: per-step status, read from backend journal events. */}
              {execution !== null && execution.steps.length > 0 && (
                <ol
                  data-testid="assistant-backend-steps"
                  className="mt-3 space-y-1.5 border-t border-line/[0.06] pt-2.5"
                >
                  {execution.steps.map((step) => (
                    <li
                      key={step.stepId}
                      data-step-status={step.status}
                      className="flex items-start gap-2 text-[10px]"
                    >
                      <span
                        className={cn(
                          'mt-1 size-1.5 shrink-0 rounded-full',
                          step.status === 'failed'
                            ? 'bg-rose-500'
                            : step.status === 'succeeded'
                              ? 'bg-emerald-500'
                              : 'bg-accent/60',
                        )}
                      />
                      <span className="text-ink">
                        {step.stepOrder}. {step.stepName}
                      </span>
                      <span className="text-muted">{step.status}</span>
                      {step.error && (
                        <span className="text-rose-700">— {step.error}</span>
                      )}
                    </li>
                  ))}
                </ol>
              )}

              {/* P0-6: the timeline is the backend journal, verbatim. */}
              {timeline.length > 0 && (
                <ol
                  data-testid="assistant-timeline"
                  className="mt-3 space-y-1 border-t border-line/[0.06] pt-2.5"
                >
                  {timeline.map((entry) => (
                    <li
                      key={entry.eventId}
                      data-event-type={entry.eventType}
                      className="flex items-center gap-2 text-[9.5px]"
                    >
                      <span
                        className={cn(
                          'size-1.5 shrink-0 rounded-full',
                          entry.eventType === TERMINAL_EVENT_TYPE
                            ? 'bg-emerald-500'
                            : entry.eventType === STEP_EVENT_TYPE
                              ? 'bg-accent/60'
                              : 'bg-muted/40',
                        )}
                      />
                      <span className="text-ink/80">{entry.eventType}</span>
                    </li>
                  ))}
                </ol>
              )}

              <div className="mt-3 flex flex-wrap gap-2">
                <button
                  type="button"
                  data-testid="assistant-new"
                  onClick={reset}
                  className="inline-flex items-center gap-1.5 rounded-full border border-line/10 px-3 py-1.5 text-[10px] font-medium text-ink hover:bg-surface/80"
                >
                  <RotateCcw className="size-3" strokeWidth={1.8} />
                  {t('assistant.result.newRequest')}
                </button>
                <button
                  type="button"
                  onClick={openTasks}
                  className="inline-flex items-center gap-1.5 rounded-full border border-line/10 px-3 py-1.5 text-[10px] font-medium text-ink hover:bg-surface/80"
                >
                  <ListChecks className="size-3" strokeWidth={1.8} />
                  {t('assistant.result.openTasks')}
                </button>
              </div>
            </section>
          )}

          {/* ---- idle empty state ---- */}
          {state.phase === 'idle' && (
            <section
              data-testid="assistant-empty"
              className="rounded-[24px] border border-dashed border-line/[0.1] bg-surface/30 p-6 text-center"
            >
              <p className="text-[11.5px] font-medium text-ink">
                {t('assistant.state.empty.title')}
              </p>
              <p className="mx-auto mt-1 max-w-[46ch] text-[10px] leading-relaxed text-muted">
                {t('assistant.state.empty.body')}
              </p>
            </section>
          )}
        </div>
      </div>
    </div>
  );
}
