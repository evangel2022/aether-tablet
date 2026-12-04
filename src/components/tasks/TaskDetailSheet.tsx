import { FlaskConical } from 'lucide-react';
import { useEffect, useMemo, useState, type ReactNode } from 'react';
import { getAgent } from '@/data/agents';
import { AgentAvatar } from '@/components/common/AgentAvatar';
import { PriorityBadge, TaskStatusBadge } from '@/components/common/StatusBadge';
import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { DetailSheet } from '@/components/ui/DetailSheet';
import { Progress } from '@/components/ui/Progress';
import { TaskStepTimeline } from '@/components/tasks/TaskStepTimeline';
import { AgentResultPanel, type AgentResultLoadState } from '@/components/agents/AgentResultPanel';
import { sharedBackend } from '@/core/backend';
import { useI18n } from '@/i18n';
import {
  describeBackendError,
  isRevisionConflict,
  useOptionalAgentRunCancellation,
  useOptionalTaskExecutions,
  useOptionalTaskJournal,
} from '@/state/task-engine';
import type { TaskExecutionRecord } from '@/state/task-engine';
import type { AgentRunSnapshot, TaskEventPage, TaskEventRecord } from '@/core/backend/types';
import type { TaskExecutionEvent, TaskRecord, TaskStatus } from '@/types';

interface TaskDetailSheetProps {
  task: TaskRecord | null;
  open: boolean;
  onClose: () => void;
  onStart?: (taskId: string) => void;
  onCancel?: (taskId: string) => void;
  /**
   * Override the journal reader.
   *
   * Production leaves this unset and the sheet uses the engine's reader. It is
   * accepted here so a caller (and a test) can supply a known page without
   * standing up a whole engine -- the sheet is otherwise awkward to exercise in
   * isolation, which is why its history was untested when D2 shipped.
   */
  journalReader?: (taskId: string) => Promise<TaskEventPage | null>;
  /** Same escape hatch for the execution list (P1-3A-15). */
  executionReader?: (taskId: string) => Promise<TaskExecutionRecord[] | null>;
}

const STATUS_LABEL_KEYS = {
  queued: 'status.queued',
  running: 'status.running',
  review: 'status.review',
  completed: 'status.completed',
  cancelled: 'status.cancelled',
  failed: 'status.failed',
} as const;

/** Task statuses a journal event may name, used to reject arbitrary strings. */
const KNOWN_STATUSES = new Set<string>(Object.keys(STATUS_LABEL_KEYS));

/**
 * Translate one persisted journal event into the row this sheet renders.
 *
 * P1-3A-14 (D2). The Core records these durably in `task_events`; the sheet used
 * to receive a hardcoded empty list and could only ever say "0 events".
 *
 * The mapping is deliberately conservative:
 *
 *  * the event id, type and timestamp come straight from the record, so the
 *    order on screen is the order the Core committed;
 *  * a transition event becomes a `status` row, everything else a `log` row --
 *    an unrecognised `event_type` is still shown rather than dropped, because
 *    silently hiding history is what the previous behaviour did;
 *  * `detail` is untrusted JSON from a column, so the status is only taken from
 *    it when it is one of the known statuses. Nothing is invented to fill a gap.
 */
function toExecutionEvent(record: TaskEventRecord): TaskExecutionEvent {
  const detail =
    record.detail && typeof record.detail === 'object'
      ? (record.detail as Record<string, unknown>)
      : undefined;
  const rawStatus = typeof detail?.status === 'string' ? detail.status : undefined;
  const status =
    rawStatus && KNOWN_STATUSES.has(rawStatus) ? (rawStatus as TaskStatus) : undefined;
  const isTransition = record.event_type === 'task.transitioned' || record.event_type === 'task.created';
  return {
    id: record.event_id,
    kind: isTransition ? 'status' : 'log',
    ...(status ? { status } : {}),
    message: { 'zh-CN': record.event_type, 'en-US': record.event_type },
    atMs: record.created_at_ms,
  };
}

/**
 * The journal events for one Task, or `null` while they are unknown.
 *
 * `null` distinguishes "still loading / could not be read" from "the Core has
 * recorded none", which is a real and different state. Only a successful read
 * that returned an empty page becomes `[]`.
 */
function useTaskJournalEvents(
  task: TaskRecord | null,
  override?: (taskId: string) => Promise<TaskEventPage | null>,
): TaskEventRecord[] | null {
  const fromEngine = useOptionalTaskJournal();
  const getTaskEventsViaBackend = override ?? fromEngine;
  const [records, setRecords] = useState<TaskEventRecord[] | null>(null);
  const taskId = task?.id ?? null;

  useEffect(() => {
    if (!taskId) {
      setRecords(null);
      return;
    }
    // No engine in scope (standalone preview / presentational test): the history
    // is unknown, not empty.
    if (!getTaskEventsViaBackend) {
      setRecords(null);
      return;
    }
    // A demo Task has no Core journal to read; its events are simulated in the
    // browser and already carried on the record.
    if (!task?.hostBacked) {
      setRecords(null);
      return;
    }
    let cancelled = false;
    setRecords(null);
    void (async () => {
      const page = await getTaskEventsViaBackend(taskId);
      if (cancelled) return;
      // A failed read yields `null` from the engine; keep it `null` so the UI
      // reports "unavailable" instead of "no events".
      setRecords(page ? page.events : null);
    })();
    return () => {
      cancelled = true;
    };
  }, [taskId, task?.hostBacked, getTaskEventsViaBackend]);

  return records;
}

function SectionLabel({ children }: { children: string }) {
  return (
    <h3 className="text-[10px] font-semibold uppercase tracking-[0.12em] text-muted">
      {children}
    </h3>
  );
}

function MetaRow({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="flex items-start justify-between gap-4 py-2.5">
      <dt className="shrink-0 text-[11px] text-muted">{label}</dt>
      <dd className="min-w-0 text-right text-[11.5px] font-medium text-ink-2">{children}</dd>
    </div>
  );
}

