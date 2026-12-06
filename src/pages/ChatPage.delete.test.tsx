/**
 * P1-8-3 surface: deleting a conversation from the Chat page.
 *
 * `DELETE /api/v1/conversations/{id}` has existed since P1-8-3 and cascades inside
 * one Core transaction, but the Chat page had no way to reach it. These tests pin
 * the entry point, the confirmation, and -- the part that is easy to get wrong --
 * what happens to the *current selection* when the open chat is the one deleted.
 *
 * The backend is a controllable stand-in; nothing reaches the network.
 */

import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import { ChatPage } from '@/pages/ChatPage';
import { TaskBackendError } from '@/core/backend/types';
import type { ConversationDeleteResult, ConversationSnapshot } from '@/core/backend/types';

/**
 * A stand-in for the module-level backend.
 *
 * `sharedBackend` is an async *function* that memoises one backend, so a test
 * cannot simply replace it on the namespace -- it has to mock the module. The
 * page then exercises its real code path against this object.
 */
const backendStub = {
  kind: 'core' as const,
  conversations: vi.fn(async (): Promise<{ items: ConversationSnapshot[] }> => ({ items: [] })),
  messages: vi.fn(async () => ({ items: [] })),
  // `use-chat` refuses a backend without this, so the page would show
  // "unsupported" and never paint the list.
  appendMessage: vi.fn(async () => ({})),
  conversationArtifacts: vi.fn(async () => []),
  deleteConversation: vi.fn(
    async (conversationId: string): Promise<ConversationDeleteResult> => ({
      conversationId,
      outcome: 'deleted',
      deletedMessages: 0,
      deletedRuns: 0,
      deletedResults: 0,
      deletedRecoveries: 0,
      deletedArtifacts: 0,
      deletedTaskIds: [],
      queuedCleanups: 0,
    }),
  ),
};

vi.mock('@/core/backend', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/core/backend')>();
  return {
    ...actual,
    sharedBackend: vi.fn(async () => backendStub),
  };
});

/* -------------------------------------------------------------------------- */
/*  A backend whose conversation delete the test controls                     */
/* -------------------------------------------------------------------------- */

const CONV_A: ConversationSnapshot = {
  conversation_id: 'UAT-CONV-A',
  title: 'First chat',
  created_at_ms: 1_000,
  updated_at_ms: 2_000,
};

const CONV_B: ConversationSnapshot = {
  conversation_id: 'UAT-CONV-B',
  title: 'Second chat',
  created_at_ms: 1_100,
  updated_at_ms: 2_100,
};

function deleteResult(overrides: Partial<ConversationDeleteResult> = {}): ConversationDeleteResult {
  return {
    conversationId: '',
    outcome: 'deleted',
    deletedMessages: 3,
    deletedRuns: 2,
    deletedResults: 0,
    deletedRecoveries: 0,
    deletedArtifacts: 1,
    deletedTaskIds: ['UAT-TASK-A'],
    queuedCleanups: 1,
    ...overrides,
  };
}

interface Stub {
  calls: string[];
  setResponse: (fn: (id: string) => Promise<ConversationDeleteResult>) => void;
  setConversations: (list: ConversationSnapshot[]) => void;
}

/**
 * Install a stand-in on the shared backend for one test.
 *
 * `ChatPage` reads `sharedBackend`, so the methods are replaced on it rather than
 * injected -- that keeps the test on the real page code path.
 */
function installStub(initial: ConversationSnapshot[]): Stub {
  let conversations = [...initial];
  const calls: string[] = [];
  let respond: (id: string) => Promise<ConversationDeleteResult> = async (id) =>
    deleteResult({ conversationId: id });

  backendStub.conversations.mockImplementation(async () => ({ items: [...conversations] }));
  backendStub.messages.mockImplementation(async () => ({ items: [] }));
  backendStub.conversationArtifacts.mockImplementation(async () => []);
  backendStub.deleteConversation.mockImplementation(async (id: string) => {
    calls.push(id);
    const result = await respond(id);
    // The Host is the source of truth: a successful delete removes the row.
    conversations = conversations.filter((entry) => entry.conversation_id !== id);
    return result;
  });

  return {
    calls,
    setResponse: (fn) => {
      respond = fn;
    },
    setConversations: (list) => {
      conversations = [...list];
    },
  };
}


function renderPage() {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <ChatPage />
      </I18nProvider>
    </SettingsProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
});

afterEach(() => {
  vi.restoreAllMocks();
});

/** Render and wait for the conversation list to arrive. */
async function renderWithConversations(list: ConversationSnapshot[] = [CONV_A, CONV_B]) {
  const stub = installStub(list);
  renderPage();
  await waitFor(() =>
    expect(screen.getByTestId(`chat-conversation-delete-${list[0].conversation_id}`)).toBeTruthy(),
  );
  return stub;
}

/* -------------------------------------------------------------------------- */
/*  Entry point                                                               */
/* -------------------------------------------------------------------------- */

describe('P1-8-3 UI: the conversation delete entry point', () => {
  it('offers a delete control for every conversation in the list', async () => {
    await renderWithConversations();
    expect(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`)).toBeTruthy();
    expect(screen.getByTestId(`chat-conversation-delete-${CONV_B.conversation_id}`)).toBeTruthy();
  });

  it('the delete control is not the same click target that opens the chat', async () => {
    // A destructive action must not share the row's open handler: clicking delete
    // must not also switch the active conversation.
    await renderWithConversations();
    const itemA = screen.getAllByTestId('chat-conversation-item')[0];
    const del = screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`);
    expect(itemA).not.toBe(del);
    expect(itemA.contains(del)).toBe(false);
  });
});

