/**
 * P1-5C: the conversation surface.
 *
 * Three columns, the way a chat app should read: conversations on the left, the
 * thread in the middle, the composer at the bottom. Everything on screen comes
 * from the Host -- the list, the messages, the run's status and the delivered
 * files -- so a refresh shows the same chat rather than a reconstructed guess.
 *
 * The visual language is the one the rest of Aether Tablet uses: hairline
 * borders at low opacity, rounded surfaces, small type. This page adds a
 * layout, not a second design system.
 */

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { MessageSquarePlus, Send } from 'lucide-react';

import { PageHeader } from '@/components/ui/PageHeader';
import { sharedBackend } from '@/core/backend';
import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import { useChat } from '@/state/use-chat';
import { useChatRun, type ChatTurnPhase } from '@/state/use-chat-run';
import { PENDING_CHAT_PROMPT_KEY } from '@/components/layout/CommandPalette';
import type {
  ArtifactSnapshot,
  ConversationDeleteResult,
  ConversationSnapshot,
  MessageSnapshot,
} from '@/core/backend/types';

import { ChatMessage } from './chat/ChatMessage';
import { DeleteConversationDialog } from '@/components/chat/DeleteConversationDialog';
import { ConversationList } from './chat/ConversationList';

/** Short label for the turn currently in flight. */
type ChatPhaseKey =
  | 'chat.phase.creating'
  | 'chat.phase.executing'
  | 'chat.phase.delivering'
  | 'chat.phase.failed'
  | 'chat.phase.noResult'
  | 'chat.phase.ready';

function phaseLabelKey(phase: ChatTurnPhase): ChatPhaseKey {
  switch (phase) {
    case 'creating':
      return 'chat.phase.creating';
    case 'executing':
      return 'chat.phase.executing';
    case 'delivering':
      return 'chat.phase.delivering';
    case 'failed':
      return 'chat.phase.failed';
    case 'no-result':
      return 'chat.phase.noResult';
    default:
      return 'chat.phase.ready';
  }
}

