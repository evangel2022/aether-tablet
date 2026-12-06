import { motion } from 'framer-motion';
import { FlaskConical, RotateCcw, SearchX, Sparkles } from 'lucide-react';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { TaskDetailSheet } from '@/components/tasks/TaskDetailSheet';
import { TaskRow } from '@/components/tasks/TaskRow';
import { TaskToolbar, type TaskFilter } from '@/components/tasks/TaskToolbar';
import { DeleteTaskDialog } from '@/components/tasks/DeleteTaskDialog';
import { TaskCreateDialog } from '@/components/tasks/TaskCreateDialog';
import { Button } from '@/components/ui/Button';
import { DemoBadge } from '@/components/ui/Badge';
import { EmptyState } from '@/components/ui/EmptyState';
import { PageHeader } from '@/components/ui/PageHeader';
import { getAgent } from '@/data/agents';
import { useI18n, type TranslationKey } from '@/i18n';
import { cn } from '@/lib/cn';
import { useTaskEngine } from '@/state/task-engine';
import type { LocalizedText, TaskRecord, TaskStatus } from '@/types';

/** Labels shared by the summary line, the empty state and the filter pills. */
const STATUS_FILTER_KEYS = {
  queued: 'status.queued',
  running: 'status.running',
  review: 'status.review',
  completed: 'status.completed',
  cancelled: 'status.cancelled',
  failed: 'status.failed',
} as const satisfies Record<TaskStatus, TranslationKey>;

const EMPTY_TITLE_KEYS = {
  queued: 'tasks.empty.filteredTitle.queued',
  running: 'tasks.empty.filteredTitle.running',
  review: 'tasks.empty.filteredTitle.review',
  completed: 'tasks.empty.filteredTitle.completed',
  cancelled: 'tasks.empty.filteredTitle.cancelled',
  failed: 'tasks.empty.filteredTitle.failed',
} as const satisfies Record<TaskStatus, TranslationKey>;

type Translate = (
  key: TranslationKey,
  vars?: Record<string, string | number>,
) => string;

/** Natural count phrasing in both languages: "1 task" / "2 tasks" vs "1 个任务". */
function formatTaskCount(t: Translate, count: number): string {
  return count === 1
    ? t('tasks.count.one', { count })
    : t('tasks.count.other', { count });
}

function matchesQuery(
  task: TaskRecord,
  needle: string,
  tr: (value: LocalizedText) => string,
): boolean {
  const agent = getAgent(task.agentId);
  return [
    tr(task.title),
    tr(task.description),
    // An unknown agent contributes its raw id, so searching for `b26u-agent`
    // still finds the task even though no display name exists for it.
    agent ? tr(agent.name) : task.agentId,
    agent ? tr(agent.shortName) : '',
    ...task.tags.map((tag) => tr(tag)),
  ].some((value) => value.toLowerCase().includes(needle));
}

