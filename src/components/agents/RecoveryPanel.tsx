/**
 * P1-2E-B2-6: read-only view of an AgentRun's recovery projection.
 *
 * This panel explains *why* a run may be waiting for a person. It deliberately
 * carries no action: Phase 1 is visibility only, so there is no button here that
 * could decide anything. Every value shown comes straight from the Host.
 */

import type {
  AgentRunRecoveryHistory,
  AgentRunSnapshot,
  RecoveryDecisionRecord,
} from '@/core/backend/types';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';

/**
 * P1-2E-B2-7: how a decision's actor should read.
 *
 * `automatic` and `human` are the two values the schema allows; anything else is
 * surfaced as unrecognised rather than folded into one of them.
 */
type ActorTone = 'automatic' | 'human' | 'unknown';

function actorTone(actor: string): ActorTone {
  if (actor === 'automatic') return 'automatic';
  if (actor === 'human') return 'human';
  return 'unknown';
}

const ACTOR_CLASS: Record<ActorTone, string> = {
  automatic: 'border-violet-400/40 bg-violet-500/10 text-violet-200',
  human: 'border-emerald-400/40 bg-emerald-500/10 text-emerald-200',
  unknown: 'border-rose-400/40 bg-rose-500/10 text-rose-200',
};

/**
 * Describe what the stored operator string actually is.
 *
 * `system:startup_recovery` is the system acting on its own. `local-session` is
 * the Host's session marker, NOT a person: the Host authenticates a session, not
 * a user, so the UI must never present it as an account, an administrator or a
 * named person. Any other value is shown as unrecognised rather than guessed at.
 */
function identityKey(
  operator: string,
):
  | 'agents.history.identity.system'
  | 'agents.history.identity.session'
  | 'agents.history.identity.unknown' {
  if (operator === 'system:startup_recovery') return 'agents.history.identity.system';
  if (operator === 'local-session') return 'agents.history.identity.session';
  return 'agents.history.identity.unknown';
}

/**
 * Classify recorded evidence without interpreting it.
 *
 * The panel reports only whether evidence exists and whether the stored string
 * is well-formed JSON. It never renders the payload and never treats anything
 * inside it as fact.
 */
type EvidenceState = 'absent' | 'valid' | 'invalid';

function evidenceState(decision: RecoveryDecisionRecord): EvidenceState {
  const raw = decision.evidence_json;
  if (raw === null || raw.trim() === '') return 'absent';
  try {
    JSON.parse(raw);
    return 'valid';
  } catch {
    return 'invalid';
  }
}

/** How a run's recovery marker should read to a person. */
type RecoveryTone = 'pending' | 'authorized' | 'unknown' | 'clear';

function toneFor(recoveryState: string | null): RecoveryTone {
  switch (recoveryState) {
    case 'outcome_unknown':
      return 'pending';
    case 'retry_authorized':
      return 'authorized';
    default:
      // A marker this build does not recognise is *not* the same as no marker:
      // something wrote a value the UI cannot interpret, and saying "clear"
      // would hide that.
      return recoveryState === null ? 'clear' : 'unknown';
  }
}

const TONE_CLASS: Record<RecoveryTone, string> = {
  pending: 'border-amber-400/40 bg-amber-500/10 text-amber-200',
  authorized: 'border-sky-400/40 bg-sky-500/10 text-sky-200',
  unknown: 'border-rose-400/40 bg-rose-500/10 text-rose-200',
  clear: 'border-white/10 bg-white/5 text-ink-muted',
};

function badgeClass(tone: RecoveryTone): string {
  return cn(
    'inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-semibold',
    TONE_CLASS[tone],
  );
}

export interface RecoveryPanelProps {
  /** The run to describe. */
  run: AgentRunSnapshot;
  /** Optional: the Task this run belongs to, for context. */
  taskTitle?: string;
  /**
   * Optional: the recorded decision history (P1-2E-B2-7). Absent means the
   * caller did not load it; `null` means it was requested and could not be read.
   */
  history?: AgentRunRecoveryHistory | null;
  /** Optional: set when the history request failed, to explain the empty list. */
  historyError?: string | null;
  className?: string;
}

