/**
 * P1-5C: conversation state for the chat surface.
 *
 * The whole point of this hook is that a conversation is a *server* object. The
 * list, the messages and the delivery of a run all come from the Host, so a
 * refresh, a second window or a restart shows the same chat. Nothing here keeps
 * a local copy of history that could drift from what the Core holds.
 *
 * # The three rules this hook exists to hold
 *
 * 1. **A stale response never lands in a newer chat.** Every load carries the
 *    conversation id it was issued for, and a response for any other id is
 *    dropped. Switching chats while a load is in flight is therefore safe.
 *
 * 2. **A send cannot be duplicated.** `sending` is a ref, not state: a second
 *    click in the same tick is refused before React has re-rendered.
 *
 * 3. **A failed send keeps the text.** The caller gets the error back and the
 *    composer keeps its value, so a retry does not mean retyping.
 *
 * # What it deliberately does not do
 *
 * It does not create AgentRuns, does not attach them and does not deliver
 * results. Those are ordered operations with their own failure modes, and they
 * live in `use-chat-run.ts` where a caller can see the sequence in one place.
 */

import { useCallback, useEffect, useRef, useState } from 'react';
import { sharedBackend } from '@/core/backend';
import type {
  ArtifactSnapshot,
  ConversationSnapshot,
  MessageSnapshot,
  TaskBackend,
  ConversationDeleteResult,
} from '@/core/backend/types';
import { describeBackendError } from '@/state/task-engine';

/**
 * Outcome of a conversation delete, as the page sees it.
 *
 * The Host's own counts travel back on success so the page can say what was
 * actually removed instead of guessing. On failure the conversation is still
 * there and the error is already published through `error`.
 */
export type DeleteConversationOutcome =
  | { ok: true; result: ConversationDeleteResult }
  | { ok: false };