/**
 * Read-only execution history rendered from the authoritative `task.events`
 * recorded by the Task Engine. Nothing is synthesised here: if the task has no
 * events, an empty state is shown.
 */
/**
 * The recorded executions of one Task, plus whether they could be read at all.
 *
 * Three outcomes are kept apart on purpose:
 *   * a list            -- the Core answered (possibly with zero runs)
 *   * `unavailable`     -- there is no reader, or the read failed
 * A demo Task has no AgentRuns, so it always reports "no executions" rather
 * than "unavailable".
 */
function useTaskExecutions(
  task: TaskRecord | null,
  override?: (taskId: string) => Promise<TaskExecutionRecord[] | null>,
  // P1-3A-32: a bumped counter re-runs the read, so a cancellation view replaces
  // its own copy with whatever the Core now says.
  reloadToken = 0,
): { executions: TaskExecutionRecord[] | null; executionsUnavailable: boolean } {
  const fromEngine = useOptionalTaskExecutions();
  const reader = override ?? fromEngine;
  const [executions, setExecutions] = useState<TaskExecutionRecord[] | null>(null);
  const [unavailable, setUnavailable] = useState(false);
  const taskId = task?.id ?? null;
  const hostBacked = task?.hostBacked ?? false;

  useEffect(() => {
    if (!taskId) {
      setExecutions(null);
      setUnavailable(false);
      return;
    }
    // Not a Core record: there is nothing to read, and that is not a failure.
    if (!hostBacked) {
      setExecutions([]);
      setUnavailable(false);
      return;
    }
    if (!reader) {
      setExecutions(null);
      setUnavailable(true);
      return;
    }
    let cancelled = false;
    setExecutions(null);
    setUnavailable(false);
    void (async () => {
      const records = await reader(taskId);
      if (cancelled) return;
      // A failed read keeps the panel honest: "unavailable", never "no runs".
      setExecutions(records);
      setUnavailable(records === null);
    })();
    return () => {
      cancelled = true;
    };
  }, [taskId, hostBacked, reader, reloadToken]);

  return { executions, executionsUnavailable: unavailable };
}

/** Human-readable status for one recorded execution. */
/**
 * One badge line for a recorded execution, resolved by priority (P1-3A-27).
 *
 * Before this, every status that was not terminal collapsed onto
 * `tasks.execution.status.running`, so `created`, `planning`, `ready` and
 * `verifying` all claimed to be *executing* and a cancellation request was
 * invisible. The recovery marker was not read at all, so a run the Core had
 * parked as `outcome_unknown` looked identical to one that was happily running.
 *
 * The order is deliberate and matters:
 *
 *   1. `cancelled` -- a settled terminal state outranks any marker left behind.
 *   2. `outcome_unknown` -- the Core could not establish what the attempt
 *      produced. This outranks a plain `running` (the attempt is not running any
 *      more; the Row just cannot say what happened) and outranks a pending
 *      cancellation (the request was never confirmed). Showing it as either
 *      would assert something the Core explicitly refuses to assert.
 *   3. `running` + `cancel_requested` -- a stop was asked for and not yet
 *      observed. Not `cancelled`: the executor has to confirm it.
 *   4. every remaining status by its own meaning.
 */
function executionBadgeKey(execution: TaskExecutionRecord): string {
  // 1. A settled cancellation is final, whatever marker is attached to it.
  if (execution.status === 'cancelled') return 'tasks.execution.status.cancelled';
  // 2. The Core could not establish the outcome. Never a stop, never a failure.
  //
  // P1-3A-34: a run can be parked here *and* still carry a cancellation request
  // -- that is exactly what a Host restart leaves behind for a run the user had
  // already asked to stop. The outcome is still unknown (the attempt may have
  // run), so this must not become "cancelled"; but dropping the request would
  // hide that the user already asked. Both facts are stated.
  if (execution.recoveryState === 'outcome_unknown') {
    if (execution.cancelRequested) {
      return 'tasks.execution.status.outcomeUnknownCancelled';
    }
    return 'tasks.execution.status.outcomeUnknown';
  }
  // 3. A request that the executor has not confirmed yet.
  if (execution.status === 'running' && execution.cancelRequested) {
    return 'tasks.execution.status.cancelPending';
  }
  switch (execution.status) {
    case 'running':
      return 'tasks.execution.status.running';
    case 'created':
      return 'tasks.execution.status.created';
    case 'planning':
      return 'tasks.execution.status.planning';
    case 'ready':
      return 'tasks.execution.status.ready';
    case 'verifying':
      return 'tasks.execution.status.verifying';
    case 'completed':
      return 'tasks.execution.status.completed';
    case 'failed':
      return 'tasks.execution.status.failed';
    case 'paused':
      return 'tasks.execution.status.paused';
    default:
      // A status this build does not know: show the raw value rather than
      // inventing a friendlier one.
      return '';
  }
}

/**
 * Whether a run can honestly be described as *finished* (P1-3A-27).
 *
 * `resultState === 'none'` only says no result document was stored. That is the
 * whole story for a completed run with nothing saved, but for a run that is
 * still executing -- or whose outcome the Core could not establish -- the same
 * sentence ("completed, but no result was saved") asserts an ending that has not
 * happened. `true` here means the "no result saved" line may be shown.
 */
function isSettledWithoutResult(execution: TaskExecutionRecord): boolean {
  // Parked by recovery: the Core does not know whether the attempt finished.
  if (execution.recoveryState === 'outcome_unknown') return false;
  // A cancellation request is not an ending.
  if (execution.status === 'running' && execution.cancelRequested) return false;
  switch (execution.status) {
    case 'completed':
    case 'failed':
    case 'cancelled':
      return true;
    default:
      // created / planning / ready / running / verifying / paused: the run has
      // not ended, so it cannot be "finished without a result".
      return false;
  }
}

