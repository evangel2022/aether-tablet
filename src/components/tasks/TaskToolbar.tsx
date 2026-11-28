import { RotateCcw } from 'lucide-react';
import { FilterPills, type FilterOption } from '@/components/ui/FilterPills';
import { SearchField } from '@/components/ui/SearchField';
import { useI18n, type TranslationKey } from '@/i18n';
import { cn } from '@/lib/cn';
import type { TaskStatus } from '@/types';

export type TaskFilter = 'all' | TaskStatus;

const STATUS_LABEL_KEYS = {
  queued: 'status.queued',
  running: 'status.running',
  review: 'status.review',
  completed: 'status.completed',
  cancelled: 'status.cancelled',
  failed: 'status.failed',
} as const satisfies Record<TaskStatus, TranslationKey>;

interface TaskToolbarProps {
  filter: TaskFilter;
  onFilterChange: (filter: TaskFilter) => void;
  query: string;
  onQueryChange: (query: string) => void;
  counts: Record<TaskFilter, number>;
  summary: string;
  isFiltered: boolean;
  onReset: () => void;
  dense?: boolean;
}

export function TaskToolbar({
  filter,
  onFilterChange,
  query,
  onQueryChange,
  counts,
  summary,
  isFiltered,
  onReset,
  dense = false,
}: TaskToolbarProps) {
  const { t } = useI18n();

  // P0-7.3: ordinary Tasks are never routed through human review, so a
  // long-lived review filter chip would advertise a step that cannot happen.
  // A Task that somehow IS in that state is still listed under the all filter.
  const statusFilters: { value: TaskStatus; label: string }[] = (
    ['queued', 'running', 'completed', 'cancelled', 'failed'] as const
  ).map((value) => ({ value, label: t(STATUS_LABEL_KEYS[value]) }));

  const options: FilterOption<TaskFilter>[] = [
    { value: 'all', label: t('common.all'), count: counts.all },
    ...statusFilters.map((item) => ({ ...item, count: counts[item.value] })),
  ];

  return (
    <div className={cn(dense ? 'mt-3' : 'mt-6')}>
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div data-testid="task-filters">
          <FilterPills
            options={options}
            value={filter}
            onChange={onFilterChange}
            ariaLabel={t('tasks.filter.aria')}
          />
        </div>
        <SearchField
          value={query}
          onChange={onQueryChange}
          placeholder={t('tasks.search.placeholder')}
          ariaLabel={t('tasks.search.aria')}
          className="w-full sm:w-[250px]"
        />
      </div>

      <div className="mt-3 flex flex-wrap items-center justify-between gap-2">
        <p
          data-testid="task-count-summary"
          aria-live="polite"
          className="text-[11.5px] leading-relaxed text-muted"
        >
          {summary}
        </p>
        {isFiltered && (
          <button
            type="button"
            onClick={onReset}
            className="inline-flex items-center gap-1 rounded-full px-2 py-1 text-[11px] font-medium text-accent-strong transition-opacity duration-200 hover:opacity-70"
          >
            <RotateCcw className="size-3" strokeWidth={2} aria-hidden />
            {t('common.resetFilters')}
          </button>
        )}
      </div>
    </div>
  );
}
