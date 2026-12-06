import { AnimatePresence, motion } from 'framer-motion';
import { AlertTriangle, X } from 'lucide-react';
import { useEffect, useId, useRef, useState } from 'react';
import { createPortal } from 'react-dom';

import { Button } from '@/components/ui/Button';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import type { ConversationDeleteResult, ConversationSnapshot } from '@/core/backend/types';

interface DeleteConversationDialogProps {
  /** The conversation to delete, or `null` when the dialog is closed. */
  conversation: ConversationSnapshot | null;
  /** Perform the delete. Rejects (or resolves `{ok:false}`) with the reason shown. */
  onConfirm: (conversationId: string) => Promise<ConversationDeleteOutcomeLike>;
  onClose: () => void;
  onDeleted?: (conversationId: string, result: ConversationDeleteResult) => void;
}

/**
 * What the dialog needs back from the delete.
 *
 * Kept structural rather than importing the hook's type so the component can be
 * driven by a test without a provider.
 */
export type ConversationDeleteOutcomeLike =
  | { ok: true; result: ConversationDeleteResult }
  | { ok: false };

/**
 * Confirm and perform a conversation delete (P1-8-3 surface).
 *
 * # Why the dialog spells out the cascade
 *
 * Deleting a chat is not a single row: the Core also removes its messages, the
 * Tasks only that chat owns, and any files it delivered (those go to the cleanup
 * worker). A user confirming a destructive, irreversible action should be told
 * that scope in the dialog rather than discovering it afterwards.
 *
 * # What it does not do
 *
 * It never removes the row itself. The caller drops it only after the Host has
 * committed, so a refused delete leaves the conversation exactly where it was.
 */
export function DeleteConversationDialog({
  conversation,
  onConfirm,
  onClose,
  onDeleted,
}: DeleteConversationDialogProps) {
  const { t } = useI18n();
  const titleId = useId();
  const [deleting, setDeleting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** Synchronous double-submit guard; see `DeleteTaskDialog` for why a ref. */
  const inFlight = useRef(false);

  const open = conversation !== null;

  // A new subject starts clean.
  useEffect(() => {
    setDeleting(false);
    setError(null);
    inFlight.current = false;
  }, [conversation?.conversation_id]);

  if (conversation === null) {
    return null;
  }

  const handleConfirm = () => {
    if (inFlight.current || deleting) return;
    inFlight.current = true;
    setDeleting(true);
    setError(null);
    void onConfirm(conversation.conversation_id).then((outcome) => {
      inFlight.current = false;
      setDeleting(false);
      if (outcome.ok) {
        onDeleted?.(conversation.conversation_id, outcome.result);
        onClose();
        return;
      }
      setError(t('chat.delete.failed'));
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
            data-testid="conversation-delete-dialog"
            initial={{ opacity: 0, y: 10, scale: 0.99 }}
            animate={{ opacity: 1, y: 0, scale: 1 }}
            exit={{ opacity: 0, y: 8, scale: 0.99 }}
            transition={{ duration: 0.2, ease: [0.22, 1, 0.36, 1] }}
            className="relative flex max-h-[86vh] w-full max-w-[460px] flex-col overflow-hidden rounded-[22px] border border-line/70 bg-surface/95 shadow-float"
          >
            <header className="flex items-start justify-between gap-3 border-b border-line/60 px-5 py-4">
              <div className="flex items-start gap-3">
                <span className="mt-0.5 flex size-8 shrink-0 items-center justify-center rounded-full bg-danger/10 text-danger">
                  <AlertTriangle className="size-4" aria-hidden />
                </span>
                <div>
                  <h2 id={titleId} className="text-[15px] font-semibold text-ink">
                    {t('chat.delete.title')}
                  </h2>
                  <p className="mt-1 text-[12px] leading-relaxed text-muted">
                    {t('chat.delete.description')}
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
              <div
                data-testid="conversation-delete-subject"
                className="rounded-xl border border-line/60 bg-line/[0.03] px-3 py-2.5"
              >
                <p className="truncate text-[12.5px] font-medium text-ink">
                  {conversation.title.trim() === '' ? t('chat.untitled') : conversation.title}
                </p>
                <p className="mt-1 truncate font-mono text-[10.5px] text-muted">
                  {conversation.conversation_id}
                </p>
              </div>

              {error !== null && (
                <p
                  role="alert"
                  data-testid="conversation-delete-error"
                  className="text-[11.5px] text-danger"
                >
                  {error}
                </p>
              )}
            </div>

            <footer className="flex items-center justify-end gap-2 border-t border-line/60 px-5 py-3.5">
              <Button
                type="button"
                variant="ghost"
                data-testid="conversation-delete-cancel"
                disabled={deleting}
                onClick={onClose}
                className={cn(deleting && 'opacity-60')}
              >
                {t('chat.delete.cancel')}
              </Button>
              <Button
                type="button"
                variant="danger"
                data-testid="conversation-delete-confirm"
                disabled={deleting}
                onClick={handleConfirm}
                className={cn(deleting && 'opacity-60')}
              >
                {deleting ? t('chat.delete.cancelling') : t('chat.delete.confirm')}
              </Button>
            </footer>
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>,
    document.body,
  );
}
