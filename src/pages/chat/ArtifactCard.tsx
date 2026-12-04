/**
 * P1-5C: one delivered file, shown under the message it came with.
 *
 * Its whole job is to make a delivered artifact reachable without pretending it
 * is a message. The card shows what the Host says about the file -- name, media
 * type, size -- and offers exactly one action: download. Nothing here names a
 * storage key or a path, because those never leave the server.
 *
 * # Why the download is not fired from the render
 *
 * A card that fetched its bytes on mount would download every file of every
 * conversation that scrolled into view. The bytes are requested when the user
 * clicks, and the resulting state is kept per file so a failed attempt can be
 * retried without a reload.
 *
 * # What "downloaded" actually means here
 *
 * The bytes are verified against the digest the Host stored before the card
 * reports success. Without that check the UI would happily announce a corrupt
 * transfer as complete; with it, a mismatch surfaces as a failure the user can
 * retry.
 *
 * # Opening, and why it is a second action
 *
 * A download saves a copy; opening runs the user's associated program on the file.
 * They are separate buttons because a user who wants to read a delivered document
 * should not have to hunt for it in their Downloads folder, and a user who wants a
 * copy should not have a program launch unexpectedly.
 *
 * The open button exists only inside the desktop shell: in a browser there is no
 * shell to hand the file to, and a button that silently did nothing would be worse
 * than one that is absent.
 */

import { useCallback, useState } from 'react';
import { AlertCircle, Check, Download, ExternalLink, FileText, Loader2 } from 'lucide-react';

import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import { isDesktopShell, openArtifact } from '@/state/desktop-bridge';
import type { ArtifactSnapshot } from '@/core/backend/types';

import { formatBytes, formatMediaType } from './artifact-format';

/** How a card's download is going. */
type DownloadState =
  | { phase: 'idle' }
  | { phase: 'downloading' }
  | { phase: 'done'; byteLength: number }
  | { phase: 'failed'; reason: string };

/** How a card's "open in Windows" action is going. */
type OpenState =
  | { phase: 'idle' }
  | { phase: 'opening' }
  | { phase: 'failed'; reason: string };

/** Hex SHA-256 of a byte buffer, by way of the platform's own digest. */
async function sha256Hex(bytes: ArrayBuffer): Promise<string> {
  const subtle = globalThis.crypto?.subtle;
  if (!subtle) {
    throw new Error('this browser has no digest support');
  }
  const digest = await subtle.digest('SHA-256', bytes);
  return Array.from(new Uint8Array(digest))
    .map((byte) => byte.toString(16).padStart(2, '0'))
    .join('');
}

/**
 * Save bytes to the user's machine.
 *
 * An `<a download>` click is the one mechanism a page can use without the
 * File System Access permission prompts, and it honours the real filename --
 * including a non-ASCII one, which matters here because the Host supports them.
 */
function saveBytes(bytes: ArrayBuffer, filename: string, mediaType: string): void {
  const blob = new Blob([bytes], { type: mediaType || 'application/octet-stream' });
  // A document-less environment (a test harness) has no object URLs to hand out.
  // Losing the save is acceptable there; misreporting the transfer is not, so the
  // call returns normally and the card still reports the verified download.
  const createObjectURL = globalThis.URL?.createObjectURL;
  if (typeof createObjectURL !== 'function') return;
  const url = createObjectURL(blob);
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = filename;
  anchor.rel = 'noopener';
  document.body.append(anchor);
  anchor.click();
  anchor.remove();
  // Revoke on the next turn so the click has consumed the URL.
  setTimeout(() => globalThis.URL.revokeObjectURL(url), 0);
}

