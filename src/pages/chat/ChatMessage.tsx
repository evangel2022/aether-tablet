/**
 * P1-5C: one message bubble.
 *
 * A user message is right-aligned and plain. An assistant message is a delivery
 * from a run: its text is rendered according to what the Core stored, and the
 * files it carried are shown as cards underneath it. The rule the whole surface
 * rests on applies here -- nothing is shown that the Core did not commit.
 */

import { useMemo } from 'react';

import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import type { ArtifactSnapshot, MessageSnapshot } from '@/core/backend/types';

import { ArtifactCard } from './ArtifactCard';

/**
 * Render a delivery according to its content.
 *
 * The Core stores a `content_kind` on the result, but a *message* carries only
 * text. Markdown headings and list markers are therefore kept as preformatted
 * text rather than parsed: this page has no markdown renderer, and inventing one
 * would risk reinterpreting content the Core committed verbatim. What it does do
 * is preserve whitespace and let long answers scroll, so a paper reads as a paper.
 */
function DeliveryBody({ content }: { content: string }) {
  return (
    <div
      data-testid="chat-delivery-content"
      className="aether-scroll mt-1 max-h-96 overflow-y-auto whitespace-pre-wrap break-words text-[11.5px] leading-[1.7] text-ink"
    >
      {content}
    </div>
  );
}

export function ChatMessage({
  message,
  pending,
  artifacts = [],
  onDownloadArtifact,
}: {
  message: MessageSnapshot;
  pending: boolean;
  /**
   * Files delivered with this message, in creation order.
   *
   * They are matched by `originating_message_id`, which is a persisted fact: a
   * reload re-reads it from the Host rather than replaying the moment of
   * delivery, so the cards come back after a refresh.
   */
  artifacts?: ArtifactSnapshot[];
  onDownloadArtifact?: (
    artifactId: string,
  ) => Promise<{ bytes: ArrayBuffer; headers: Headers }>;
}) {
  const { t } = useI18n();
  const isUser = message.role === 'user';

  const time = useMemo(() => {
    if (!message.created_at_ms) return '';
    const date = new Date(message.created_at_ms);
    const pad = (value: number) => String(value).padStart(2, '0');
    return `${pad(date.getHours())}:${pad(date.getMinutes())}`;
  }, [message.created_at_ms]);

  return (
    <article
      data-testid={isUser ? 'chat-message-user' : 'chat-message-assistant'}
      data-message-id={message.message_id}
      data-role={message.role}
      className={cn('flex', isUser ? 'justify-end' : 'justify-start')}
    >
      <div
        className={cn(
          'max-w-[76%] rounded-[16px] border px-3 py-2',
          isUser
            ? 'border-accent/25 bg-accent/[0.08]'
            : 'border-line/[0.08] bg-surface/60',
        )}
      >
        <div className="flex items-baseline gap-2">
          <span className="text-[9px] font-semibold uppercase tracking-[0.08em] text-muted">
            {isUser ? t('chat.roleUser') : t('chat.roleAgent')}
          </span>
          {time !== '' && <span className="text-[9px] text-muted">{time}</span>}
          {pending && (
            <span data-testid="chat-message-pending" className="text-[9px] text-amber-700">
              {t('chat.running')}
            </span>
          )}
        </div>

        {isUser ? (
          <p className="mt-1 whitespace-pre-wrap break-words text-[11.5px] leading-[1.7] text-ink">
            {message.content}
          </p>
        ) : (
          <DeliveryBody content={message.content} />
        )}

        {!isUser && (
          <button
            type="button"
            data-testid="chat-delivery-copy"
            onClick={() => {
              void navigator.clipboard?.writeText(message.content);
            }}
            className="mt-2 rounded-full border border-line/10 px-2 py-0.5 text-[9.5px] font-medium text-ink hover:bg-surface/80"
          >
            {t('chat.copy')}
          </button>
        )}

        {/*
          P1-6B-5: a file is attached to the request that produced it, which is a
          user message -- so a user bubble can carry cards. Rendering them here
          rather than under the answer is what "the result comes back to the place
          you asked from" means in the UI.
        */}
        {artifacts.map((artifact) => (
          <ArtifactCard
            key={artifact.artifact_id}
            artifact={artifact}
            onDownload={
              onDownloadArtifact ??
              (() => Promise.reject(new Error('download is not available')))
            }
          />
        ))}
      </div>
    </article>
  );
}
