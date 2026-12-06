import { ArrowRight, FlaskConical, Layers, RefreshCw, Sparkles } from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { AgentCard } from '@/components/agents/AgentCard';
import { AgentDetailSheet } from '@/components/agents/AgentDetailSheet';
import { RecoveryPanel } from '@/components/agents/RecoveryPanel';
import { AgentResultPanel } from '@/components/agents/AgentResultPanel';
import { createTaskBackend } from '@/core/backend';
import type {
  AgentResultSnapshot,
  AgentRunRecoveryHistory,
  AgentRunSnapshot,
  TaskBackend,
} from '@/core/backend/types';
import { Button } from '@/components/ui/Button';
import { DemoBadge } from '@/components/ui/Badge';
import { PageHeader } from '@/components/ui/PageHeader';
import { SectionHeading } from '@/components/ui/SectionHeading';
import { AGENTS } from '@/data/agents';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import { useTaskEngine } from '@/state/task-engine';
import { useDesktop } from '@/state/desktop';
import { useWindows } from '@/state/windows';
import type { Agent } from '@/types';

/**
 * Describe a failed AgentRun read without flattening it.
 *
 * P1-2E-B2-6: a `422` is the Host saying "this run cannot be decided that way",
 * which is information, not a generic failure. The status and the Host's own
 * error code are kept so the caller can tell the cases apart.
 */
