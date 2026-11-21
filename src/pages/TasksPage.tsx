import { motion } from 'framer-motion';
import { FlaskConical, RotateCcw, SearchX, Sparkles } from 'lucide-react';
import { useMemo, useState } from 'react';
import { TaskDetailSheet } from '@/components/tasks/TaskDetailSheet';
import { TaskRow } from '@/components/tasks/TaskRow';
import { TaskToolbar, type TaskFilter } from '@/components/tasks/TaskToolbar';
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
    tr(agent.name),
    tr(agent.shortName),
    ...task.tags.map((tag) => tr(tag)),
  ].some((value) => value.toLowerCase().includes(needle));
}

export function TasksPage({ embedded = false }: { embedded?: boolean }) {
  const { tasks, startTask, cancelTask } = useTaskEngine();
  const { t, tr } = useI18n();
  const [filter, setFilter] = useState<TaskFilter>('all');
  const [query, setQuery] = useState('');
  const [selectedTask, setSelectedTask] = useState<TaskRecord | null>(null);
  const [sheetOpen, setSheetOpen] = useState(false);
  const [createOpen, setCreateOpen] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);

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

  /* Keep source order — the demo library is pre-grouped, and the Command Center
     prepends new simulated plans so they surface at the top of the list. */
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

  const openTask = (task: TaskRecord) => {
    setSelectedTask(task);
    setSheetOpen(true);
  };

  const closeSheet = () => setSheetOpen(false);

  /* The detail sheet must show live state from the authoritative store. */
  const liveSelectedTask = selectedTask
    ? (tasks.find((task) => task.id === selectedTask.id) ?? selectedTask)
    : null;

  const handleStart = (taskId: string) => {
    setActionError(null);
    if (!startTask(taskId)) {
      setActionError(t('tasks.events.failed'));
    }
  };

  const handleCancel = (taskId: string) => {
    setActionError(null);
    if (!cancelTask(taskId)) {
      setActionError(t('tasks.events.failed'));
    }
  };

  const closeCreate = () => setCreateOpen(false);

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
              <DemoBadge />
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
                  <DemoBadge />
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