/**
 * What actually ran, per execution (P1-3A-15).
 *
 * The Task row cannot answer this: its `provenance` names the *creator*. The
 * only honest sources are the AgentRun and its delivered result, so each row
 * here is one run and the values on it come from that run's own result.
 *
 * A Task may have been executed several times (the schema allows N runs, only
 * capping the number of concurrent ones), so this is deliberately a list. Showing
 * one "model" for the whole Task would silently pick whichever run happened to
 * be fetched.
 *
 * Missing values are shown as missing. `model_id` in particular is not inferred
 * from the provider, from another run, or from the content.
 */
function TaskExecutionSources({
  executions,
  unavailable,
  cancellation,
}: {
  executions: TaskExecutionRecord[] | null;
  unavailable: boolean;
  cancellation:
    | {
        cancelAgentRun: (agentRunId: string, expectedRevision: number) => Promise<AgentRunSnapshot | null>;
      }
    | undefined;
}) {
  const { t } = useI18n();

  // P1-3A-32: which row is awaiting confirmation, which is in flight, and what
  // the Host last said. All three are keyed by the run id so a cancellation can
  // never be attributed to a different row.
  const [confirmingRunId, setConfirmingRunId] = useState<string | null>(null);
  const [pendingRunId, setPendingRunId] = useState<string | null>(null);
  const [cancelError, setCancelError] = useState<{
    runId: string;
    message: string;
    // P1-3A-35: a revision conflict is not a plain failure -- the panel has been
    // re-read, and the user has to look at the new state before trying again.
    conflict: boolean;
  } | null>(null);
  const [submittedRunId, setSubmittedRunId] = useState<string | null>(null);

  /**
   * Send the stop request for exactly one run (P1-3A-32).
   *
   * `expectedRevision` is the revision this row was rendered from, so a panel
   * holding a stale copy is refused by the Host instead of acting on it. A
   * successful response is reported as "request submitted", never as "cancelled":
   * the status shown afterwards is whatever the Core re-read says, and the
   * Runtime is the only thing that turns it into `cancelled`.
   */
  const submitCancellation = async (execution: TaskExecutionRecord) => {
    if (!cancellation || pendingRunId) return;
    const runId = execution.agentRunId;
    setPendingRunId(runId);
    setCancelError(null);
    try {
      const snapshot = await cancellation.cancelAgentRun(runId, execution.revision);
      if (snapshot === null) {
        // The backend has no AgentRun cancellation at all. Say so; never fake it.
        setCancelError({
          runId,
          message: t('tasks.execution.cancel.unavailable'),
          conflict: false,
        });
      } else {
        setSubmittedRunId(runId);
      }
    } catch (error) {
      // Keep the Host's own words, and say when the panel was refreshed.
      //
      // A revision conflict means this row was stale: the engine has already
      // re-read it (P1-3A-35), the cancellation was NOT sent again, and the user
      // must look at the refreshed state and decide afresh.
      setCancelError({
        runId,
        message: describeBackendError(error),
        conflict: isRevisionConflict(error),
      });
    } finally {
      setPendingRunId(null);
      setConfirmingRunId(null);
    }
  };

  return (
    <div className="mt-5" data-testid="task-execution-sources">
      <div className="flex items-center justify-between gap-3">
        <SectionLabel>{t('tasks.execution.title')}</SectionLabel>
        {executions ? (
          <span className="text-[10px] font-medium tabular-nums text-muted">
            {t('tasks.execution.count', { count: executions.length })}
          </span>
        ) : null}
      </div>

      {/* P1-3A-30: the Task's own status (above) and these execution records are
          two independent lifecycles. Without saying so, a completed Task sitting
          above an "outcome unknown" run reads as a contradiction. */}
      <p
        data-testid="task-execution-independent-note"
        className="mt-2 text-[10.5px] leading-relaxed text-muted/90"
      >
        {t('tasks.execution.independentNote')}
      </p>

      {unavailable ? (
        <div
          data-testid="task-execution-sources-unavailable"
          className="mt-3 rounded-[17px] border border-dashed border-line/15 px-3.5 py-3"
        >
          <p className="text-[11px] leading-relaxed text-muted">
            {t('tasks.execution.unavailable')}
          </p>
        </div>
      ) : executions && executions.length === 0 ? (
        <div
          data-testid="task-execution-sources-empty"
          className="mt-3 rounded-[17px] border border-dashed border-line/15 px-3.5 py-3"
        >
          <p className="text-[11px] leading-relaxed text-muted">{t('tasks.execution.empty')}</p>
        </div>
      ) : (
        <ul className="mt-3 flex flex-col gap-2" data-testid="task-execution-sources-list">
          {newestFirst(executions ?? []).map((execution, index, orderedRuns) => {
            const statusKey = executionBadgeKey(execution);
            // Only label the newest slot when there is something to contrast it
            // with: a single run needs no "Latest" ornament, and no run is ever
            // "Earlier" when it is the only one.
            const isNewest = index === 0 && orderedRuns.length > 1;
            const isEarlier = index > 0;
            const isActive = isActiveExecution(execution);
            const executorKey = execution.executorKind
              ? execution.executorKind === 'llm'
                ? 'tasks.execution.executor.llm'
                : execution.executorKind === 'deterministic'
                  ? 'tasks.execution.executor.deterministic'
                  : null
              : null;
            return (
              <li
                key={execution.agentRunId}
                data-testid={`task-execution-${execution.agentRunId}`}
                className="rounded-[17px] border border-line/[0.07] bg-line/[0.02] px-3.5 py-3"
              >
                <div className="flex flex-wrap items-center gap-2 text-[10.5px] text-muted">
                  <span className="font-mono text-[10px]">{execution.agentRunId}</span>
                  <span
                    className="rounded-full bg-line/[0.06] px-2 py-[2px] text-[9.5px] font-medium uppercase tracking-[0.04em]"
                    data-testid="task-execution-status"
                  >
                    {statusKey ? t(statusKey as never) : execution.status}
                  </span>
                  {isNewest ? (
                    <span
                      data-testid="task-execution-latest"
                      className="rounded-full bg-accent/10 px-2 py-[2px] text-[9.5px] font-medium tracking-[0.04em] text-accent-strong"
                    >
                      {t('tasks.execution.tag.latest')}
                    </span>
                  ) : null}
                  {isEarlier ? (
                    <span
                      data-testid="task-execution-earlier"
                      className="rounded-full bg-line/[0.04] px-2 py-[2px] text-[9.5px] font-medium tracking-[0.04em] text-muted"
                    >
                      {t('tasks.execution.tag.earlier')}
                    </span>
                  ) : null}
                  {isActive ? (
                    <span
                      data-testid="task-execution-active"
                      className="rounded-full bg-amber-500/10 px-2 py-[2px] text-[9.5px] font-medium tracking-[0.04em] text-amber-300"
                    >
                      {t('tasks.execution.tag.active')}
                    </span>
                  ) : null}
                </div>

                {/* P1-3A-32: cancelling one execution record.
                    Everything here is keyed by `execution.agentRunId`, so a stop
                    can only ever be sent for the row it was requested on. */}
                {(() => {
                  const runId = execution.agentRunId;
                  const isPending = pendingRunId === runId;
                  const isConfirming = confirmingRunId === runId;
                  const rowError = cancelError?.runId === runId ? cancelError.message : null;
                  const rowConflict = cancelError?.runId === runId ? cancelError.conflict : false;
                  const wasSubmitted = submittedRunId === runId;

                  // The Core has the request on record: say so and offer nothing
                  // that could send it twice.
                  if (execution.cancelRequested || wasSubmitted) {
                    return (
                      <p
                        data-testid="task-execution-cancel-submitted"
                        className="mt-2 text-[10.5px] leading-relaxed text-amber-300/90"
                      >
                        {t('tasks.execution.cancel.submitted')}
                        <span className="block text-muted/80">
                          {t('tasks.execution.cancel.submittedHint')}
                        </span>
                      </p>
                    );
                  }

                  if (!cancellation || !canCancelExecution(execution)) {
                    return rowError ? (
                      <p
                        data-testid="task-execution-cancel-error"
                        className="mt-2 text-[10.5px] leading-relaxed text-danger"
                      >
                        {rowConflict
                              ? t('tasks.execution.cancel.conflictReloaded')
                              : t('tasks.execution.cancel.failed')}
                        <span className="ml-1 font-mono text-[10px]">{rowError}</span>
                      </p>
                    ) : null;
                  }

                  if (isConfirming) {
                    return (
                      <div
                        data-testid="task-execution-cancel-confirm"
                        className="mt-2 rounded-[13px] border border-line/15 bg-line/[0.03] px-3 py-2.5"
                      >
                        <p className="text-[11px] font-medium text-ink">
                          {t('tasks.execution.cancel.confirmTitle')}
                        </p>
                        <p className="mt-1 text-[10.5px] leading-relaxed text-muted">
                          {t('tasks.execution.cancel.confirmBody')}
                        </p>
                        <div className="mt-2 flex items-center gap-2">
                          <button
                            type="button"
                            data-testid="task-execution-cancel-submit"
                            disabled={isPending}
                            onClick={() => void submitCancellation(execution)}
                            className="rounded-full border border-amber-400/40 bg-amber-500/10 px-2.5 py-1 text-[10.5px] font-medium text-amber-200 disabled:opacity-50"
                          >
                            {isPending
                              ? t('tasks.execution.cancel.submitting')
                              : t('tasks.execution.cancel.confirm')}
                          </button>
                          <button
                            type="button"
                            data-testid="task-execution-cancel-dismiss"
                            disabled={isPending}
                            onClick={() => setConfirmingRunId(null)}
                            className="rounded-full border border-line/15 px-2.5 py-1 text-[10.5px] font-medium text-ink-2 disabled:opacity-50"
                          >
                            {t('tasks.execution.cancel.dismiss')}
                          </button>
                        </div>
                        {rowError ? (
                          <p
                            data-testid="task-execution-cancel-error"
                            className="mt-2 text-[10.5px] leading-relaxed text-danger"
                          >
                            {rowConflict
                              ? t('tasks.execution.cancel.conflictReloaded')
                              : t('tasks.execution.cancel.failed')}
                            <span className="ml-1 font-mono text-[10px]">{rowError}</span>
                          </p>
                        ) : null}
                      </div>
                    );
                  }

                  return (
                    <>
                      <button
                        type="button"
                        data-testid="task-execution-cancel"
                        disabled={isPending}
                        onClick={() => {
                          setCancelError(null);
                          setConfirmingRunId(runId);
                        }}
                        className="mt-2 rounded-full border border-line/15 px-2.5 py-1 text-[10.5px] font-medium text-ink-2 transition hover:border-amber-400/40 hover:text-amber-200 disabled:opacity-50"
                      >
                        {isPending
                          ? t('tasks.execution.cancel.submitting')
                          : t('tasks.execution.cancel.action')}
                      </button>
                      {rowError ? (
                        <p
                          data-testid="task-execution-cancel-error"
                          className="mt-2 text-[10.5px] leading-relaxed text-danger"
                        >
                          {rowConflict
                              ? t('tasks.execution.cancel.conflictReloaded')
                              : t('tasks.execution.cancel.failed')}
                          <span className="ml-1 font-mono text-[10px]">{rowError}</span>
                        </p>
                      ) : null}
                    </>
                  );
                })()}


                <dl className="mt-2 flex flex-col gap-1 text-[11px] leading-relaxed text-ink-2">
                  {/* executor_kind is present whenever a result exists; without
                      one the run simply has no venue to report. */}
                  {executorKey ? (
                    <div className="flex gap-2" data-testid="task-execution-executor">
                      <dt className="text-muted">{t('tasks.execution.field.executor')}</dt>
                      <dd>{t(executorKey as never)}</dd>
                    </div>
                  ) : null}

                  {execution.providerId ? (
                    <div className="flex gap-2" data-testid="task-execution-provider">
                      <dt className="text-muted">{t('tasks.execution.field.provider')}</dt>
                      <dd className="font-mono text-[10.5px]">{execution.providerId}</dd>
                    </div>
                  ) : null}

                  {execution.modelId ? (
                    <div className="flex gap-2" data-testid="task-execution-model">
                      <dt className="text-muted">{t('tasks.execution.field.model')}</dt>
                      <dd className="font-mono text-[10.5px]">{execution.modelId}</dd>
                    </div>
                  ) : null}

                  {execution.inputTokens !== null || execution.outputTokens !== null ? (
                    <div className="flex gap-2" data-testid="task-execution-tokens">
                      <dt className="text-muted">{t('tasks.execution.field.tokens')}</dt>
                      <dd className="tabular-nums">
                        {t('tasks.execution.tokens', {
                          input: execution.inputTokens ?? 0,
                          output: execution.outputTokens ?? 0,
                        })}
                      </dd>
                    </div>
                  ) : null}

                  {execution.latencyMs !== null ? (
                    <div className="flex gap-2" data-testid="task-execution-latency">
                      <dt className="text-muted">{t('tasks.execution.field.latency')}</dt>
                      <dd className="tabular-nums">
                        {t('tasks.execution.latency', { ms: execution.latencyMs })}
                      </dd>
                    </div>
                  ) : null}

                  {execution.failureCode ? (
                    <div className="flex gap-2" data-testid="task-execution-failure">
                      <dt className="text-muted">{t('tasks.execution.field.failure')}</dt>
                      <dd className="font-mono text-[10.5px] text-danger">{execution.failureCode}</dd>
                    </div>
                  ) : null}

                  {/* Three distinct outcomes, never collapsed into "no result".
                      P1-3A-27: and only a *settled* run may be described as
                      finished-without-a-result. A running, cancelled-pending or
                      outcome-unknown run has not ended, so this line is omitted
                      entirely rather than mislabelling it. */}
                  {execution.resultState === 'none' && isSettledWithoutResult(execution) ? (
                    <div
                      className="text-muted"
                      data-testid="task-execution-result-none"
                      data-run-status={execution.status}
                    >
                      {/* P1-3A-20: "no result" is not the same story for every run.
                          A cancelled run was stopped, a failed one broke, and only a
                          completed one can honestly be said to have finished without
                          a stored result. */}
                      {execution.status === 'cancelled'
                        ? t('tasks.execution.result.cancelled')
                        : execution.status === 'failed'
                          ? t('tasks.execution.result.failed')
                          : t('tasks.execution.result.none')}
                    </div>
                  ) : null}
                  {execution.resultState === 'error' ? (
                    <div className="text-danger" data-testid="task-execution-result-error">
                      {t('tasks.execution.result.error')}
                    </div>
                  ) : null}
                </dl>
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}

/** Statuses that mean an attempt is still expected to make progress (P1-3A-30). */
const ACTIVE_EXECUTION_STATUSES = new Set([
  'created',
  'planning',
  'awaiting_confirmation',
  'ready',
  'running',
  'verifying',
]);

/**
 * Whether a run is still in flight (P1-3A-30).
 *
 * Terminal statuses are never "in progress". `outcome_unknown` is deliberately
 * *not* treated as activity: the Core could not establish whether the attempt
 * finished, so calling it "in progress" would claim work that may never happen.
 * `cancel_requested` is not activity either -- an unconfirmed stop is still a
 * run that has not reached a terminal status, so the status field decides.
 */
function isActiveExecution(execution: TaskExecutionRecord): boolean {
  if (execution.recoveryState === 'outcome_unknown') return false;
  return ACTIVE_EXECUTION_STATUSES.has(execution.status);
}

/**
 * Statuses a user may ask to stop (P1-3A-32).
 *
 * `awaiting_confirmation` is excluded on purpose: the run has not been submitted,
 * so there is no attempt to stop, and the Host's route is not the right lever for
 * it. Terminal statuses are excluded because a stop is already settled.
 */
const CANCELLABLE_EXECUTION_STATUSES = new Set([
  'created',
  'planning',
  'ready',
  'running',
  'verifying',
]);

/**
 * Whether this row may show a "cancel" affordance (P1-3A-32).
 *
 * A run with `cancel_requested` already set is never offered again: the stop is
 * on record and a second request would be noise at best and a revision conflict
 * at worst. `outcome_unknown` is never cancellable -- the Core cannot tell
 * whether the attempt is still running, so offering a stop would promise an
 * effect nobody can observe.
 */
function canCancelExecution(execution: TaskExecutionRecord): boolean {
  if (execution.recoveryState === 'outcome_unknown') return false;
  if (execution.cancelRequested) return false;
  return CANCELLABLE_EXECUTION_STATUSES.has(execution.status);
}

/**
 * Order executions newest first, without touching the caller's array (P1-3A-30).
 *
 * The Core returns rows oldest-first (`ORDER BY created_at_ms, agent_run_id`),
 * which put the *oldest* attempt at the top of the panel -- exactly where a
 * reader looks for the latest outcome. This is a UI-only projection: the input
 * array is never mutated, so `result`, `provenance` and the run ids stay bound to
 * the same objects.
 *
 * Two runs can share `created_at_ms` (the Core only orders by it, and it has
 * millisecond resolution), so the tie is broken on `agentRunId` descending. That
 * keeps the order deterministic rather than dependent on sort stability.
 */
function newestFirst(executions: TaskExecutionRecord[]): TaskExecutionRecord[] {
  return [...executions].sort((left, right) => {
    if (left.createdAtMs !== right.createdAtMs) {
      return right.createdAtMs - left.createdAtMs;
    }
    // Both ids are stable strings; comparing them keeps the tie deterministic.
    return right.agentRunId.localeCompare(left.agentRunId);
  });
}

/**
 * The recorded execution history for one Task.
 *
 * P1-3A-14 (D2): `journal` is the Core's own event page. It is `null` while the
 * read is in flight or when it failed, `[]` when the Core genuinely recorded
 * nothing, and a populated list otherwise. Those three are rendered
 * differently on purpose: "could not read the history" must not be presented as
 * "there is no history".
 *
 * `task.events` still wins when present: the demo engine simulates its events in
 * the browser, and for those records there is no journal to fetch.
 */
function TaskExecutionHistory({
  task,
  journal,
}: {
  task: TaskRecord;
  journal: TaskEventRecord[] | null;
}) {
  const { t, tr } = useI18n();
  const events: TaskExecutionEvent[] =
    task.events && task.events.length > 0
      ? task.events
      : (journal ?? []).map(toExecutionEvent);
  const unavailable = !task.events?.length && journal === null;

  const formatTime = (atMs: number): string | null => {
    if (!Number.isFinite(atMs) || atMs <= 0) return null;
    const date = new Date(atMs);
    const pad = (value: number) => String(value).padStart(2, '0');
    return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
  };

  const transitionLabel = (event: TaskExecutionEvent): string | null => {
    if (event.kind !== 'status' || !event.status) return null;
    return t(STATUS_LABEL_KEYS[event.status]);
  };

  return (
    <div className="mt-5" data-testid="task-execution-history">
      <div className="flex items-center justify-between gap-3">
        <SectionLabel>{t('tasks.events.history.title')}</SectionLabel>
        <span className="text-[10px] font-medium tabular-nums text-muted">
          {t('tasks.events.history.count', { count: events.length })}
        </span>
      </div>

      {events.length === 0 ? (
        <div
          data-testid={unavailable ? 'task-execution-history-unavailable' : 'task-execution-history-empty'}
          className="mt-3 rounded-[17px] border border-dashed border-line/15 px-3.5 py-3"
        >
          {/* P1-3A-14: a failed read is reported as such. Showing "no events
              recorded" here would assert something about the Core that the UI
              could not verify. */}
          <p className="text-[11px] leading-relaxed text-muted">
            {unavailable ? t('tasks.events.history.unavailable') : t('tasks.events.history.empty')}
          </p>
          {unavailable ? null : (
            <p className="mt-1 text-[10.5px] leading-relaxed text-muted/80">
              {t('tasks.events.history.emptyHint')}
            </p>
          )}
        </div>
      ) : (
        <ol className="mt-3 flex flex-col gap-0" data-testid="task-execution-history-list">
          {events.map((event) => {
            const kindLabel = t(
              event.kind === 'status'
                ? 'tasks.events.history.kindStatus'
                : 'tasks.events.history.kindLog',
            );
            const transition = transitionLabel(event);
            const time = formatTime(event.atMs);
            const isFailure = event.status === 'failed' || event.status === 'cancelled';
            return (
              <li
                key={event.id}
                data-testid={`task-event-${event.id}`}
                data-kind={event.kind}
                data-status={event.status ?? ''}
                className="relative flex gap-3 border-l border-line/20 pb-3 pl-3.5 last:pb-0"
              >
                <span
                  className={`absolute -left-[3.5px] top-1.5 size-1.5 rounded-full ${
                    isFailure ? 'bg-danger' : 'bg-accent'
                  }`}
                  aria-hidden
                />
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                    <span className="text-[9.5px] font-semibold uppercase tracking-[0.08em] text-muted">
                      {kindLabel}
                    </span>
                    {transition ? (
                      <span className="text-[11px] font-medium text-ink">
                        {transition}
                      </span>
                    ) : null}
                    {time ? (
                      <span className="text-[10px] tabular-nums text-muted">{time}</span>
                    ) : null}
                  </div>
                  {event.message ? (
                    <p className="mt-0.5 text-[11px] leading-relaxed text-ink-2">
                      {tr(event.message)}
                    </p>
                  ) : null}
                </div>
              </li>
            );
          })}
        </ol>
      )}

      {task.failureReason ? (
        <p
          data-testid="task-execution-history-reason"
          className="mt-3 rounded-[14px] border border-danger/25 bg-danger/[0.04] px-3.5 py-2.5 text-[11px] leading-relaxed text-danger"
        >
          {t('tasks.events.history.reason', { reason: tr(task.failureReason) })}
        </p>
      ) : null}
    </div>
  );
}

function TaskDetailContent({
  task,
  journalReader,
  executionReader,
}: {
  task: TaskRecord;
  journalReader?: (taskId: string) => Promise<TaskEventPage | null>;
  executionReader?: (taskId: string) => Promise<TaskExecutionRecord[] | null>;
}) {
  const { t, tr } = useI18n();
  // P1-3A-14 (D2): the Core journal is read here, where the Task id is known.
  const journal = useTaskJournalEvents(task, journalReader);
  // P1-3A-32: the engine's cancellation, plus the counter it bumps after a
  // successful request so this panel re-reads instead of trusting its copy.
  const cancellationHook = useOptionalAgentRunCancellation();
  const executionsRevision = cancellationHook?.executionsRevision ?? 0;
  const { executions, executionsUnavailable } = useTaskExecutions(
    task,
    executionReader,
    executionsRevision,
  );
  const cancellation = useMemo(
    () => (cancellationHook ? { cancelAgentRun: cancellationHook.cancelAgentRun } : undefined),
    [cancellationHook],
  );
  const agent = getAgent(task.agentId);
  /**
   * P1-3A-14 (D1): the badge describes how this record came to exist, which is
   * the only thing the Task itself can attest to.
   *
   *  - `hostBacked` -> the Task is a real Record in the Core. It is NOT a demo
   *    record, whatever `provenance.kind` says, because that field names the
   *    Task's *creator* (`aether-core-scheduler`) and the Core always reports it
   *    as `simulated`.
   *  - `'simulated'` -> a locally simulated execution inside the demo engine.
   *  - anything else (demo fixtures, older records) -> demo library.
   */
  const originLabel = task.hostBacked
    ? t('tasks.origin.coreRecord')
    : task.origin === 'simulated'
      ? t('tasks.simulatedPlan')
      : t('tasks.origin.demo');
  const showProgress = task.status === 'running' || task.status === 'review';
  const doneSteps = task.steps.filter((step) => step.status === 'done').length;
  // P1-3A-12: the stored description, trimmed so a whitespace-only value reads as
  // "none given" rather than rendering an invisible paragraph.
  const description = tr(task.description).trim();

  return (
    <div data-testid="task-detail-sheet">
      <div className="flex flex-wrap items-center gap-2">
        <TaskStatusBadge status={task.status} />
        <PriorityBadge priority={task.priority} />
        <Badge tone={task.hostBacked ? 'accent' : 'demo'}>{originLabel}</Badge>
      </div>

      {/* P1-3A-12: the description is user text and may be empty.
          * An empty one renders an explicit "no description" line rather than a
            blank gap, so the reader can tell "the user wrote nothing" from "the
            view failed to load it".
          * Real text keeps every newline (`whitespace-pre-wrap`) and may break
            inside long unbroken runs (`break-words`), so a pasted paragraph or a
            long URL cannot overflow the sheet. */}
      {description ? (
        <p
          data-testid="task-detail-description"
          className="mt-3 whitespace-pre-wrap break-words text-[12.5px] leading-[1.7] text-ink-2"
        >
          {description}
        </p>
      ) : (
        <p
          data-testid="task-detail-description-empty"
          className="mt-3 text-[11.5px] italic leading-[1.7] text-muted"
        >
          {t('tasks.detail.noDescription')}
        </p>
      )}

      <div className="mt-4 flex items-center gap-3 rounded-[17px] border border-line/[0.07] bg-surface/50 px-3.5 py-3">
        <AgentAvatar agent={agent} size="md" showStatus />
        <div className="min-w-0 flex-1">
          <p className="truncate text-[12px] font-semibold text-ink">
            {agent ? tr(agent.name) : t('agents.unknown.name', { id: task.agentId })}
          </p>
          <p className="truncate text-[10.5px] text-muted">
            {agent
              ? t('tasks.detail.roleSuffix', { role: tr(agent.role) })
              : t('agents.unknown.shortName')}
          </p>
        </div>
        <span className="shrink-0 rounded-full border border-line/10 px-2 py-[3px] text-[9.5px] font-medium uppercase tracking-[0.06em] text-muted">
          {task.id}
        </span>
      </div>

      {showProgress && (
        <div className="mt-5">
          <div className="flex items-baseline justify-between gap-3">
            <SectionLabel>{t('tasks.detail.progress')}</SectionLabel>
            <span className="text-[10.5px] font-medium tabular-nums text-muted">
              {task.progress}%
            </span>
          </div>
          <Progress
            className="mt-2"
            size="sm"
            value={task.progress}
            tone={task.status === 'review' ? 'warning' : 'accent'}
            label={t('tasks.progressLabel', { title: tr(task.title) })}
          />
        </div>
      )}

      {task.origin === 'simulated' && (
        <div
          data-testid="task-simulated-note"
          className="mt-4 flex items-start gap-2.5 rounded-[17px] border border-accent/15 bg-accent/[0.045] px-3.5 py-3"
        >
          <FlaskConical
            className="mt-0.5 size-3.5 shrink-0 text-accent-strong"
            strokeWidth={1.8}
            aria-hidden
          />
          <p className="text-[10.5px] leading-relaxed text-ink-2">
            {t('tasks.detail.simulatedNote')}
          </p>
        </div>
      )}

      <div className="mt-5">
        <div className="flex items-center justify-between gap-3">
          <SectionLabel>{t('tasks.detail.planTimeline')}</SectionLabel>
          <span className="text-[10px] font-medium tabular-nums text-muted">
            {t('tasks.detail.stepsComplete', {
              done: doneSteps,
              total: task.steps.length,
            })}
          </span>
        </div>
        <div className="mt-3">
          <TaskStepTimeline steps={task.steps} />
        </div>
      </div>

      {task.output && (
        <div className="mt-5">
          <SectionLabel>{t('tasks.detail.output')}</SectionLabel>
          <p className="mt-2 rounded-[17px] border border-line/[0.07] bg-line/[0.02] px-3.5 py-3 text-[11.5px] leading-relaxed text-ink-2">
            {tr(task.output)}
          </p>
        </div>
      )}

      {/*
        P1-6C: the text the run actually delivered.

        Before this, a task that finished showed only its status: the model's
        answer was written to `agent_results` and had no way to be read from the
        task UI, so "completed" was the last thing a user could learn. This
        renders the same component the agents page uses, because it is the same
        fact -- one delivered result for one run -- and it must not be presented
        two different ways depending on which page you opened.
      */}
      {executions && executions.length > 0 && (
        <LatestRunResult executions={executions} />
      )}


      <TaskExecutionSources
            executions={executions}
            unavailable={executionsUnavailable}
            cancellation={cancellation}
          />

      <TaskExecutionHistory task={task} journal={journal} />

      <div className="mt-5">
        <SectionLabel>{t('tasks.detail.details')}</SectionLabel>
        <dl className="mt-2 divide-y divide-line/[0.06] px-1">
          <MetaRow label={t('tasks.detail.origin')}>{originLabel}</MetaRow>
          <MetaRow label={t('tasks.detail.agent')}>
            {agent ? tr(agent.name) : t('agents.unknown.name', { id: task.agentId })}
          </MetaRow>
          <MetaRow label={t('tasks.detail.created')}>{tr(task.createdAt)}</MetaRow>
          <MetaRow label={t('tasks.detail.updated')}>{tr(task.updatedAt)}</MetaRow>
          <MetaRow label={t('tasks.detail.due')}>{tr(task.dueLabel)}</MetaRow>
          <MetaRow label={t('tasks.detail.tags')}>
            <span className="inline-flex flex-wrap justify-end gap-1.5">
              {task.tags.map((tag) => (
                <span
                  key={tag['en-US']}
                  className="rounded-full bg-line/[0.05] px-2 py-[2px] text-[10px] font-medium leading-4 text-ink-2"
                >
                  {tr(tag)}
                </span>
              ))}
            </span>
          </MetaRow>
        </dl>
      </div>

      {/* P1-3A-14 (D1): this note claims "no real agent took part" -- true only
          for a locally simulated/demo record. A Core-backed Task is annotated
          with what the Core actually did, not with a demo disclaimer. */}
      {!task.hostBacked && (
      <div className="mt-5 flex items-start gap-2.5 rounded-[17px] border border-dashed border-line/15 px-3.5 py-3">
        <FlaskConical
          className="mt-0.5 size-3.5 shrink-0 text-muted"
          strokeWidth={1.8}
          aria-hidden
        />
        <p className="text-[10.5px] leading-relaxed text-muted">
          {t('tasks.detail.demoNote')}
        </p>
      </div>
      )}

      {/* The Core-backed counterpart: state plainly where the execution came
          from, so an operator can tell a real model run from a simulated one. */}
      {task.hostBacked && (
        <div
          data-testid="task-core-note"
          className="mt-5 flex items-start gap-2.5 rounded-[17px] border border-dashed border-line/15 px-3.5 py-3"
        >
          <FlaskConical
            className="mt-0.5 size-3.5 shrink-0 text-muted"
            strokeWidth={1.8}
            aria-hidden
          />
          <p className="text-[10.5px] leading-relaxed text-muted">
            {t('tasks.detail.coreNote')}
          </p>
        </div>
      )}
    </div>
  );
}

export function TaskDetailSheet({
  task,
  open,
  onClose,
  onStart,
  onCancel,
  journalReader,
  executionReader,
}: TaskDetailSheetProps) {
  const { t, tr } = useI18n();
  // P0-7.4: same rule the list row uses for its action buttons.
  const canStart = task?.status === 'queued';
  const canCancel =
    task?.status === 'queued' || task?.status === 'running' || task?.status === 'review';
  const agent = task ? getAgent(task.agentId) : null;
  // P1-3A-14 (D1): same correction as the badge above -- a record that lives in
  // the Core is not a demo-library task.
  const originLabel = task?.hostBacked
    ? t('tasks.origin.coreRecord')
    : task?.origin === 'simulated'
      ? t('tasks.simulatedPlan')
      : t('tasks.origin.demoTask');

  return (
    <DetailSheet
      open={open}
      onClose={onClose}
      eyebrow={t('tasks.detail.eyebrow')}
      title={task ? tr(task.title) : t('tasks.detail.fallbackTitle')}
      subtitle={task && agent ? `${tr(agent.name)} · ${originLabel}` : undefined}
      footer={
        task ? (
          <div className="flex flex-wrap items-center justify-between gap-3">
            <p className="text-[10px] leading-relaxed text-muted">
              {t('tasks.detail.footerNote')}
            </p>
            <div className="flex flex-wrap items-center gap-2">
              {/*
                P0-7.4: the sheet received `onStart`/`onCancel` but never
                rendered them, so a Task could only be acted on from the list.
                The Core scheduler finishes a Task within milliseconds, which
                makes the list-row button effectively unreachable; surfacing the
                same actions here — and showing WHY they are unavailable once a
                Task is terminal — is what makes stop discoverable.
              */}
              {canStart && onStart ? (
                <Button
                  variant="soft"
                  size="sm"
                  data-testid="task-detail-start"
                  onClick={() => onStart(task.id)}
                >
                  {t('tasks.start.action')}
                </Button>
              ) : null}
              {canCancel && onCancel ? (
                <Button
                  variant="ghost"
                  size="sm"
                  data-testid="task-detail-cancel"
                  onClick={() => onCancel(task.id)}
                >
                  {t('tasks.cancel.action')}
                </Button>
              ) : null}
              <Button variant="secondary" size="sm" data-testid="task-close" onClick={onClose}>
                {t('common.close')}
              </Button>
            </div>
          </div>
        ) : null
      }
    >
      {task ? (
        <TaskDetailContent
          task={task}
          journalReader={journalReader}
          executionReader={executionReader}
        />
      ) : null}
    </DetailSheet>
  );
}


/**
 * The delivered result of the newest run, read from the Host.
 *
 * Only a run that finished can have one, so a queued or running task issues no
 * request. A run with no result is reported as such rather than rendered as an
 * empty answer: "finished with nothing to show" and "here is nothing" are
 * different facts, and the panel already knows how to say the first one.
 */
function LatestRunResult({ executions }: { executions: TaskExecutionRecord[] }) {
  const newest = newestFirst(executions)[0];
  const runId = newest?.agentRunId ?? null;
  const finished =
    newest?.status === 'completed' || newest?.status === 'failed' || newest?.status === 'cancelled';
  const [state, setState] = useState<AgentResultLoadState>({ kind: 'loading' });

  useEffect(() => {
    if (runId === null || !finished) return;
    let cancelled = false;
    setState({ kind: 'loading' });
    void (async () => {
      try {
        // The shared session, not a fresh one: every new backend bootstraps,
        // and the Host rate-limits bootstrap. A detail sheet opened a few times
        // in a minute would otherwise report RATE_LIMITED for a result that
        // exists perfectly well.
        const backend = await sharedBackend();
        if (!backend.agentRunResult) {
          // A backend that cannot read results at all is an error, not "no
          // result": the panel must not imply the run produced nothing.
          if (!cancelled) {
            setState({ kind: 'error', message: 'this Host cannot report agent results' });
          }
          return;
        }
        const result = await backend.agentRunResult(runId);
        if (cancelled) return;
        // `null` means the run finished with nothing delivered, which the panel
        // already renders as an explicit empty state.
        setState(result === null ? { kind: 'empty' } : { kind: 'ready', result });
      } catch (error) {
        if (cancelled) return;
        setState({
          kind: 'error',
          message: error instanceof Error ? error.message : String(error),
        });
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [runId, finished]);

  if (runId === null || !finished) return null;

  return (
    <div className="mt-5" data-testid="task-delivered-result">
      <AgentResultPanel agentRunId={runId} state={state} />
    </div>
  );
}