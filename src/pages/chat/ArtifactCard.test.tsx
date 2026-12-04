/**
 * P1-5C: the artifact card.
 *
 * These tests are about the card's own contract -- what it shows, what a
 * download does, and what it refuses to claim. The transport is injected, so
 * every case drives the card with a real promise result rather than a spy that
 * pretends to be one.
 */

import { describe, expect, it, vi } from 'vitest';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

import { I18nProvider } from '@/i18n/I18nProvider';
import { SettingsProvider } from '@/state/settings';
import type { ArtifactSnapshot } from '@/core/backend/types';

import { formatBytes, formatMediaType } from './artifact-format';
import { ArtifactCard } from './ArtifactCard';

function artifact(overrides: Partial<ArtifactSnapshot> = {}): ArtifactSnapshot {
  return {
    artifact_id: 'm-answer-0',
    agent_run_id: 'run-1',
    originating_message_id: 'm-answer',
    filename: 'paper.md',
    media_type: 'text/markdown; charset=utf-8',
    size_bytes: 2048,
    // sha256 of the empty string is not used here: the tests that care about the
    // digest supply their own and override this.
    digest: '',
    created_at_ms: 1000,
    ...overrides,
  };
}

function renderCard(
  item: ArtifactSnapshot,
  onDownload: (artifactId: string) => Promise<{ bytes: ArrayBuffer; headers: Headers }>,
) {
  return render(
    <SettingsProvider>
      <I18nProvider>
        <ArtifactCard artifact={item} onDownload={onDownload} />
      </I18nProvider>
    </SettingsProvider>,
  );
}

/** A digest the card will accept, computed the same way it computes it. */
async function digestOf(text: string): Promise<string> {
  const bytes = new TextEncoder().encode(text);
  const hash = await crypto.subtle.digest('SHA-256', bytes);
  return Array.from(new Uint8Array(hash))
    .map((byte) => byte.toString(16).padStart(2, '0'))
    .join('');
}

describe('artifact card', () => {
  it('renders the file name, type and size', () => {
    renderCard(artifact(), async () => ({
      bytes: new ArrayBuffer(0),
      headers: new Headers(),
    }));

    expect(screen.getByTestId('artifact-card')).toBeTruthy();
    expect(screen.getByTestId('artifact-filename').textContent).toBe('paper.md');
    // The charset parameter is dropped: it describes the encoding, not the file.
    expect(screen.getByTestId('artifact-media-type').textContent).toBe('MARKDOWN');
    expect(screen.getByTestId('artifact-size').textContent).toBe('2.0 KB');
    // The storage key is a server-side fact and must never reach the DOM.
    expect(screen.getByTestId('artifact-card').outerHTML).not.toContain('storage_key');
  });

  it('shows a Chinese filename unchanged', () => {
    renderCard(
      artifact({ filename: '研究论文.md', media_type: 'text/markdown' }),
      async () => ({ bytes: new ArrayBuffer(0), headers: new Headers() }),
    );
    expect(screen.getByTestId('artifact-filename').textContent).toBe('研究论文.md');
  });

  it('downloads and reports success only after the digest matches', async () => {
    const payload = 'hello artifact';
    const expected = await digestOf(payload);
    const bytes = new TextEncoder().encode(payload).buffer;
    const onDownload = vi.fn(async () => ({
      bytes,
      headers: new Headers(),
    }));

    renderCard(artifact({ digest: `sha256:${expected}` }), onDownload);
    await userEvent.click(screen.getByTestId('artifact-download'));

    await waitFor(() => {
      expect(screen.getByTestId('artifact-downloaded')).toBeTruthy();
    });
    expect(onDownload).toHaveBeenCalledWith('m-answer-0');
  });

  it('reports a failure and offers a retry when the transfer throws', async () => {
    const onDownload = vi
      .fn<(artifactId: string) => Promise<{ bytes: ArrayBuffer; headers: Headers }>>()
      .mockRejectedValueOnce(new Error('network down'))
      .mockResolvedValueOnce({ bytes: new ArrayBuffer(0), headers: new Headers() });

    renderCard(artifact(), onDownload);
    await userEvent.click(screen.getByTestId('artifact-download'));

    await waitFor(() => {
      expect(screen.getByTestId('artifact-error')).toBeTruthy();
    });
    // A failed attempt must not look like a success.
    expect(screen.queryByTestId('artifact-downloaded')).toBeNull();

    await userEvent.click(screen.getByTestId('artifact-retry'));
    await waitFor(() => {
      expect(onDownload).toHaveBeenCalledTimes(2);
    });
  });

  it('refuses to call a wrong payload a successful download', async () => {
    // The digest names one content; the transport hands back another. Saying
    // "downloaded" here would be a false claim, so the card must fail instead.
    const expected = await digestOf('the real file');
    const onDownload = vi.fn(async () => ({
      bytes: new TextEncoder().encode('a different file').buffer,
      headers: new Headers(),
    }));

    renderCard(artifact({ digest: `sha256:${expected}` }), onDownload);
    await userEvent.click(screen.getByTestId('artifact-download'));

    await waitFor(() => {
      expect(screen.getByTestId('artifact-error')).toBeTruthy();
    });
    expect(screen.queryByTestId('artifact-downloaded')).toBeNull();
  });

  it('disables the button while a download is in flight', async () => {
    const holder: { release: (() => void) | null } = { release: null };
    const release = () => holder.release?.();
    const onDownload = vi.fn(
      () =>
        new Promise<{ bytes: ArrayBuffer; headers: Headers }>((resolve) => {
          holder.release = () =>
            resolve({ bytes: new ArrayBuffer(0), headers: new Headers() });
        }),
    );

    renderCard(artifact(), onDownload);
    await userEvent.click(screen.getByTestId('artifact-download'));

    await waitFor(() => {
      expect(
        (screen.getByTestId('artifact-download') as HTMLButtonElement).disabled,
      ).toBe(true);
    });
    release();
    await waitFor(() => {
      expect(
        (screen.getByTestId('artifact-download') as HTMLButtonElement).disabled,
      ).toBe(false);
    });
  });
});

describe('artifact formatting', () => {
  it('formats sizes in binary units', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(1024)).toBe('1.0 KB');
    expect(formatBytes(2048)).toBe('2.0 KB');
    expect(formatBytes(1024 * 1024)).toBe('1.0 MB');
    expect(formatBytes(12 * 1024 * 1024)).toBe('12 MB');
  });

  it('reduces a media type to a short label', () => {
    expect(formatMediaType('text/markdown; charset=utf-8')).toBe('MARKDOWN');
    expect(formatMediaType('application/json')).toBe('JSON');
    expect(formatMediaType('application/octet-stream')).toBe('BINARY');
    expect(formatMediaType('text/plain')).toBe('TEXT');
    expect(formatMediaType('')).toBe('FILE');
  });
});