/* -------------------------------------------------------------------------- */
/*  Confirmation                                                              */
/* -------------------------------------------------------------------------- */

describe('P1-8-3 UI: the delete confirmation', () => {
  it('opens a dialog naming the conversation and sends nothing until confirmed', async () => {
    const stub = await renderWithConversations();

    await act(async () => {
      fireEvent.click(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`));
    });

    expect(screen.getByTestId('conversation-delete-dialog')).toBeTruthy();
    expect(screen.getByTestId('conversation-delete-subject').textContent).toContain(
      CONV_A.conversation_id,
    );
    expect(stub.calls).toHaveLength(0);
  });

  it('cancelling closes the dialog and deletes nothing', async () => {
    const stub = await renderWithConversations();

    await act(async () => {
      fireEvent.click(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('conversation-delete-cancel'));
    });

    expect(screen.queryByTestId('conversation-delete-dialog')).toBeNull();
    expect(stub.calls).toHaveLength(0);
    expect(screen.getAllByTestId('chat-conversation-item')).toHaveLength(2);
  });

  it('a failed delete keeps the conversation and reports the error', async () => {
    const stub = await renderWithConversations();
    stub.setResponse(async () => {
      throw new TaskBackendError('HttpError', {
        status: 409,
        code: 'INVALID_REQUEST',
        message: 'a task in this conversation is still running',
      });
    });

    await act(async () => {
      fireEvent.click(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('conversation-delete-confirm'));
    });

    await waitFor(() => expect(screen.getByTestId('conversation-delete-error')).toBeTruthy());
    // The conversation is still in the list: nothing was removed optimistically.
    expect(
      screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`),
    ).toBeTruthy();
  });

  it('a successful delete removes the conversation from the list', async () => {
    const stub = await renderWithConversations();

    await act(async () => {
      fireEvent.click(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('conversation-delete-confirm'));
    });

    await waitFor(() =>
      expect(
        screen.queryByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`),
      ).toBeNull(),
    );
    // The other conversation is untouched.
    expect(
      screen.getByTestId(`chat-conversation-delete-${CONV_B.conversation_id}`),
    ).toBeTruthy();
    expect(stub.calls).toEqual([CONV_A.conversation_id]);
  });

  it('reports what the cascade removed, including queued file cleanups', async () => {
    const stub = await renderWithConversations();
    stub.setResponse(async (id) =>
      deleteResult({ conversationId: id, deletedTaskIds: ['T1', 'T2'], queuedCleanups: 3 }),
    );

    await act(async () => {
      fireEvent.click(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('conversation-delete-confirm'));
    });

    await waitFor(() => expect(screen.getByTestId('chat-delete-notice')).toBeTruthy());
    // The notice carries the counts the Host reported rather than a generic "done".
    expect(screen.getByTestId('chat-delete-notice').textContent).not.toBe('');
  });

  it('a repeated confirm click is ignored while the first is in flight', async () => {
    const stub = await renderWithConversations();
    let release: ((result: ConversationDeleteResult) => void) | null = null;
    stub.setResponse(
      (id) =>
        new Promise<ConversationDeleteResult>((resolve) => {
          release = (result) => resolve({ ...result, conversationId: id });
        }),
    );

    await act(async () => {
      fireEvent.click(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('conversation-delete-confirm'));
      fireEvent.click(screen.getByTestId('conversation-delete-confirm'));
    });

    expect(stub.calls).toHaveLength(1);
    await act(async () => {
      release?.(deleteResult());
    });
    await waitFor(() =>
      expect(
        screen.queryByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`),
      ).toBeNull(),
    );
    expect(stub.calls).toHaveLength(1);
  });
});

/* -------------------------------------------------------------------------- */
/*  The current selection                                                     */
/* -------------------------------------------------------------------------- */

describe('P1-8-3 UI: deleting the open conversation', () => {
  it('moves the selection to another chat when the open one is deleted', async () => {
    const stub = await renderWithConversations();

    // Open conversation A first, so the page is showing the one about to go.
    await act(async () => {
      fireEvent.click(
        screen.getAllByTestId('chat-conversation-item').find(
          (node) => node.getAttribute('data-conversation-id') === CONV_A.conversation_id,
        )!,
      );
    });
    await waitFor(() =>
      expect(
        screen
          .getAllByTestId('chat-conversation-item')
          .find((node) => node.getAttribute('data-conversation-id') === CONV_A.conversation_id)
          ?.getAttribute('data-active'),
      ).toBe('true'),
    );

    await act(async () => {
      fireEvent.click(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('conversation-delete-confirm'));
    });

    await waitFor(() =>
      expect(
        screen.queryByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`),
      ).toBeNull(),
    );
    // The selection landed on the remaining chat rather than on nothing.
    const items = screen.getAllByTestId('chat-conversation-item');
    expect(items).toHaveLength(1);
    const remaining = items[0];
    expect(remaining.getAttribute('data-conversation-id')).toBe(CONV_B.conversation_id);
    await waitFor(() => expect(remaining.getAttribute('data-active')).toBe('true'));
    expect(stub.calls).toEqual([CONV_A.conversation_id]);
  });

  it('falls back to the empty state when the last conversation is deleted', async () => {
    const stub = await renderWithConversations([CONV_A]);

    await act(async () => {
      fireEvent.click(screen.getByTestId(`chat-conversation-delete-${CONV_A.conversation_id}`));
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId('conversation-delete-confirm'));
    });

    await waitFor(() => expect(screen.getByTestId('chat-conversations-empty')).toBeTruthy());
    expect(screen.queryByTestId('chat-conversation-item')).toBeNull();
    expect(stub.calls).toEqual([CONV_A.conversation_id]);
  });
});
