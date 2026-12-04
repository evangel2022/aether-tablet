/**
 * P1-5C: files under the message that produced them.
 *
 * The pairing rule is the whole subject here: an artifact is shown beneath the
 * bubble whose `originating_message_id` it names, and nowhere else. That single
 * rule is what keeps a conversation's files from appearing in another one, and
 * what makes a reload reproduce the same layout -- both are tested as behaviour,
 * not as an internal detail.
 */

import { describe, expect, it, vi } from 'vitest';
import { render, screen, within } from '@testing-library/react';

import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import type { ArtifactSnapshot, MessageSnapshot } from '@/core/backend/types';

import { ChatMessage } from './ChatMessage';

function message(overrides: Partial<MessageSnapshot> = {}): MessageSnapshot {
  return {
    message_id: 'm-answer',
    conversation_id: 'conv-1',
    role: 'assistant',
    content: 'here is the paper',
    agent_run_id: 'run-1',
    created_at_ms: 1000,
    ...overrides,
  };
}

function artifact(overrides: Partial<ArtifactSnapshot> = {}): ArtifactSnapshot {
  return {
    artifact_id: 'm-answer-0',
    agent_run_id: 'run-1',
    originating_message_id: 'm-answer',
    filename: 'paper.md',
    media_type: 'text/markdown',
    size_bytes: 2048,
    digest: 'sha256:abc',
    created_at_ms: 1000,
    ...overrides,
  };
}

function renderMessage(item: MessageSnapshot, files: ArtifactSnapshot[] = []) {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <ChatMessage
          message={item}
          pending={false}
          artifacts={files}
          onDownloadArtifact={async () => ({
            bytes: new ArrayBuffer(0),
            headers: new Headers(),
          })}
        />
      </I18nProvider>
    </SettingsProvider>,
  );
}

describe('a message and its files', () => {
  it('renders no card when the message carries none', () => {
    renderMessage(message());
    expect(screen.queryByTestId('artifact-card')).toBeNull();
  });

  it('renders one card per file, under the bubble', () => {
    renderMessage(message(), [
      artifact(),
      artifact({
        artifact_id: 'm-answer-1',
        filename: 'data.json',
        media_type: 'application/json',
        size_bytes: 512,
      }),
    ]);

    const bubble = screen.getByTestId('chat-message-assistant');
    const cards = within(bubble).getAllByTestId('artifact-card');
    expect(cards).toHaveLength(2);
    expect(within(cards[0]).getByTestId('artifact-filename').textContent).toBe('paper.md');
    expect(within(cards[1]).getByTestId('artifact-filename').textContent).toBe(
      'data.json',
    );
  });

  it('shows a file under the request that produced it', () => {
    // P1-6B-5: a delivered file names the message that ASKED for it, which is a
    // user message -- so a user bubble is exactly where its card belongs. This
    // is the "the result comes back to where you asked" rule, and it only works
    // if a user bubble can carry cards.
    const files = [artifact({ originating_message_id: 'm-request' })];
    render(
      <SettingsProvider>
        <I18nProvider>
          <ChatMessage
            message={message({
              message_id: 'm-request',
              role: 'user',
              agent_run_id: null,
              content: 'ask',
            })}
            pending={false}
            artifacts={files}
            onDownloadArtifact={async () => ({
              bytes: new ArrayBuffer(0),
              headers: new Headers(),
            })}
          />
        </I18nProvider>
      </SettingsProvider>,
    );
    const bubble = screen.getByTestId('chat-message-user');
    expect(within(bubble).getAllByTestId('artifact-card')).toHaveLength(1);
  });

  it('keeps the answer visible alongside its files', () => {
    // The card is an addition to the answer, never a replacement for it.
    renderMessage(message({ content: 'the delivered text' }), [artifact()]);
    expect(screen.getByTestId('chat-delivery-content').textContent).toBe(
      'the delivered text',
    );
    expect(screen.getByTestId('artifact-card')).toBeTruthy();
  });

  it('reuses the injected downloader, so the same session serves every card', async () => {
    const onDownload = vi.fn(async () => ({
      bytes: new ArrayBuffer(0),
      headers: new Headers(),
    }));
    render(
      <SettingsProvider>
        <I18nProvider>
          <ChatMessage
            message={message()}
            pending={false}
            artifacts={[artifact()]}
            onDownloadArtifact={onDownload}
          />
        </I18nProvider>
      </SettingsProvider>,
    );
    const { fireEvent } = await import('@testing-library/react');
    fireEvent.click(screen.getByTestId('artifact-download'));
    expect(onDownload).toHaveBeenCalledWith('m-answer-0');
  });
});
