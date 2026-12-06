import { AnimatePresence, motion } from 'framer-motion';
import { AlertTriangle, X } from 'lucide-react';
import { useEffect, useId, useRef, useState } from 'react';
import { createPortal } from 'react-dom';

import { Button } from '@/components/ui/Button';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import { useTaskEngine } from '@/state/task-engine';
import type { TaskRecord } from '@/types';

interface DeleteTaskDialogProps {
  /** The Task to delete, or `null` when the dialog is closed. */
  task: TaskRecord | null;
  onClose: () => void;
  /** Called once the Host has committed the delete and the row has been dropped. */
  onDeleted?: (taskId: string, replayed: boolean) => void;
}

/**
 * Confirm and perform a Task delete (P1-8-2 surface).
 *
 * # Why a dialog and not `window.confirm`
 *
 * The dialog has to carry two things a native confirm cannot: the Task identity
 * (so a user deleting from a busy list can see which one this is), and a real
 * error surface. A delete can legitimately be refused -- the Task went back to
 * `running`, or another client already moved its revision -- and that refusal has
 * to appear inside the dialog rather than close over it and vanish.
 *
 * # What it does not do
 *
 * It never removes the row itself: `deleteTaskViaBackend` drops it only after the
 * Host confirms. On failure the dialog stays open with the reason and the Task is
 * still in the list.
 */
export function DeleteTaskDialog({ task, onClose, onDeleted }: DeleteTaskDialogProps) {
  const { t, tr } = useI18n();
  const { deleteTaskViaBackend } = useTaskEngine();
  const titleId = useId();
  const [deleting, setDeleting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /**
   * Synchronous double-submit guard.
   *
   * `deleting` is React state, so a second click dispatched in the same batch
   * still observes `false` and would send a second request. The ref is set before
   * the state update and read on every click, which is what makes the guard hold
   * for two clicks in one event loop turn as well as across renders.
   */
  const inFlight = useRef(false);

  const open = task !== null;

  // Reset per Task: a previous failure must not greet the next one.
  useEffect(() => {
    setDeleting(false);
    setError(null);
    inFlight.current = false;
  }, [task?.id]);

  if (task === null) {
    return null;
  }

  const handleConfirm = () => {
    if (inFlight.current || deleting) return;
    inFlight.current = true;
    setDeleting(true);
    setError(null);
    void deleteTaskViaBackend(task.id).then((outcome) => {
      inFlight.current = false;
      setDeleting(false);
      if (outcome.ok) {
        onDeleted?.(task.id, outcome.replayed);
        onClose();
        return;
      }
      // The engine already published the reason; show it here too so the user
      // does not have to find the page-level banner behind the overlay.
      setError(t('tasks.delete.failed'));
    });
  };

  return createPortal(
    <AnimatePresence>
      {open && (
        <motion.div
          className="fixed inset-0 z-[195] flex items-center justify-center p-4"
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          transition={{ duration: 0.18 }}
        >
          <button
            type="button"
            aria-label={t('common.dismissDetails')}
            onClick={() => {
              if (!deleting) onClose();
            }}
            className="absolute inset-0 bg-[#081120]/25 backdrop-blur-[2px]"
          />
          <motion.div
            role="dialog"
            aria-modal="true"
            aria-labelledby={titleId}
            data-testid="task-delete-dialog"
            initial={{ opacity: 0, y: 10, scale: 0.99 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: 8, scale: 0.99 }}
            transition={{ duration: 0.2, ease: [0.22, 1, 0.36, 1] }}
            className="relative flex max-h-[86vh] w-full max-w-[440px] flex-col overflow-hidden rounded-[22px] border border-line/70 bg-surface/95 shadow-float"
          >
            <header className="flex items-start justify-between gap-3 border-b border-line/60 px-5 py-4">
              <div className="flex items-start gap-3">
                <span className="mt-0.5 flex size-8 shrink-0 items-center justify-center rounded-full bg-danger/10 text-danger">
                  <AlertTriangle className="size-4" aria-hidden />
                </span>
                <div>
                  <h2 id={titleId} className="text-[15px] font-semibold text-ink">
                    {t('tasks.delete.title')}
                  </h2>
                  <p className="mt-1 text-[12px] leading-relaxed text-muted">
                    {t('tasks.delete.description')}
                  </p>
                </div>
              </div>
              <button
                type="button"
                onClick={() => {
                  if (!deleting) onClose();
                }}
                aria-label={t('common.dismissDetails')}
                className="rounded-full p-1.5 text-muted transition hover:bg-line/40 hover:text-ink"
              >
                <X className="size-4" aria-hidden />
              </button>
            </header>

            <div className="flex flex-col gap-3 px-5 py-4">
              {/* The identity a user needs to confirm they picked the right row. */}
              <div
                data-testid="task-delete-subject"
                className="rounded-xl border border-line/60 bg-line/[0.03] px-3 py-2.5"
              >
                <p className="truncate text-[12.5px] font-medium text-ink">{tr(task.title)}</p>
                <p className="mt-1 truncate font-mono text-[10.5px] text-muted">{task.id}</p>
              </div>

              {error !== null && (
                <p role="alert" data-testid="task-delete-error" className="text-[11.5px] text-danger">
                  {error}
                </p>
              )}
            </div>

            <footer className="flex items-center justify-end gap-2 border-t border-line/60 px-5 py-3.5">
              <Button
                type="button"
                variant="ghost"
                data-testid="task-delete-cancel"
                disabled={deleting}
                onClick={onClose}
                className={cn(deleting && 'opacity-60')}
              >
                {t('tasks.delete.cancel')}
              </Button>
              <Button
                type="button"
                variant="danger"
                data-testid="task-delete-confirm"
                disabled={deleting}
                onClick={handleConfirm}
                className={cn(deleting && 'opacity-60')}
              >
                {deleting ? t('tasks.delete.cancelling') : t('tasks.delete.confirm')}
              </Button>
            </footer>
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>,
    document.body,
  );
}
