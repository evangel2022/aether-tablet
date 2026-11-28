import { Clock3, FileWarning, ListChecks, ShieldCheck } from 'lucide-react';
import type { Plan, PlanRisk } from '@/lib/planner';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';

const RISK_TONE: Record<PlanRisk, string> = {
  low: 'bg-emerald-500/12 text-emerald-700',
  medium: 'bg-amber-500/14 text-amber-700',
  high: 'bg-rose-500/14 text-rose-700',
};

/**
 * Execution preview shown before anything runs.
 *
 * This surface deliberately has no side effects: it renders the plan and
 * exposes confirm/cancel callbacks. The gate itself lives in
 * `assistant-run.ts`, not here.
 */
export function AssistantPlanPreview({
  plan,
  busy,
  onConfirm,
  onCancel,
}: {
  plan: Plan;
  busy: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const { t } = useI18n();
  const riskLabel =
    plan.risk === 'low'
      ? t('assistant.plan.risk.low')
      : plan.risk === 'medium'
        ? t('assistant.plan.risk.medium')
        : t('assistant.plan.risk.high');

  return (
    <section
      aria-label={t('assistant.plan.aria')}
      data-testid="assistant-plan-preview"
      className="rounded-[24px] border border-line/[0.08] bg-surface/60 p-5 backdrop-blur-xl"
    >
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="flex items-center gap-2">
            <ListChecks className="size-3.5 text-accent" strokeWidth={1.8} />
            <h2 className="text-[12.5px] font-semibold tracking-[-0.015em] text-ink">
              {t('assistant.plan.title')}
            </h2>
          </div>
          <p className="mt-1.5 text-[13px] font-medium leading-snug text-ink">{plan.title}</p>
        </div>
        <span
          className={cn(
            'shrink-0 rounded-full px-2.5 py-1 text-[9px] font-semibold uppercase tracking-[0.08em]',
            RISK_TONE[plan.risk],
          )}
        >
          {t('assistant.plan.risk')} · {riskLabel}
        </span>
      </div>

      <dl className="mt-4 grid gap-3 sm:grid-cols-2">
        <div className="rounded-[15px] border border-line/[0.06] bg-surface/40 p-3">
          <dt className="text-[8.5px] font-semibold uppercase tracking-[0.1em] text-muted">
            {t('assistant.plan.goal')}
          </dt>
          <dd className="mt-1 text-[11px] leading-relaxed text-ink">{plan.goal}</dd>
        </div>
        <div className="rounded-[15px] border border-line/[0.06] bg-surface/40 p-3">
          <dt className="text-[8.5px] font-semibold uppercase tracking-[0.1em] text-muted">
            {t('assistant.plan.scope')}
          </dt>
          <dd className="mt-1 text-[11px] leading-relaxed text-ink">{plan.scope}</dd>
        </div>
      </dl>

      <div className="mt-4">
        <h3 className="text-[8.5px] font-semibold uppercase tracking-[0.1em] text-muted">
          {t('assistant.plan.steps')}
        </h3>
        <ol className="mt-2 space-y-2" data-testid="assistant-plan-steps">
          {plan.steps.map((step, index) => (
            <li
              key={step.id}
              className="rounded-[15px] border border-line/[0.06] bg-surface/40 p-3"
            >
              <div className="flex items-start gap-2.5">
                <span className="mt-0.5 flex size-4 shrink-0 items-center justify-center rounded-full bg-accent/10 text-[8px] font-semibold text-accent">
                  {index + 1}
                </span>
                <div className="min-w-0">
                  <p className="text-[11.5px] font-medium leading-snug text-ink">{step.title}</p>
                  <p className="mt-0.5 text-[10px] leading-relaxed text-muted">{step.detail}</p>
                  <div className="mt-2 grid gap-1.5 sm:grid-cols-2">
                    <p className="flex items-start gap-1.5 text-[9.5px] leading-relaxed text-muted">
                      <FileWarning className="mt-0.5 size-2.5 shrink-0" strokeWidth={1.8} />
                      <span>
                        <span className="font-semibold text-ink/70">
                          {t('assistant.plan.stepInput')}:
                        </span>{' '}
                        {step.input}
                      </span>
                    </p>
                    <p className="flex items-start gap-1.5 text-[9.5px] leading-relaxed text-muted">
                      <Clock3 className="mt-0.5 size-2.5 shrink-0" strokeWidth={1.8} />
                      <span>
                        <span className="font-semibold text-ink/70">
                          {t('assistant.plan.stepOutput')}:
                        </span>{' '}
                        {step.expectedOutput}
                      </span>
                    </p>
                  </div>
                </div>
              </div>
            </li>
          ))}
        </ol>
      </div>

      <div className="mt-4 flex items-start gap-2 rounded-[15px] border border-accent/15 bg-accent/[0.06] p-3">
        <ShieldCheck className="mt-0.5 size-3.5 shrink-0 text-accent" strokeWidth={1.8} />
        <p className="text-[10px] leading-relaxed text-ink/80">{t('assistant.plan.confirmNotice')}</p>
      </div>

      <div className="mt-4 flex flex-wrap items-center gap-2">
        <button
          type="button"
          data-testid="assistant-confirm"
          onClick={onConfirm}
          disabled={busy}
          className="rounded-full bg-accent px-4 py-2 text-[11px] font-semibold text-white transition-all duration-200 ease-aether hover:brightness-95 active:scale-[0.98] disabled:cursor-not-allowed disabled:opacity-50"
        >
          {busy ? t('assistant.plan.confirming') : t('assistant.plan.confirm')}
        </button>
        <button
          type="button"
          data-testid="assistant-cancel"
          onClick={onCancel}
          className="rounded-full border border-line/10 px-4 py-2 text-[11px] font-medium text-ink transition-colors duration-200 hover:bg-surface/80"
        >
          {t('assistant.plan.cancel')}
        </button>
      </div>
    </section>
  );
}