/** One recorded decision, rendered read-only. */
function DecisionRow({ decision }: { decision: RecoveryDecisionRecord }) {
  const { t } = useI18n();
  const tone = actorTone(decision.actor);
  const evidence = evidenceState(decision);
  const evidenceKey =
    evidence === 'absent'
      ? ('agents.history.evidence.absent' as const)
      : evidence === 'valid'
        ? ('agents.history.evidence.valid' as const)
        : ('agents.history.evidence.invalid' as const);

  return (
    <li
      data-testid="recovery-history-decision"
      data-actor={decision.actor}
      className="rounded-lg border border-white/10 bg-white/[0.02] p-3"
    >
      <div className="flex flex-wrap items-center gap-2">
        <span
          data-testid="recovery-history-actor"
          className={cn(
            'inline-flex items-center rounded-full border px-2 py-0.5 text-[10.5px] font-semibold',
            ACTOR_CLASS[tone],
          )}
        >
          {tone === 'automatic'
            ? t('agents.history.actor.automatic')
            : tone === 'human'
              ? t('agents.history.actor.human')
              : t('agents.history.actor.unknown')}
        </span>
        <span
          data-testid="recovery-history-operator"
          className="truncate font-mono text-[10.5px] text-ink-muted"
        >
          {decision.operator}
        </span>
      </div>

      <p
        data-testid="recovery-history-identity"
        className="mt-1 text-[10.5px] leading-relaxed text-ink-muted"
      >
        {t(identityKey(decision.operator))}
      </p>

      <dl className="mt-2 grid grid-cols-2 gap-x-3 gap-y-1.5 text-[10.5px]">
        <div>
          <dt className="text-ink-muted">{t('agents.history.field.decision')}</dt>
          <dd className="font-medium text-ink" data-testid="recovery-history-decision-name">
            {decision.decision}
          </dd>
        </div>
        <div>
          <dt className="text-ink-muted">{t('agents.history.field.transition')}</dt>
          <dd className="font-medium text-ink" data-testid="recovery-history-transition">
            {decision.from_status} → {decision.to_status}
          </dd>
        </div>
        <div>
          <dt className="text-ink-muted">{t('agents.history.field.attempt')}</dt>
          <dd className="truncate font-medium text-ink" data-testid="recovery-history-attempt">
            {decision.attempt_id ?? t('tasks.recovery.field.attemptNone')}
          </dd>
        </div>
        <div>
          <dt className="text-ink-muted">{t('agents.history.field.revision')}</dt>
          <dd className="font-medium text-ink" data-testid="recovery-history-revision">
            {decision.from_revision}
          </dd>
        </div>
        <div className="col-span-2">
          <dt className="text-ink-muted">{t('agents.history.field.time')}</dt>
          <dd className="font-medium tabular-nums text-ink" data-testid="recovery-history-time">
            {new Date(decision.decided_at_ms).toISOString()}
          </dd>
        </div>
        <div className="col-span-2">
          <dt className="text-ink-muted">{t('agents.history.field.reason')}</dt>
          <dd
            className="break-words font-medium text-ink"
            data-testid="recovery-history-reason"
          >
            {decision.reason}
          </dd>
        </div>
        <div className="col-span-2">
          <dt className="text-ink-muted">{t('agents.history.field.recoveryId')}</dt>
          <dd
            className="truncate font-mono text-[10px] text-ink-muted"
            title={decision.recovery_id}
            data-testid="recovery-history-id"
          >
            {decision.recovery_id}
          </dd>
        </div>
      </dl>

      <p
        data-testid="recovery-history-evidence"
        data-evidence={evidence}
        className="mt-2 text-[10px] text-ink-muted"
      >
        {t(evidenceKey)}
      </p>
    </li>
  );
}

/**
 * P1-2E-B2-7: the recorded decision history of one run.
 *
 * Read-only and collapsible. It carries no control that could decide anything:
 * this is history, not an action surface.
 */