function describeAgentRunError(error: unknown): string {
  if (typeof error === 'object' && error !== null) {
    const candidate = error as { status?: number; code?: string; message?: string };
    const parts: string[] = [];
    if (typeof candidate.status === 'number') parts.push(`HTTP ${candidate.status}`);
    if (typeof candidate.code === 'string') parts.push(candidate.code);
    if (typeof candidate.message === 'string') parts.push(candidate.message);
    if (parts.length > 0) return parts.join(' · ');
  }
  return error instanceof Error ? error.message : String(error);
}
export function AgentsPage({ embedded = false }: { embedded?: boolean }) {
  const { navigate } = useDesktop();
  const { openApp } = useWindows();
  const { t } = useI18n();
  // P1-3A-2: the page's own demo affordances must follow the ACTUAL backend.
  //
  // `backendKind` is the single selection value the task engine already resolved
  // through `readBackendSelection`, so it is reused here rather than asking a
  // second backend instance. Without it the page claimed "演示沙盒 · 无智能体后端"
  // even while it was reading live AgentRuns from the Rust Core.
  const { tasks, backendKind } = useTaskEngine();
  const [selectedAgent, setSelectedAgent] = useState<Agent | null>(null);
  const [sheetOpen, setSheetOpen] = useState(false);

  // P1-2E-B2-6: real AgentRun recovery rows, read straight from the Host.
  //
  // This is the first place the UI shows live agent state; everything else on
  // this page is demo data. It is strictly read-only: the loader only ever calls
  // the AgentRun list endpoint.
  const [runs, setRuns] = useState<AgentRunSnapshot[]>([]);
  const [runsLoading, setRunsLoading] = useState(false);
  const [runsError, setRunsError] = useState<string | null>(null);

  // P1-2E-B2-7-CLOSE: per-run decision history.
  //
  // Keyed by agent_run_id so one run's failure or delay can never be shown
  // against another. The loader is read-only: it submits a GET and nothing else.
  //
  // Race handling: `historyEpoch` increments on every refresh, and a response
  // whose epoch is stale is dropped. That covers both "the list was reloaded
  // while history was in flight" and "the component unmounted", without keeping
  // a mounted ref that could itself go stale.
  const [histories, setHistories] = useState<
    Record<string, AgentRunRecoveryHistory | null>
  >({});
  const [historyErrors, setHistoryErrors] = useState<Record<string, string>>({});
  const [historyLoading, setHistoryLoading] = useState<Record<string, boolean>>({});
  const historyEpoch = useRef(0);

  // P1-3A-3-B4: per-run delivered result.
  //
  // Same shape as the history loader above, and for the same reasons: keyed by
  // agent_run_id so one run's result can never be drawn under another, and an
  // epoch so a response that lands after a refresh is dropped instead of
  // overwriting fresh state with stale state.
  //
  // Three outcomes are kept apart on purpose:
  //   `null`      -> the run has delivered nothing (a real, common state)
  //   `state`     -> ready / loading
  //   `error`     -> the read failed
  // Collapsing the last two would make a broken link look like "no result".
  const [results, setResults] = useState<Record<string, AgentResultSnapshot | null>>({});
  const [resultErrors, setResultErrors] = useState<Record<string, string>>({});
  const [resultLoading, setResultLoading] = useState<Record<string, boolean>>({});
  const resultEpoch = useRef(0);

  const loadResults = useCallback(
    async (backend: TaskBackend, loaded: AgentRunSnapshot[]) => {
      if (!backend.agentRunResult) return;
      const epoch = (resultEpoch.current += 1);
      const isCurrent = () => resultEpoch.current === epoch;

      setResults({});
      setResultErrors({});
      setResultLoading(Object.fromEntries(loaded.map((run) => [run.agent_run_id, true])));

      await Promise.all(
        loaded.map(async (run) => {
          const id = run.agent_run_id;
          try {
            const result = await backend.agentRunResult!(id);
            if (!isCurrent()) return;
            setResults((previous) => ({ ...previous, [id]: result }));
          } catch (error) {
            if (!isCurrent()) return;
            setResultErrors((previous) => ({
              ...previous,
              [id]: describeAgentRunError(error),
            }));
          } finally {
            if (isCurrent()) {
              setResultLoading((previous) => ({ ...previous, [id]: false }));
            }
          }
        }),
      );
    },
    [],
  );

  const loadHistories = useCallback(
    async (backend: TaskBackend, loaded: AgentRunSnapshot[]) => {
      if (!backend.agentRunRecoveryHistory) return;
      const epoch = (historyEpoch.current += 1);
      const isCurrent = () => historyEpoch.current === epoch;

      setHistories({});
      setHistoryErrors({});
      setHistoryLoading(
        Object.fromEntries(loaded.map((run) => [run.agent_run_id, true])),
      );

      // Each run resolves independently: one rejection must not stop the rest,
      // and must not hide the AgentRun itself.
      await Promise.all(
        loaded.map(async (run) => {
          const id = run.agent_run_id;
          try {
            const history = await backend.agentRunRecoveryHistory!(id);
            if (!isCurrent()) return;
            setHistories((current) => ({ ...current, [id]: history }));
            setHistoryErrors((current) => {
              if (!(id in current)) return current;
              const next = { ...current };
              delete next[id];
              return next;
            });
          } catch (error) {
            if (!isCurrent()) return;
            setHistoryErrors((current) => ({
              ...current,
              [id]: describeAgentRunError(error),
            }));
          } finally {
            if (isCurrent()) {
              setHistoryLoading((current) => ({ ...current, [id]: false }));
            }
          }
        }),
      );
    },
    [],
  );

  const loadRuns = useCallback(async (backend: TaskBackend) => {
    // A backend with no AgentRun concept (the demo store) has nothing to show,
    // and must not be reported as "no runs".
    if (!backend.agentRuns) {
      setRuns([]);
      setRunsError(null);
      return;
    }
    setRunsLoading(true);
    try {
      // Collect per Task; the Host has no global AgentRun list, and a Task is
      // the only handle the UI already holds. Key by id so a run that appears
      // under more than one Task (a retry can reshape ownership) is listed once.
      const collected: AgentRunSnapshot[] = [];
      const seen = new Set<string>();
      for (const task of tasks.slice(0, 12)) {
        const page = await backend.agentRuns(task.id);
        for (const item of page.items) {
          if (seen.has(item.agent_run_id)) continue;
          seen.add(item.agent_run_id);
          collected.push(item);
        }
      }
      setRuns(collected);
      setRunsError(null);
      // History and result are independent reads: the runs are already visible,
      // so a failure in either can only ever affect its own panel.
      await Promise.all([
        loadHistories(backend, collected),
        loadResults(backend, collected),
      ]);
    } catch (error) {
      setRuns([]);
      setRunsError(describeAgentRunError(error));
    } finally {
      setRunsLoading(false);
    }
  }, [tasks, loadHistories, loadResults]);

  // Read the recovery projection once per mount and whenever the Task list
  // changes. The loader is read-only, so this cannot disturb any run.
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      // P1-3A-11: construction is async now because only a non-production build
      // can resolve the demo backend. A production build that refuses its
      // configuration throws here, and the page reports it rather than showing
      // an empty 'no runs' list that would look like a healthy Host.
      const backend = await createTaskBackend({});
      if (backend.kind !== 'core') {
        // The demo backend holds no AgentRuns; say nothing rather than pretend
        // there are none.
        if (!cancelled) {
          setRuns([]);
          setRunsError(null);
        }
        return;
      }
      await loadRuns(backend);
      if (cancelled) return;
    })().catch((error: unknown) => {
      if (!cancelled) setRunsError(describeAgentRunError(error));
    });
    return () => {
      cancelled = true;
    };
  }, [loadRuns]);

  const refreshRuns = useCallback(() => {
    void (async () => {
      const backend = await createTaskBackend({});
      if (backend.kind !== 'core') return;
      await loadRuns(backend);
    })().catch((error: unknown) => setRunsError(describeAgentRunError(error)));
  }, [loadRuns]);

  const workingCount = AGENTS.filter((agent) => agent.status === 'working').length;
  const agentCount = AGENTS.length;
  const summaryKey =
    agentCount === 1 ? 'agents.summary.one' : 'agents.summary.other';

  const openAgent = (agent: Agent) => {
    setSelectedAgent(agent);
    setSheetOpen(true);
  };

  const closeSheet = () => setSheetOpen(false);

  const openCommand = () => {
    if (embedded) {
      openApp('command');
    } else {
      navigate('command');
    }
  };

  const openTasks = () => {
    setSheetOpen(false);
    if (embedded) {
      openApp('tasks');
    } else {
      navigate('tasks');
    }
  };

  return (
    <div
      className={cn(
        'aether-scroll h-full overflow-y-auto page-pad',
        embedded ? 'pb-5 pt-4' : 'pb-8 pt-7',
      )}
      data-testid="agents-page"
    >
      <div className="mx-auto flex w-full max-w-[1180px] flex-col">
        {embedded ? (
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              {backendKind === 'demo' ? <DemoBadge /> : null}
              <span className="text-[10.5px] font-medium text-muted">
                {t(summaryKey, { count: agentCount, working: workingCount })}
              </span>
            </div>
            <div className="flex items-center gap-1.5">
              <Button
                variant="ghost"
                size="sm"
                data-testid="agents-view-tasks"
                trailingIcon={<ArrowRight className="size-3" />}
                onClick={openTasks}
              >
                {t('agents.viewTasks')}
              </Button>
              <Button
                size="sm"
                leadingIcon={<Sparkles className="size-3.5" />}
                onClick={openCommand}
              >
                {t('agents.createPlan')}
              </Button>
            </div>
          </div>
        ) : (
          <>
            <PageHeader
              eyebrow={t('agents.eyebrow')}
              title={t('agents.title')}
              description={t('agents.description')}
              actions={
                <>
                  {backendKind === 'demo' ? <DemoBadge /> : null}
                  <Button
                    data-testid="agents-create-plan"
                    leadingIcon={<Sparkles className="size-3.5" />}
                    onClick={openCommand}
                  >
                    {t('agents.createPlan')}
                  </Button>
                </>
              }
            />

            {/* P1-3A-2: the sandbox disclaimer describes the demo store. In core
                mode the page reads real AgentRuns, so claiming "no agent backend"
                would be a false statement about live state. */}
            {backendKind === 'demo' ? (
              <div
                data-testid="agents-demo-note"
                className="mt-4 flex flex-wrap items-center gap-x-2 gap-y-1 rounded-[14px] border border-line/[0.06] bg-line/[0.02] px-3 py-2 text-[10.5px] leading-relaxed text-muted"
              >
                <FlaskConical className="size-3 shrink-0" strokeWidth={1.8} aria-hidden />
                <p className="font-semibold text-ink-2">{t('agents.demoNote.title')}</p>
                <p>{t('agents.demoNote.body')}</p>
              </div>
            ) : null}

            <SectionHeading
              className="mt-7"
              title={t('agents.section.title')}
              description={t('agents.section.description')}
              action={
                <div className="flex items-center gap-1.5">
                  <span className="hidden text-[10.5px] font-medium text-muted sm:inline">
                    {workingCount === 1
                      ? t('agents.workingNow.one')
                      : t('agents.workingNow.other', { count: workingCount })}
                  </span>
                  <Button
                    variant="ghost"
                    size="sm"
                    data-testid="agents-view-tasks"
                    trailingIcon={<ArrowRight className="size-3" />}
                    onClick={openTasks}
                  >
                    {t('agents.viewTasks')}
                  </Button>
                </div>
              }
            />
          </>
        )}

        {/* P1-2E-B2-6: live AgentRun recovery state, read from the Host. */}
        <section className="mt-7" data-testid="agents-recovery-section">
          <SectionHeading
            title={t('tasks.recovery.section.title')}
            description={t('tasks.recovery.section.description')}
            action={
              <Button
                variant="ghost"
                size="sm"
                data-testid="agents-recovery-refresh"
                leadingIcon={<RefreshCw className="size-3" />}
                onClick={refreshRuns}
                disabled={runsLoading}
              >
                {t('tasks.recovery.section.refresh')}
              </Button>
            }
          />

          {runsError ? (
            <div
              className="mt-3 rounded-xl border border-rose/30 bg-rose/10 px-3 py-2 text-[11px] leading-relaxed text-rose-200"
              data-testid="agents-recovery-error"
            >
              {runsError}
            </div>
          ) : null}

          {runs.length === 0 ? (
            <p
              className="mt-3 text-[11.5px] text-muted"
              data-testid="agents-recovery-empty"
            >
              {runsLoading ? t('tasks.recovery.section.loading') : t('tasks.recovery.section.empty')}
            </p>
          ) : (
            <div className="mt-3 grid grid-cols-[repeat(auto-fit,minmax(min(100%,320px),1fr))] gap-3">
              {runs.map((run) => {
                const id = run.agent_run_id;
                const loaded = id in histories;
                const loading = historyLoading[id] === true;
                const failed = historyErrors[id];
                // Three states, kept distinct so a reader is never told "no
                // decisions" while the request is simply still in flight:
                //   undefined  -> not requested yet (panel omits the section)
                //   null       -> requested, no payload yet (loading or failed)
                //   object     -> loaded, possibly with zero decisions
                return (
                  <div key={id} className="flex flex-col gap-3">
                    <RecoveryPanel
                      run={run}
                      history={
                        loaded ? histories[id] : loading || failed ? null : undefined
                      }
                      historyError={
                        failed ??
                        (loading
                          ? t('tasks.recovery.section.loading')
                          : null)
                      }
                    />
                    <AgentResultPanel
                      agentRunId={id}
                      state={
                        resultErrors[id]
                          ? { kind: 'error', message: resultErrors[id] }
                          : resultLoading[id] === true
                            ? { kind: 'loading' }
                            : id in results
                              ? results[id]
                                ? { kind: 'ready', result: results[id]! }
                                : { kind: 'empty' }
                              : { kind: 'loading' }
                      }
                    />
                  </div>
                );
              })}
            </div>
          )}
        </section>
        {/* OSS-3.6-R1: the cards below describe configured roles, not registered
            agents. Nothing on this page can start one, and none of the numbers on
            a card come from the Core; saying so here keeps the distinction from
            the live AgentRun history above explicit. */}
        <div
          className={cn(
            'mt-4 flex flex-wrap items-center gap-x-2 gap-y-1 rounded-[14px] border border-line/[0.06] bg-line/[0.02] px-3 py-2 text-[10.5px] leading-relaxed text-muted',
          )}
          data-testid="agents-config-template-note"
        >
          <Layers className="size-3 shrink-0" strokeWidth={1.8} aria-hidden />
          <p className="font-semibold text-ink-2">{t('agents.templateNote.title')}</p>
          <p>{t('agents.templateNote.body')}</p>
        </div>
        <div
          className={cn(
            'grid grid-cols-[repeat(auto-fit,minmax(min(100%,300px),1fr))] gap-4',
            'mt-3',
          )}
        >
          {AGENTS.map((agent) => (
            <AgentCard key={agent.id} agent={agent} onOpen={openAgent} />
          ))}
        </div>
      </div>

      <AgentDetailSheet
        agent={selectedAgent}
        open={sheetOpen}
        onClose={closeSheet}
        onViewTasks={openTasks}
      />
    </div>
  );
}