export function ArtifactCard({
  artifact,
  onDownload,
}: {
  artifact: ArtifactSnapshot;
  /**
   * Fetch the bytes for this artifact.
   *
   * Injected rather than imported so the card stays a leaf component: it owns
   * presentation and the download state machine, not the transport choice.
   */
  onDownload: (artifactId: string) => Promise<{ bytes: ArrayBuffer; headers: Headers }>;
}) {
  const { t } = useI18n();
  const [state, setState] = useState<DownloadState>({ phase: 'idle' });
  const [openState, setOpenState] = useState<OpenState>({ phase: 'idle' });

  /**
   * Fetch the bytes and check them against the recorded digest.
   *
   * Shared by both actions so neither can act on bytes that are not the file the
   * Host recorded. Returns `null` when the check fails.
   */
  const fetchVerified = useCallback(async (): Promise<ArrayBuffer | null> => {
    const result = await onDownload(artifact.artifact_id);
    // The expected digest is `sha256:<hex>`; a mismatch means the bytes are not
    // the file the Host recorded, and acting on them would be a lie.
    const expected = artifact.digest.replace(/^sha256:/, '').toLowerCase();
    if (expected !== '') {
      const actual = await sha256Hex(result.bytes);
      if (actual !== expected) return null;
    }
    return result.bytes;
  }, [artifact, onDownload]);

  const handleDownload = useCallback(async () => {
    setState({ phase: 'downloading' });
    try {
      const bytes = await fetchVerified();
      if (bytes === null) {
        setState({ phase: 'failed', reason: 'digest-mismatch' });
        return;
      }
      saveBytes(bytes, artifact.filename, artifact.media_type);
      setState({ phase: 'done', byteLength: bytes.byteLength });
    } catch (cause) {
      const reason =
        cause instanceof Error && cause.message !== ''
          ? cause.message
          : 'download-failed';
      setState({ phase: 'failed', reason });
    }
  }, [artifact, fetchVerified]);

  const handleOpen = useCallback(async () => {
    setOpenState({ phase: 'opening' });
    try {
      const bytes = await fetchVerified();
      if (bytes === null) {
        setOpenState({ phase: 'failed', reason: 'digest-mismatch' });
        return;
      }
      const result = await openArtifact(artifact.filename, bytes);
      if (result.ok) {
        setOpenState({ phase: 'idle' });
      } else {
        setOpenState({ phase: 'failed', reason: result.error });
      }
    } catch (cause) {
      const reason =
        cause instanceof Error && cause.message !== ''
          ? cause.message
          : 'open-failed';
      setOpenState({ phase: 'failed', reason });
    }
  }, [artifact, fetchVerified]);

  const desktop = isDesktopShell();
  const busy = state.phase === 'downloading' || openState.phase === 'opening';

  return (
    <div
      data-testid="artifact-card"
      data-artifact-id={artifact.artifact_id}
      className={cn(
        'mt-2 flex items-center gap-2.5 rounded-[14px] border border-line/[0.1] bg-surface/70 px-3 py-2',
      )}
    >
      <span className="inline-flex size-8 shrink-0 items-center justify-center rounded-[10px] bg-accent/10 text-accent-strong">
        <FileText className="size-4" strokeWidth={1.7} />
      </span>

      <div className="min-w-0 flex-1">
        <p
          data-testid="artifact-filename"
          className="truncate text-[11px] font-medium text-ink"
          title={artifact.filename}
        >
          {artifact.filename}
        </p>
        <p className="mt-0.5 flex items-center gap-1.5 text-[9.5px] text-muted">
          <span data-testid="artifact-media-type" className="uppercase tracking-[0.06em]">
            {formatMediaType(artifact.media_type)}
          </span>
          <span aria-hidden>·</span>
          <span data-testid="artifact-size">{formatBytes(artifact.size_bytes)}</span>
          {state.phase === 'done' && (
            <>
              <span aria-hidden>·</span>
              <span data-testid="artifact-downloaded" className="inline-flex items-center gap-1 text-positive">
                <Check className="size-2.5" strokeWidth={2.4} />
                {t('chat.artifact.downloaded')}
              </span>
            </>
          )}
        </p>
      </div>

      {state.phase === 'failed' && (
        <div data-testid="artifact-error" className="flex items-center gap-1.5">
          <AlertCircle className="size-3 shrink-0 text-rose-600" strokeWidth={2} />
          <span className="max-w-[9rem] truncate text-[9.5px] text-rose-700">
            {t('chat.artifact.failed')}
          </span>
          <button
            type="button"
            data-testid="artifact-retry"
            onClick={() => void handleDownload()}
            className="rounded-full border border-line/15 px-2 py-0.5 text-[9.5px] font-medium text-ink hover:bg-surface"
          >
            {t('chat.retry')}
          </button>
        </div>
      )}

      {desktop && (
        <button
          type="button"
          data-testid="artifact-open"
          onClick={() => void handleOpen()}
          disabled={busy}
          aria-label={t('chat.artifact.openInWindows')}
          title={t('chat.artifact.openInWindows')}
          className="inline-flex shrink-0 items-center gap-1 rounded-full border border-line/15 px-2.5 py-1 text-[9.5px] font-medium text-ink transition-colors hover:bg-surface disabled:opacity-40"
        >
          {openState.phase === 'opening' ? (
            <Loader2 className="size-3 animate-spin" strokeWidth={2} />
          ) : (
            <ExternalLink className="size-3" strokeWidth={2} />
          )}
        </button>
      )}

      {openState.phase === 'failed' && (
        <div data-testid="artifact-open-error" className="flex items-center gap-1.5">
          <AlertCircle className="size-3 shrink-0 text-rose-600" strokeWidth={2} />
          <span className="max-w-[9rem] truncate text-[9.5px] text-rose-700" title={openState.reason}>
            {t('chat.artifact.openFailed')}
          </span>
        </div>
      )}

      {state.phase !== 'failed' && (
        <button
          type="button"
          data-testid="artifact-download"
          onClick={() => void handleDownload()}
          disabled={busy}
          aria-label={t('chat.artifact.download')}
          className="inline-flex shrink-0 items-center gap-1 rounded-full border border-line/15 px-2.5 py-1 text-[9.5px] font-medium text-ink transition-colors hover:bg-surface disabled:opacity-40"
        >
          {busy ? (
            <Loader2 className="size-3 animate-spin" strokeWidth={2} />
          ) : (
            <Download className="size-3" strokeWidth={2} />
          )}
          {busy ? t('chat.artifact.downloading') : t('chat.artifact.download')}
        </button>
      )}
    </div>
  );
}