function RecoveryHistorySection({
  history,
  error,
}: {
  history: AgentRunRecoveryHistory | null;
  error: string | null;
}) {
  const { t } = useI18n();

  return (
    <details
      data-testid="recovery-history"
      className="mt-4 border-t border-white/5 pt-3"
    >
      <summary className="cursor-pointer text-[11px] font-semibold text-ink">
        {t('agents.history.title')}
      </summary>
      <p className="mt-1 text-[10.5px] leading-relaxed text-ink-muted">
        {t('agents.history.description')}
      </p>

      {error ? (
        <p
          data-testid="recovery-history-error"
          className="mt-2 text-[10.5px] text-rose-200"
        >
          {error}
        </p>
      ) : history === null ? null : history.decisions.length === 0 ? (
        <div data-testid="recovery-history-empty" className="mt-2">
          <p className="text-[10.5px] font-medium text-ink">
            {t('agents.history.empty.title')}
          </p>
          <p className="mt-0.5 text-[10px] leading-relaxed text-ink-muted">
            {t('agents.history.empty.body')}
          </p>
        </div>
      ) : (
        <>
          {history.truncated ? (
            <p
              data-testid="recovery-history-truncated"
              className="mt-2 text-[10.5px] font-medium text-amber-200"
            >
              {t('agents.history.truncated')}
            </p>
          ) : null}
          <ul data-testid="recovery-history-list" className="mt-2 space-y-2">
            {history.decisions.map((decision) => (
              <DecisionRow key={decision.recovery_id} decision={decision} />
            ))}
          </ul>
          <p className="mt-2 text-[10px] leading-relaxed text-ink-muted">
            {t('agents.history.evidence.note')}
          </p>
        </>
      )}
    </details>
  );
}

export function RecoveryPanel({
  run,
  taskTitle,
  history,
  historyError,
  className,
}: RecoveryPanelProps) {
  const { t } = useI18n();
  const tone = toneFor(run.recovery_state);

  const headline =
    tone === 'pending'
      ? t('tasks.recovery.state.outcomeUnknown')
      : tone === 'authorized'
        ? t('tasks.recovery.state.retryAuthorized')
        : tone === 'unknown'
          ? t('tasks.recovery.state.unrecognized')
          : t('tasks.recovery.state.none');

  const explanation =
    tone === 'pending'
      ? t('tasks.recovery.explain.outcomeUnknown')
      : tone === 'authorized'
        ? t('tasks.recovery.explain.retryAuthorized')
        : tone === 'unknown'
          ? t('tasks.recovery.explain.unrecognized')
          : t('tasks.recovery.explain.none');

  return (
    <section
      data-testid="recovery-panel"
      className={cn('rounded-xl border border-white/10 bg-white/[0.03] p-4', className)}
    >
      <header className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <h3 className="text-[13px] font-semibold text-ink">
            {t('tasks.recovery.title')}
          </h3>
          <p className="mt-0.5 truncate text-[11px] text-ink-muted">
            {taskTitle ?? run.task_id} · {run.agent_run_id}
          </p>
        </div>
        <span className={badgeClass(tone)} data-testid="recovery-state-badge">
          {headline}
        </span>
      </header>

      <p className="mt-3 text-[12px] leading-relaxed text-ink-muted">{explanation}</p>

      <dl className="mt-4 grid grid-cols-2 gap-x-4 gap-y-2 text-[11px]">
        <div>
          <dt className="text-ink-muted">{t('tasks.recovery.field.status')}</dt>
          <dd className="font-medium text-ink" data-testid="recovery-status">
            {run.status}
          </dd>
        </div>
        <div>
          <dt className="text-ink-muted">{t('tasks.recovery.field.revision')}</dt>
          <dd className="font-medium text-ink" data-testid="recovery-revision">
            {run.revision}
          </dd>
        </div>
        <div>
          <dt className="text-ink-muted">{t('tasks.recovery.field.attempt')}</dt>
          <dd
            className="truncate font-medium text-ink"
            data-testid="recovery-attempt"
            title={run.attempt_id ?? undefined}
          >
            {run.attempt_id ?? t('tasks.recovery.field.attemptNone')}
          </dd>
        </div>
        <div>
          <dt className="text-ink-muted">{t('tasks.recovery.field.recoveryState')}</dt>
          <dd className="truncate font-medium text-ink" data-testid="recovery-state-raw">
            {run.recovery_state ?? t('tasks.recovery.field.recoveryStateNone')}
          </dd>
        </div>
        {run.failure_code ? (
          <div className="col-span-2">
            <dt className="text-ink-muted">{t('tasks.recovery.field.failureCode')}</dt>
            <dd className="truncate font-medium text-ink" data-testid="recovery-failure-code">
              {run.failure_code}
            </dd>
          </div>
        ) : null}
      </dl>

      {history !== undefined ? (
        <RecoveryHistorySection history={history} error={historyError ?? null} />
      ) : null}

      <p className="mt-4 border-t border-white/5 pt-3 text-[11px] leading-relaxed text-ink-muted">
        {t('tasks.recovery.readOnlyNote')}
      </p>
    </section>
  );
}
