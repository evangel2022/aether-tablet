/**
 * P1-5C: the conversation column.
 *
 * A list of real conversations, most recently touched first. Creating one is a
 * single button rather than a menu: the common case is "start talking", and a
 * dialog in front of it would be a step that buys nothing.
 */

import { MessageSquarePlus, Trash2 } from 'lucide-react';

import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import type { ConversationSnapshot } from '@/core/backend/types';

/** A one-line label for a conversation. Untitled chats get an honest fallback. */
function conversationLabel(
  conversation: ConversationSnapshot,
  untitled: string,
): string {
  const title = conversation.title.trim();
  if (title !== '') return title;
  return untitled;
}

export function ConversationList({
  conversations,
  activeId,
  loading,
  onSelect,
  onCreate,
  onDelete,
}: {
  conversations: ConversationSnapshot[] | null;
  activeId: string | null;
  loading: boolean;
  onSelect: (conversationId: string) => void;
  onCreate: () => void;
  /** Ask to delete one conversation. Omitted by a caller with no delete surface. */
  onDelete?: (conversation: ConversationSnapshot) => void;
}) {
  const { t } = useI18n();

  return (
    <aside
      data-testid="chat-conversations"
      className="flex w-60 shrink-0 flex-col border-r border-line/[0.07]"
    >
      <div className="flex items-center justify-between px-4 py-3">
        <h2 className="text-[11px] font-semibold text-ink">{t('chat.conversations')}</h2>
        <button
          type="button"
          data-testid="chat-new-conversation"
          onClick={onCreate}
          aria-label={t('chat.newConversation')}
          className="inline-flex size-7 items-center justify-center rounded-full border border-line/10 text-ink hover:bg-surface/80"
        >
          <MessageSquarePlus className="size-3.5" strokeWidth={1.8} />
        </button>
      </div>

      <div className="aether-scroll min-h-0 flex-1 overflow-y-auto px-2 pb-3">
        {loading && conversations === null && (
          <p data-testid="chat-conversations-loading" className="px-2 text-[10.5px] text-muted">
            {t('chat.loading')}
          </p>
        )}

        {conversations !== null && conversations.length === 0 && (
          <p data-testid="chat-conversations-empty" className="px-2 text-[10.5px] text-muted">
            {t('chat.noConversations')}
          </p>
        )}

        {conversations?.map((conversation) => {
          const active = conversation.conversation_id === activeId;
          return (
            // The delete control sits beside the row rather than inside it: a
            // button nested in a button is invalid markup, and a destructive
            // action should never share the click target that opens the chat.
            <div key={conversation.conversation_id} className="group/item mb-1 flex items-center gap-1">
              <button
                type="button"
                data-testid="chat-conversation-item"
                data-conversation-id={conversation.conversation_id}
                data-active={active}
                onClick={() => onSelect(conversation.conversation_id)}
                className={cn(
                  'min-w-0 flex-1 truncate rounded-[12px] px-2.5 py-2 text-left text-[11px] transition-colors',
                  active
                    ? 'bg-accent/12 font-medium text-ink'
                    : 'text-muted hover:bg-surface/70 hover:text-ink',
                )}
              >
                {conversationLabel(conversation, t('chat.untitled'))}
              </button>
              {onDelete ? (
                <button
                  type="button"
                  data-testid={`chat-conversation-delete-${conversation.conversation_id}`}
                  aria-label={`${t('chat.delete.action')}: ${conversationLabel(conversation, t('chat.untitled'))}`}
                  title={t('chat.delete.action')}
                  onClick={() => onDelete(conversation)}
                  className="inline-flex size-6 shrink-0 items-center justify-center rounded-full text-muted opacity-0 transition hover:bg-danger/10 hover:text-danger focus-visible:opacity-100 group-hover/item:opacity-100"
                >
                  <Trash2 className="size-3" strokeWidth={1.8} aria-hidden />
                </button>
              ) : null}
            </div>
          );
        })}
      </div>
    </aside>
  );
}