export function TasksPage({ embedded = false }: { embedded?: boolean }) {
  const {
    tasks,
    startTask,
    cancelTask,
    cancelTaskViaBackend,
    refresh,
    getTaskViaBackend,
    loading,
    backendError,
    actionError: backendActionError,
    clearActionError,
    backendKind,
  } = useTaskEngine();
  const { t, tr } = useI18n();
  const [filter, setFilter] = useState<TaskFilter>('all');
  const [query, setQuery] = useState('');
  const [selectedTask, setSelectedTask] = useState<TaskRecord | null>(null);
  const [sheetOpen, setSheetOpen] = useState(false);
  const [createOpen, setCreateOpen] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

  /**
   * Detail-read sequencing (independent of the engine's list `requestSeq`).
   *
   * Opening A then B issues two reads. The browser may resolve them in any
   * order, so every read carries a ticket and only the newest ticket may
   * update the sheet. Invalidating the ticket (close, unmount, or a new open)
   * makes any still-pending response a no-op.
   */
  const detailSeq = useRef(0);
  const detailTicket = useRef(0);

  const counts = useMemo<Record<TaskFilter, number>>(() => {
    const next: Record<TaskFilter, number> = {
      all: tasks.length,
      queued: 0,
      running: 0,
      review: 0,
      completed: 0,
      cancelled: 0,
      failed: 0,
    };
    for (const task of tasks) {
      next[task.status] += 1;
    }
    return next;
  }, [tasks]);

  /* P0-7.7: in core mode the engine already holds Tasks newest-first (see
     `refresh` in task-engine), so the source order is the display order. Demo
     fixtures keep their authored order, which the Command Center prepends to. */
  const filteredTasks = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return tasks
      .filter((task) => filter === 'all' || task.status === filter)
      .filter((task) => (needle ? matchesQuery(task, needle, tr) : true));
  }, [tasks, filter, query, tr]);

  const summary = useMemo(() => {
    const trimmed = query.trim();
    if (trimmed) {
      const filterLabel = filter === 'all' ? null : t(STATUS_FILTER_KEYS[filter]);
      return filterLabel
        ? t('tasks.summary.searchInFilter', {
            tasks: formatTaskCount(t, filteredTasks.length),
            query: trimmed,
            filter: filterLabel,
          })
        : t('tasks.summary.search', {
            tasks: formatTaskCount(t, filteredTasks.length),
            query: trimmed,
          });
    }
    if (filter !== 'all') {
      return t('tasks.summary.filtered', {
        filtered: filteredTasks.length,
        total: tasks.length,
        filter: t(STATUS_FILTER_KEYS[filter]),
      });
    }
    return t('tasks.summary.all', {
      tasks: formatTaskCount(t, tasks.length),
      active: counts.running,
      review: counts.review,
      completed: counts.completed,
    });
  }, [counts, filter, filteredTasks.length, query, t, tasks.length]);

  const simulatedCount = tasks.filter((task) => task.origin === 'simulated').length;
  const isFiltered = filter !== 'all' || query.trim().length > 0;

  const resetFilters = () => {
    setFilter('all');
    setQuery('');
  };

  /* The primary creation entry point opens the task dialog. */
  const openNewPlan = () => setCreateOpen(true);

  /**
   * Invalidate every in-flight detail read.
   *
   * Called when the sheet closes, when a different task is opened, and on
   * unmount. Any response that is still pending afterwards is ignored, so it
   * can neither reopen the sheet nor overwrite a newer selection.
   */
  const invalidateDetailReads = useCallback(() => {
    detailTicket.current = ++detailSeq.current;
  }, []);

  /** Drop in-flight reads when the page goes away. */
  useEffect(() => invalidateDetailReads, [invalidateDetailReads]);

  /**
   * Open the detail sheet for a task and refresh it from the selected backend.
   *
   * The row we already have is shown immediately; the backend response replaces
   * it only if that read is still the newest one. A stale response — because a
   * newer task was opened, the sheet was closed, or the page unmounted — is
   * discarded and changes nothing.
   */
  const openTask = (task: TaskRecord) => {
    setSelectedTask(task);
    setSheetOpen(true);
    // A new open supersedes every earlier read.
    const ticket = ++detailSeq.current;
    detailTicket.current = ticket;
    // P0-7.1: a locally-simulated Task has no counterpart in the Core Host, so
    // re-reading it from the backend can only fail with `TASK_NOT_FOUND`. The
    // sheet already holds the full record, so skip the read rather than
    // surfacing an error the user cannot act on. Host-backed Tasks still
    // refresh as before.
    if (task.hostBacked !== true) return;
    // `isCurrent` makes the engine itself reject a stale success or failure, so
    // a superseded read cannot publish an error banner either.
    void getTaskViaBackend(task.id, () => ticket === detailTicket.current).then((fresh) => {
      if (ticket !== detailTicket.current) return;
      if (fresh) setSelectedTask(fresh);
    });
  };

  /**
   * Close the sheet and discard any in-flight detail read.
   *
   * Without the invalidation a slow response could re-populate `selectedTask`
   * after the user closed the sheet.
   */
  const closeSheet = () => {
    invalidateDetailReads();
    setSheetOpen(false);
  };

  /* The detail sheet must show live state from the authoritative store. */
  const liveSelectedTask = selectedTask
    ? (tasks.find((task) => task.id === selectedTask.id) ?? selectedTask)
    : null;

  const handleStart = (taskId: string) => {
    clearActionError();
    setActionError(null);
    if (!startTask(taskId)) {
      // In core mode `startTask` refuses and sets a backend action error; do not
      // overwrite it with a generic message.
      if (backendKind === 'demo') setActionError(t('tasks.events.failed'));
    }
  };

  /**
   * Stop a Task.
   *
   * P0-7.4: in core mode the stop must reach the Rust Host, which records a
   * real cancelled terminal state. The local cancelTask is the demo
   * executor and is only correct when the demo backend owns the Task.
   */
  const handleCancel = (taskId: string) => {
    clearActionError();
    setActionError(null);
    if (backendKind === 'core') {
      void cancelTaskViaBackend(taskId).then((record) => {
        if (record === null) setActionError(t('tasks.events.failed'));
      });
      return;
    }
    if (!cancelTask(taskId)) {
      setActionError(t('tasks.events.failed'));
    }
  };

  /**
   * Refresh entry: re-read the list from the selected backend.
   *
   * On failure the already-displayed tasks are retained; `refresh` reports the
   * error and the banner above shows it.
   */
  const handleRefresh = () => {
    clearActionError();
    setActionError(null);
    void refresh().catch(() => {
      /* error already surfaced through backendError */
    });
  };

  const closeCreate = () => setCreateOpen(false);

  /**
   * The Task the delete dialog is open for, or `null`.
   *
   * Holding the whole record rather than just an id is what lets the dialog show
   * the title the user is about to lose.
   */
  /** One-shot confirmation shown above the list after a successful delete. */
  const [deleteNotice, setDeleteNotice] = useState<string | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<TaskRecord | null>(null);

  const handleDelete = (task: TaskRecord) => {
    clearActionError();
    setActionError(null);
    setDeleteTarget(task);
  };

  const handleDeleted = (_taskId: string, replayed: boolean) => {
    // The engine has already dropped the row. This only announces it -- and says
    // "already deleted" when the Host replayed an earlier identical request, so a
    // double click is not reported as a fresh deletion.
    setActionError(null);
    setDeleteNotice(replayed ? t('tasks.delete.successReplayed') : t('tasks.delete.success'));
  };

  const trimmedQuery = query.trim();
  const emptyTitle = trimmedQuery
    ? t('tasks.empty.searchTitle')
    : filter === 'all'
      ? t('tasks.empty.title')
      : t(EMPTY_TITLE_KEYS[filter]);
  const emptyDescription = trimmedQuery
    ? filter === 'all'
      ? t('tasks.empty.searchDescription', { query: trimmedQuery })
      : t('tasks.empty.searchDescriptionFiltered', { query: trimmedQuery })
    : t('tasks.empty.description');

  return (
    <div
      className={cn(
        'aether-scroll h-full overflow-y-auto page-pad',
        embedded ? 'pb-5 pt-4' : 'pb-8 pt-7',
      )}
      data-testid="tasks-page"
    >
      <div className="mx-auto flex w-full max-w-[1180px] flex-col">
        {embedded ? (
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2">
              {backendKind === 'demo' ? <DemoBadge /> : null}
              <span className="text-[10.5px] font-medium text-muted">
                {t('tasks.embeddedSummary', {
                  tasks: formatTaskCount(t, counts.all),
                  active: counts.running,
                  review: counts.review,
                })}
              </span>
            </div>
            <Button
              size="sm"
              leadingIcon={<Sparkles className="size-3.5" />}
              onClick={openNewPlan}
            >
              {t('tasks.newPlan')}
            </Button>
          </div>
        ) : (
          <>
            <PageHeader
              eyebrow={t('tasks.eyebrow')}
              title={t('tasks.title')}
              description={t('tasks.description')}
              actions={
                <>
                  {backendKind === 'demo' ? <DemoBadge /> : null}
                  <Button
                    variant="secondary"
                    data-testid="tasks-refresh"
                    onClick={handleRefresh}
                    disabled={loading}
                    leadingIcon={<RotateCcw className={cn('size-3.5', loading && 'animate-spin')} />}
                  >
                    {t('common.retry')}
                  </Button>
                  <Button
                    data-testid="tasks-new-plan"
                    leadingIcon={<Sparkles className="size-3.5" />}
                    onClick={openNewPlan}
                  >
                    {t('tasks.newPlan')}
                  </Button>
                </>
              }
            />

            {/* Backend read/action failures are surfaced, never masked. */}
            {backendError || backendActionError ? (
              <p
                role="alert"
                data-testid="tasks-backend-error"
                className="mt-3 rounded-[12px] border border-danger/25 bg-danger/[0.04] px-3 py-2 text-[11px] leading-relaxed text-danger"
              >
                {backendError
                  ? `${t('tasks.summary.refreshFailed')}: ${backendError}`
                  : backendActionError}
              </p>
            ) : null}

            {/* The delete confirmation is a one-shot acknowledgement: it is
                cleared as soon as another action starts, so it never lingers next
                to a list that has moved on. */}
            {deleteNotice !== null ? (
              <p
                data-testid="tasks-delete-notice"
                className="mt-3 rounded-[12px] border border-accent/25 bg-accent/[0.05] px-3 py-2 text-[11px] leading-relaxed text-accent-strong"
              >
                {deleteNotice}
              </p>
            ) : null}

            {/* P0-7.3: the demo/simulation note only applies when the demo
                dataset is the source of truth. In core mode the list is real
                Host data, so showing it would misreport the product. */}
            {backendKind === 'demo' ? (
            <div className="mt-4 flex items-start gap-2 rounded-[14px] border border-line/[0.06] bg-line/[0.02] px-3 py-2 text-[10.5px] leading-relaxed text-muted">
              <FlaskConical
                className="mt-0.5 size-3 shrink-0"
                strokeWidth={1.8}
                aria-hidden
              />
              <p>
                {t('tasks.demoNote')}
                {simulatedCount > 0
                  ? t(
                      simulatedCount === 1
                        ? 'tasks.demoNote.simulated.one'
                        : 'tasks.demoNote.simulated.other',
                      { count: simulatedCount },
                    )
                  : null}
              </p>
            </div>
            ) : null}
          </>
        )}

        <TaskToolbar
          filter={filter}
          onFilterChange={setFilter}
          query={query}
          onQueryChange={setQuery}
          counts={counts}
          summary={summary}
          isFiltered={isFiltered}
          onReset={resetFilters}
          dense={embedded}
        />

        {filteredTasks.length === 0 ? (
          <div className="mt-3" data-testid="tasks-empty">
            <EmptyState
              icon={trimmedQuery ? SearchX : RotateCcw}
              title={emptyTitle}
              description={emptyDescription}
              action={
                <Button
                  variant="secondary"
                  size="sm"
                  leadingIcon={<RotateCcw className="size-3.5" />}
                  onClick={resetFilters}
                >
                  {t('common.resetFilters')}
                </Button>
              }
            />
          </div>
        ) : (
          <div
            data-testid="task-list"
            className="mt-3 overflow-hidden rounded-[24px] border border-line/[0.07] bg-surface/55 shadow-[0_14px_36px_-30px_rgb(var(--shadow-tint)/0.45)]"
          >
            {filteredTasks.map((task, index) => (
              <motion.div
                key={task.id}
                initial={{ opacity: 0, y: 6 }}
                animate={{ opacity: 1, y: 0 }}
                transition={{
                  duration: 0.26,
                  delay: Math.min(index * 0.025, 0.2),
                  ease: [0.22, 1, 0.36, 1],
                }}
                className="border-b border-line/[0.05] last:border-b-0"
              >
                <TaskRow
                  task={task}
                  onOpen={openTask}
                  onStart={handleStart}
                  onCancel={handleCancel}
                  onDelete={handleDelete}
                />
              </motion.div>
            ))}
          </div>
        )}
      </div>

      <TaskDetailSheet
        task={liveSelectedTask}
        open={sheetOpen}
        onClose={closeSheet}
        onStart={handleStart}
        onCancel={handleCancel}
      />
      <DeleteTaskDialog
        task={deleteTarget}
        onClose={() => setDeleteTarget(null)}
        onDeleted={handleDeleted}
      />
      <TaskCreateDialog
        open={createOpen}
        onClose={closeCreate}
        onCreated={(taskId) => {
          const created = tasks.find((task) => task.id === taskId);
          if (created) openTask(created);
        }}
      />
      {actionError ? (
        <p role="alert" className="mt-3 text-[11px] text-danger">
          {actionError}
        </p>
      ) : null}
    </div>
  );
}