export function ChatPage({ embedded = false }: { embedded?: boolean }) {
  const { t } = useI18n();
  const chat = useChat();
  const { runTurn } = useChatRun();

  /**
   * A prompt typed into the ⌘K palette, read once at mount.
   *
   * The palette unmounts on navigation, so the text cannot survive in its state;
   * it is parked in `sessionStorage` instead. The key is removed on read so a
   * later visit does not refill the composer.
   *
   * This runs as the initial `draft` value rather than in an effect, because the
   * per-conversation draft effects below read `draft` on their first pass and
   * would otherwise overwrite the restored text with the empty initial value.
   * It fills the composer and stops -- sending is the person's decision.
   */
  const [draft, setDraft] = useState(() => {
    try {
      const pending = window.sessionStorage.getItem(PENDING_CHAT_PROMPT_KEY);
      if (pending !== null) window.sessionStorage.removeItem(PENDING_CHAT_PROMPT_KEY);
      return pending ?? '';
    } catch {
      return '';
    }
  });
  const [phase, setPhase] = useState<ChatTurnPhase>('idle');
  const [turnError, setTurnError] = useState<string | null>(null);
  /** Ids of messages whose turn is still running, so the bubble can show it. */
  const [pendingIds, setPendingIds] = useState<string[]>([]);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  /** The conversation the delete dialog is open for, or `null`. */
  const [deleteTarget, setDeleteTarget] = useState<ConversationSnapshot | null>(null);
  /** One-shot acknowledgement shown above the thread after a successful delete. */
  const [deleteNotice, setDeleteNotice] = useState<string | null>(null);

  const handleDeleteRequest = useCallback((conversation: ConversationSnapshot) => {
    setDeleteNotice(null);
    setDeleteTarget(conversation);
  }, []);

  const handleDeleted = useCallback(
    (_conversationId: string, result: ConversationDeleteResult) => {
      // The hook has already dropped the row and moved the selection. This only
      // reports what the Core actually removed, including files it handed to the
      // cleanup worker, so the user is not left guessing about the cascade.
      const files = result.deletedArtifacts + result.queuedCleanups;
      setDeleteNotice(
        result.deletedTaskIds.length > 0 || files > 0
          ? t('chat.delete.successWithTasks', {
              tasks: result.deletedTaskIds.length,
              files,
            })
          : t('chat.delete.success'),
      );
    },
    [t],
  );

  // A draft is kept per conversation: switching chats must not carry the text
  // the user was writing about a different one.
  const draftKey = chat.activeId ?? '';
  const drafts = useRef<Record<string, string>>({});
  useEffect(() => {
    drafts.current[draftKey] = draft;
  }, [draftKey, draft]);
  useEffect(() => {
    setDraft(drafts.current[chat.activeId ?? ''] ?? '');
  }, [chat.activeId]);

  const busy = phase === 'creating' || phase === 'executing' || phase === 'delivering';

  /**
   * Files grouped by the message that asked for them.
   *
   * `originating_message_id` names the user request a run answered -- the run
   * recorded it when it was attached -- so a delivered file appears under the
   * bubble where the request was typed, not under the answer. An artifact with
   * no originating message has no bubble to sit under and is kept out of the map
   * rather than attached to a guess.
   */
  const artifactsByMessage = useMemo(() => {
    const grouped: Record<string, ArtifactSnapshot[]> = {};
    for (const artifact of chat.artifacts) {
      const messageId = artifact.originating_message_id;
      if (messageId === null || messageId === '') continue;
      (grouped[messageId] ??= []).push(artifact);
    }
    return grouped;
  }, [chat.artifacts]);

  const handleSend = useCallback(async () => {
    const text = draft.trim();
    if (text === '' || busy || chat.activeId === null) return;

    const conversationId = chat.activeId;
    setTurnError(null);
    setPhase('creating');

    // 1. The user message is persisted first: the run is bound to it, and a
    //    message that was never stored cannot be the thing a run answers.
    const stored = await chat.sendMessage(text);
    if (stored === null) {
      setPhase('idle');
      return;
    }
    setDraft('');
    drafts.current[conversationId] = '';
    setPendingIds((current) => [...current, stored.message_id]);

    // 2. The run.
    setPhase('executing');
    const outcome = await runTurn({
      conversationId,
      originatingMessageId: stored.message_id,
      title: text.length > 60 ? `${text.slice(0, 60)}…` : text,
      description: text,
    });
    setPhase(outcome.phase);
    if (outcome.error !== null) setTurnError(outcome.error);
    setPendingIds((current) => current.filter((id) => id !== stored.message_id));

    // 3. Re-read the thread: the answer was written by the runtime, not by this
    //    component, so the only trustworthy source is the Host.
    await chat.reloadMessages(conversationId);
    await chat.markActive(conversationId);
    setPhase((current) => (current === 'delivered' ? 'idle' : current));
    inputRef.current?.focus();
  }, [busy, chat, draft, runTurn]);

  const handleKeyDown = useCallback(
    (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
      // Enter sends, Shift+Enter breaks the line: the convention every chat
      // composer uses, and the one that costs the least to learn.
      if (event.key === 'Enter' && !event.shiftKey) {
        event.preventDefault();
        void handleSend();
      }
    },
    [handleSend],
  );

  const handleNewConversation = useCallback(async () => {
    const id = await chat.createConversation('');
    if (id !== null) inputRef.current?.focus();
  }, [chat]);

  /**
   * Fetch one artifact's bytes through the shared backend.
   *
   * The same authenticated session the rest of the page uses: a fresh backend
   * would bootstrap again, and the Host rate-limits that. The card verifies the
   * digest; this only transports.
   */
  const handleDownloadArtifact = useCallback(
    async (artifactId: string) => {
      const backend = await sharedBackend();
      if (!backend.downloadArtifact) {
        throw new Error('this Host cannot serve artifact downloads');
      }
      return backend.downloadArtifact(artifactId);
    },
    [],
  );

  if (chat.unsupported) {
    return (
      <div className="aether-scroll h-full overflow-y-auto">
        <div className={cn('page-pad', embedded ? 'pb-5 pt-4' : 'pb-8 pt-6')}>
          <PageHeader
            eyebrow={t('chat.eyebrow')}
            title={t('chat.title')}
            description={t('chat.description')}
          />
          <p
            data-testid="chat-unsupported"
            className="mt-4 rounded-[18px] border border-amber-500/25 bg-amber-500/[0.07] p-4 text-[11px] text-amber-800"
          >
            {t('chat.unsupported')}
          </p>
        </div>
      </div>
    );
  }

  return (
    <div className="flex h-full min-h-0">
      <DeleteConversationDialog
        conversation={deleteTarget}
        onConfirm={chat.deleteConversation}
        onClose={() => setDeleteTarget(null)}
        onDeleted={handleDeleted}
      />
      <ConversationList
        conversations={chat.conversations}
        activeId={chat.activeId}
        loading={chat.loading}
        onSelect={chat.selectConversation}
        onCreate={handleNewConversation}
        onDelete={handleDeleteRequest}
      />

      <section className="flex min-w-0 flex-1 flex-col">
        {!embedded && (
          <div className="page-pad pt-6">
            <PageHeader
              eyebrow={t('chat.eyebrow')}
              title={t('chat.title')}
              description={t('chat.description')}
            />
          </div>
        )}

        {deleteNotice !== null ? (
          <p
            data-testid="chat-delete-notice"
            className="mx-6 mt-3 rounded-[12px] border border-accent/25 bg-accent/[0.05] px-3 py-2 text-[11px] leading-relaxed text-accent-strong"
          >
            {deleteNotice}
          </p>
        ) : null}

        <div
          data-testid="chat-thread"
          className="aether-scroll min-h-0 flex-1 space-y-3 overflow-y-auto px-6 py-4"
        >
          {chat.loading && (
            <p data-testid="chat-loading" className="text-[11px] text-muted">
              {t('chat.loading')}
            </p>
          )}

          {!chat.loading && chat.error !== null && (
            <div
              data-testid="chat-error"
              className="rounded-[16px] border border-rose-500/25 bg-rose-500/[0.06] p-3"
            >
              <p className="text-[11px] text-rose-700">{chat.error}</p>
              <button
                type="button"
                data-testid="chat-retry"
                onClick={() => {
                  void chat.reloadConversations();
                  void chat.reloadMessages();
                }}
                className="mt-2 rounded-full border border-line/10 px-2.5 py-1 text-[10px] font-medium text-ink hover:bg-surface/80"
              >
                {t('chat.retry')}
              </button>
            </div>
          )}

          {!chat.loading && chat.activeId === null && (
            <p data-testid="chat-empty" className="text-[11px] text-muted">
              {t('chat.empty')}
            </p>
          )}

          {!chat.loading &&
            chat.activeId !== null &&
            chat.messages.length === 0 &&
            chat.error === null && (
              <p data-testid="chat-no-messages" className="text-[11px] text-muted">
                {t('chat.noMessages')}
              </p>
            )}

          {chat.messages.map((message: MessageSnapshot) => (
            <ChatMessage
              key={message.message_id}
              message={message}
              pending={pendingIds.includes(message.message_id)}
              artifacts={artifactsByMessage[message.message_id] ?? []}
              onDownloadArtifact={handleDownloadArtifact}
            />
          ))}

          {busy && (
            <p data-testid="chat-phase" className="text-[10.5px] text-muted">
              {t(phaseLabelKey(phase))}
            </p>
          )}

          {turnError !== null && (
            <p data-testid="chat-turn-error" className="text-[10.5px] text-rose-700">
              {t('chat.turnFailed')}: {turnError}
            </p>
          )}
        </div>

        <div className="border-t border-line/[0.07] px-6 py-3">
          <div className="flex items-end gap-2">
            <textarea
              ref={inputRef}
              data-testid="chat-input"
              value={draft}
              onChange={(event) => setDraft(event.target.value)}
              onKeyDown={handleKeyDown}
              rows={2}
              disabled={chat.activeId === null}
              placeholder={t('chat.placeholder')}
              className="aether-scroll max-h-40 min-h-[44px] flex-1 resize-none rounded-[16px] border border-line/10 bg-surface/60 px-3 py-2 text-[12px] text-ink outline-none placeholder:text-muted focus:border-accent/40 disabled:opacity-50"
            />
            <button
              type="button"
              data-testid="chat-send"
              onClick={() => void handleSend()}
              disabled={busy || draft.trim() === '' || chat.activeId === null}
              aria-label={t('chat.send')}
              className="inline-flex size-11 shrink-0 items-center justify-center rounded-full bg-accent text-white transition-opacity hover:opacity-90 disabled:opacity-35"
            >
              <Send className="size-4" strokeWidth={2} />
            </button>
          </div>
          {chat.activeId === null && (
            <button
              type="button"
              data-testid="chat-start"
              onClick={() => void handleNewConversation()}
              className="mt-2 inline-flex items-center gap-1.5 rounded-full border border-line/10 px-3 py-1.5 text-[10px] font-medium text-ink hover:bg-surface/80"
            >
              <MessageSquarePlus className="size-3" strokeWidth={1.8} />
              {t('chat.newConversation')}
            </button>
          )}
        </div>
      </section>
    </div>
  );
}
