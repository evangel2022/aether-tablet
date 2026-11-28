import { AnimatePresence, motion } from 'framer-motion';
import { X } from 'lucide-react';
import { useEffect, useId, useRef, useState, type FormEvent } from 'react';
import { createPortal } from 'react-dom';
import { AGENTS } from '@/data/agents';
import { useI18n, type TranslationKey } from '@/i18n';
import { cn } from '@/lib/cn';
import { Button } from '@/components/ui/Button';
import {
  TASK_SCENARIOS,
  TASK_TITLE_MAX,
  useTaskEngine,
  type CreateTaskErrorKey,
} from '@/state/task-engine';
import type { AgentId, TaskScenario } from '@/types';

interface TaskCreateDialogProps {
  open: boolean;
  onClose: () => void;
  onCreated?: (taskId: string) => void;
}

const SCENARIO_LABEL_KEYS: Record<TaskScenario, TranslationKey> = {
  success: 'tasks.create.scenario.success',
  failure: 'tasks.create.scenario.failure',
  timeout: 'tasks.create.scenario.timeout',
};

/**
 * Create a demo task: title, description, demo agent and a deterministic demo
 * outcome. No agent is executed; the engine simulates the lifecycle locally.
 */
export function TaskCreateDialog({ open, onClose, onCreated }: TaskCreateDialogProps) {
  const { t, tr } = useI18n();
  const { createTaskViaBackend } = useTaskEngine();
  const titleId = useId();
  const titleInputRef = useRef<HTMLInputElement>(null);
  const [title, setTitle] = useState('');
  const [description, setDescription] = useState('');
  const [agentId, setAgentId] = useState<string>('');
  const [scenario, setScenario] = useState<TaskScenario>('success');
  const [errorKey, setErrorKey] = useState<CreateTaskErrorKey | null>(null);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!open) return;
    titleInputRef.current?.focus();
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [open, onClose]);

  useEffect(() => {
    if (open) return;
    setTitle('');
    setDescription('');
    setAgentId('');
    setScenario('success');
    setErrorKey(null);
    setSubmitting(false);
  }, [open]);

  if (typeof document === 'undefined') return null;

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (submitting) return;
    setErrorKey(null);
    setSubmitting(true);
    try {
      // Go through the selected backend: demo keeps the deterministic path,
      // core calls the Rust Host. A failure never leaves a phantom task.
      const result = await createTaskViaBackend({ title, description, agentId, scenario });
      if (!result.ok) {
        setErrorKey(result.errorKey);
        return;
      }
      onCreated?.(result.task.id);
      onClose();
    } finally {
      setSubmitting(false);
    }
  };

  const disabled = submitting || title.trim().length === 0 || agentId === '';

  return createPortal(
    <AnimatePresence>
      {open && (
        <motion.div
          className="fixed inset-0 z-[190] flex items-center justify-center p-4"
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          transition={{ duration: 0.18 }}
        >
          <button
            type="button"
            aria-label={t('common.dismissDetails')}
            onClick={onClose}
            className="absolute inset-0 bg-[#081120]/25 backdrop-blur-[2px]"
          />
          <motion.form
            role="dialog"
            aria-modal="true"
            aria-labelledby={titleId}
            data-testid="task-create-dialog"
            onSubmit={handleSubmit}
            initial={{ opacity: 0, y: 10, scale: 0.99 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: 8, scale: 0.99 }}
            transition={{ duration: 0.2, ease: [0.22, 1, 0.36, 1] }}
            className="relative flex max-h-[86vh] w-full max-w-[520px] flex-col overflow-hidden rounded-[22px] border border-line/70 bg-surface/95 shadow-float"
          >
            <header className="flex items-start justify-between gap-3 border-b border-line/60 px-5 py-4">
              <div>
                <h2 id={titleId} className="text-[15px] font-semibold text-ink">
                  {t('tasks.create.title')}
                </h2>
                <p className="mt-1 text-[12px] leading-relaxed text-muted">
                  {t('tasks.create.description')}
                </p>
              </div>
              <button
                type="button"
                onClick={onClose}
                aria-label={t('common.dismissDetails')}
                className="rounded-full p-1.5 text-muted transition hover:bg-line/40 hover:text-ink"
              >
                <X className="size-4" aria-hidden />
              </button>
            </header>

            <div className="flex flex-col gap-4 overflow-y-auto px-5 py-4">
              <label className="flex flex-col gap-1.5 text-[12px] font-medium text-ink">
                {t('tasks.create.field.title')}
                <input
                  ref={titleInputRef}
                  data-testid="task-create-title"
                  value={title}
                  maxLength={TASK_TITLE_MAX}
                  onChange={(event) => setTitle(event.target.value)}
                  placeholder={t('tasks.create.field.titlePlaceholder')}
                  aria-invalid={errorKey === 'tasks.create.error.titleRequired'}
                  className="rounded-xl border border-line/70 bg-surface px-3 py-2 text-[13px] font-normal text-ink outline-none transition focus:border-accent focus:ring-2 focus:ring-accent/20"
                />
              </label>

              <label className="flex flex-col gap-1.5 text-[12px] font-medium text-ink">
                {t('tasks.create.field.description')}
                <textarea
                  data-testid="task-create-description"
                  value={description}
                  rows={3}
                  onChange={(event) => setDescription(event.target.value)}
                  placeholder={t('tasks.create.field.descriptionPlaceholder')}
                  className="resize-none rounded-xl border border-line/70 bg-surface px-3 py-2 text-[13px] font-normal text-ink outline-none transition focus:border-accent focus:ring-2 focus:ring-accent/20"
                />
              </label>

              <label className="flex flex-col gap-1.5 text-[12px] font-medium text-ink">
                {t('tasks.create.field.agent')}
                <select
                  data-testid="task-create-agent"
                  value={agentId}
                  onChange={(event) => setAgentId(event.target.value)}
                  className="rounded-xl border border-line/70 bg-surface px-3 py-2 text-[13px] font-normal text-ink outline-none transition focus:border-accent focus:ring-2 focus:ring-accent/20"
                >
                  <option value="">{t('tasks.create.field.agentPlaceholder')}</option>
                  {AGENTS.map((agent) => (
                    <option key={agent.id} value={agent.id}>
                      {tr(agent.name)}
                    </option>
                  ))}
                </select>
              </label>

              <fieldset className="flex flex-col gap-2 text-[12px] font-medium text-ink">
                <legend>{t('tasks.create.field.scenario')}</legend>
                <div className="flex flex-wrap gap-2" data-testid="task-create-scenario">
                  {TASK_SCENARIOS.map((value) => (
                    <button
                      key={value}
                      type="button"
                      onClick={() => setScenario(value)}
                      aria-pressed={scenario === value}
                      className={cn(
                        'rounded-full border px-3 py-1.5 text-[12px] transition',
                        scenario === value
                          ? 'border-accent bg-accent/10 text-accent'
                          : 'border-line/70 text-muted hover:border-accent/40 hover:text-ink',
                      )}
                    >
                      {t(SCENARIO_LABEL_KEYS[value])}
                    </button>
                  ))}
                </div>
                <p className="text-[11px] font-normal leading-relaxed text-muted">
                  {t('tasks.create.scenario.hint')}
                </p>
              </fieldset>

              {errorKey ? (
                <p
                  data-testid="task-create-error"
                  role="alert"
                  className="rounded-xl border border-danger/30 bg-danger/5 px-3 py-2 text-[12px] text-danger"
                >
                  {t(errorKey)}
                </p>
              ) : null}
            </div>

            <footer className="flex items-center justify-end gap-2 border-t border-line/60 px-5 py-3">
              <Button type="button" variant="ghost" onClick={onClose}>
                {t('tasks.create.cancel')}
              </Button>
              <Button
                type="submit"
                variant="primary"
                disabled={disabled}
                data-testid="task-create-submit"
              >
                {submitting ? t('tasks.create.submitting') : t('tasks.create.submit')}
              </Button>
            </footer>
          </motion.form>
        </motion.div>
      )}
    </AnimatePresence>,
    document.body,
  );
}

/** Restrict the agent id type at the boundary without a cast at each call site. */
export type DemoAgentId = AgentId;