/** Per-request identity, in the same shape this module already uses elsewhere. */
function nextChatId(prefix: string): string {
  return `${prefix}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}

/** A backend that can serve the conversation surface. */
async function chatBackend(): Promise<TaskBackend | null> {
  const backend = await sharedBackend();
  if (!backend.conversations || !backend.messages || !backend.appendMessage) {
    return null;
  }
  return backend;
}

export interface UseChatResult {
  /** Conversations, most recently touched first. `null` while loading. */
  conversations: ConversationSnapshot[] | null;
  /** The conversation currently open, or `null`. */
  activeId: string | null;
  /** Messages of the active conversation, oldest first. */
  messages: MessageSnapshot[];
  /**
   * Files delivered into the active conversation, oldest first.
   *
   * Read from the Host on every load, so a card is re-derived from persisted
   * rows rather than remembered from the moment of delivery. That is what makes
   * the panel survive a refresh.
   */
  artifacts: ArtifactSnapshot[];
  /** True while a conversation list or message load is in flight. */
  loading: boolean;
  /** A human-readable failure, or `null`. */
  error: string | null;
  /** True when the backend cannot serve conversations at all. */
  unsupported: boolean;
  selectConversation: (conversationId: string) => void;
  createConversation: (title: string) => Promise<string | null>;
  /**
   * Delete a conversation and everything it exclusively owns.
   *
   * On success the row leaves the list and, if it was the open chat, the
   * selection moves to the next one. On failure both stay put and `error` says
   * why.
   */
  deleteConversation: (conversationId: string) => Promise<DeleteConversationOutcome>;
  reloadConversations: () => Promise<void>;
  reloadMessages: (conversationId?: string) => Promise<void>;
  /** Send a user message. Resolves to the stored message, or `null` on failure. */
  sendMessage: (content: string) => Promise<MessageSnapshot | null>;
  /** Make a conversation the most recently used one. */
  markActive: (conversationId: string) => Promise<void>;
}

const LAST_CONVERSATION_KEY = 'aether.chat.last-conversation';

export function useChat(): UseChatResult {
  const [conversations, setConversations] = useState<ConversationSnapshot[] | null>(null);
  const [activeId, setActiveId] = useState<string | null>(null);
  const [messages, setMessages] = useState<MessageSnapshot[]>([]);
  const [artifacts, setArtifacts] = useState<ArtifactSnapshot[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [unsupported, setUnsupported] = useState(false);

  /** The conversation the latest load was issued for. */
  const activeRef = useRef<string | null>(null);
  /** Mirror of `conversations` for callbacks that must not re-subscribe on it. */
  const conversationsRef = useRef<ConversationSnapshot[] | null>(null);
  /** Guards against a second send in the same tick. */
  const sendingRef = useRef(false);
  const backendRef = useRef<TaskBackend | null>(null);

  /**
   * The backend, fetched on demand.
   *
   * The initial effect stores it once, but a first load can fail (the Host may
   * not be up yet, or its origin check may have refused the request). Retrying
   * after that failure must re-acquire the backend rather than keep using the
   * `null` the failed attempt left behind -- otherwise the page would stay dead
   * until a reload even though the Host is healthy again.
   */
  const ensureBackend = useCallback(async (): Promise<TaskBackend | null> => {
    if (backendRef.current !== null) return backendRef.current;
    const backend = await chatBackend();
    if (backend !== null) backendRef.current = backend;
    return backend;
  }, []);

  const loadMessages = useCallback(async (conversationId: string) => {
    const backend = backendRef.current;
    if (!backend?.messages) return;
    try {
      // Both reads are issued together: a bubble without its files, or a file
      // without its bubble, would be a half-drawn conversation.
      const [page, files] = await Promise.all([
        backend.messages(conversationId),
        backend.conversationArtifacts
          ? backend.conversationArtifacts(conversationId)
          : Promise.resolve<ArtifactSnapshot[]>([]),
      ]);
      // Drop a response that belongs to a conversation the user already left.
      if (activeRef.current !== conversationId) return;
      setMessages(page.items);
      setArtifacts(files);
      setError(null);
    } catch (cause) {
      if (activeRef.current !== conversationId) return;
      setError(describeBackendError(cause));
    }
  }, []);

  // Keep the ref in step with the list so `deleteConversation` can read it inside
  // a callback without listing `conversations` as a dependency.
  useEffect(() => {
    conversationsRef.current = conversations;
  }, [conversations]);

  const reloadConversations = useCallback(async () => {
    const backend = backendRef.current;
    if (!backend?.conversations) return;
    try {
      const page = await backend.conversations();
      setConversations(page.items);
      setError(null);
      return;
    } catch (cause) {
      setError(describeBackendError(cause));
      setConversations([]);
    }
  }, []);

  const selectConversation = useCallback(
    (conversationId: string) => {
      if (activeRef.current === conversationId) return;
      activeRef.current = conversationId;
      setActiveId(conversationId);
      setMessages([]);
      setArtifacts([]);
      void loadMessages(conversationId);
    },
    [loadMessages],
  );

  /**
   * Delete a conversation and everything it exclusively owns (P1-8-3 surface).
   *
   * The Core decides the scope inside one transaction -- its messages, its runs,
   * the Tasks only this chat owns, and any delivered files (queued for the cleanup
   * worker). A Task another chat also names is never touched, and a chat holding a
   * Task that is still schedulable is refused; that refusal is reported rather
   * than worked around.
   *
   * On success the row leaves the list, and if it was the open one the selection
   * is cleared to the next remaining chat instead of pointing at something gone.
   */
  const deleteConversation = useCallback(
    async (conversationId: string): Promise<DeleteConversationOutcome> => {
      const backend = backendRef.current;
      if (!backend?.deleteConversation) {
        setError('this backend cannot delete conversations');
        return { ok: false };
      }
      try {
        const result = await backend.deleteConversation(
          conversationId,
          nextChatId('idem'),
          nextChatId('req'),
        );
        const current = conversationsRef.current ?? [];
        const remaining = current.filter(
          (entry) => entry.conversation_id !== conversationId,
        );
        setConversations(remaining);
        if (activeRef.current === conversationId) {
          // The open chat is gone: move to another one, or to the empty state.
          const next = remaining.length > 0 ? remaining[0].conversation_id : null;
          activeRef.current = next;
          setActiveId(next);
          setMessages([]);
          setArtifacts([]);
          if (next !== null) void loadMessages(next);
        }
        setError(null);
        return { ok: true, result };
      } catch (cause) {
        // The conversation and the current selection both stay as they were.
        setError(describeBackendError(cause));
        return { ok: false };
      }
    },
    [loadMessages],
  );

  // Initial load: pick the most recent conversation, or the one this browser
  // used last when it is still present.
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const backend = await chatBackend();
      if (cancelled) return;
      if (backend === null) {
        setUnsupported(true);
        setLoading(false);
        return;
      }
      backendRef.current = backend;
      try {
        const page = await backend.conversations!();
        if (cancelled) return;
        setConversations(page.items);

        const remembered =
          typeof localStorage === 'undefined'
            ? null
            : localStorage.getItem(LAST_CONVERSATION_KEY);
        const preferred =
          page.items.find((item) => item.conversation_id === remembered) ??
          page.items[0] ??
          null;
        if (preferred) {
          activeRef.current = preferred.conversation_id;
          setActiveId(preferred.conversation_id);
          await loadMessages(preferred.conversation_id);
        }
        setError(null);
      } catch (cause) {
        if (!cancelled) setError(describeBackendError(cause));
      } finally {
        if (!cancelled) setLoading(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [loadMessages]);

  const createConversation = useCallback(async (title: string): Promise<string | null> => {
    const backend = await ensureBackend();
    if (!backend?.createConversation) return null;
    try {
      const conversationId = `conv-${Date.now().toString(36)}-${Math.random()
        .toString(36)
        .slice(2, 8)}`;
      const created = await backend.createConversation(conversationId, title);
      setConversations((current) => [created, ...(current ?? [])]);
      activeRef.current = created.conversation_id;
      setActiveId(created.conversation_id);
      setMessages([]);
      setArtifacts([]);
      setError(null);
      return created.conversation_id;
    } catch (cause) {
      setError(describeBackendError(cause));
      return null;
    }
  }, [ensureBackend]);

  const sendMessage = useCallback(
    async (content: string): Promise<MessageSnapshot | null> => {
      const backend = await ensureBackend();
      const conversationId = activeRef.current;
      if (!backend?.appendMessage || conversationId === null) return null;
      const trimmed = content.trim();
      if (trimmed === '') return null;
      // A second click in the same tick must not create a second message.
      if (sendingRef.current) return null;
      sendingRef.current = true;
      try {
        const messageId = `msg-${Date.now().toString(36)}-${Math.random()
          .toString(36)
          .slice(2, 8)}`;
        const stored = await backend.appendMessage(conversationId, messageId, trimmed);
        if (activeRef.current === conversationId) {
          setMessages((current) => [...current, stored]);
        }
        setError(null);
        return stored;
      } catch (cause) {
        setError(describeBackendError(cause));
        return null;
      } finally {
        sendingRef.current = false;
      }
    },
    [ensureBackend],
  );

  const markActive = useCallback(async (conversationId: string) => {
    if (typeof localStorage !== 'undefined') {
      try {
        localStorage.setItem(LAST_CONVERSATION_KEY, conversationId);
      } catch {
        // A blocked storage quota must not break sending.
      }
    }
    await reloadConversations();
  }, [reloadConversations]);

  const reloadMessages = useCallback(
    async (conversationId?: string) => {
      const target = conversationId ?? activeRef.current;
      if (target === null) return;
      await loadMessages(target);
    },
    [loadMessages],
  );

  return {
    conversations,
    activeId,
    messages,
    artifacts,
    loading,
    error,
    unsupported,
    selectConversation,
    createConversation,
    deleteConversation,
    reloadConversations,
    reloadMessages,
    sendMessage,
    markActive,
  };
}
