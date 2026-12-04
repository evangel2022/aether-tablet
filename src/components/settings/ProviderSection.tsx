/**
 * P1-7B: provider configuration for the desktop application.
 *
 * # What this screen is allowed to know
 *
 * The selection -- provider, model, endpoint -- is ordinary text. The API key is
 * not: it is typed into a password field, handed to the desktop shell once, and
 * then only its *presence* comes back. Nothing on this screen can display a stored
 * key, because the shell never sends one; the worst a screenshot can contain is
 * the word "set".
 *
 * # Why the shell is not optional here
 *
 * Outside the desktop app -- under `vite dev`, in the browser, in tests -- there is
 * no `window.__TAURI_INTERNALS__` and therefore no DPAPI. The section says so
 * plainly instead of rendering a form whose Save button would fail on click.
 */

import { useCallback, useEffect, useState } from 'react';
import { AlertCircle, Check, KeyRound, Loader2, ShieldCheck } from 'lucide-react';

import { useI18n } from '@/i18n';
import { cn } from '@/lib/cn';
import {
  clearApiKey,
  getProviderStatus,
  isDesktopShell,
  KNOWN_PROVIDERS,
  providerNeedsKey,
  saveApiKey,
  saveProviderConfig,
  type ProviderStatus,
} from '@/state/desktop-bridge';

/** One feedback line under the form, if there is anything to say. */
type Notice = { tone: 'ok' | 'error'; text: string } | null;

/** Endpoint hints, so a user does not have to look them up. */
const ENDPOINT_HINTS: Record<string, string> = {
  openai: 'https://api.openai.com',
  deepseek: 'https://api.deepseek.com',
  ollama: 'http://127.0.0.1:11434',
};

const MODEL_HINTS: Record<string, string> = {
  openai: 'gpt-4o-mini',
  deepseek: 'deepseek-chat',
  ollama: 'llama3',
};

export function ProviderSection() {
  const { t } = useI18n();
  const desktop = isDesktopShell();

  const [status, setStatus] = useState<ProviderStatus | null>(null);
  const [loading, setLoading] = useState(desktop);
  const [saving, setSaving] = useState(false);
  const [keySaving, setKeySaving] = useState(false);
  const [notice, setNotice] = useState<Notice>(null);

  const [provider, setProvider] = useState('');
  const [model, setModel] = useState('');
  const [endpoint, setEndpoint] = useState('');
  const [keyDraft, setKeyDraft] = useState('');

  const applyStatus = useCallback((next: ProviderStatus) => {
    setStatus(next);
    setProvider(next.provider);
    setModel(next.model);
    setEndpoint(next.endpoint);
  }, []);

  useEffect(() => {
    if (!desktop) return;
    let cancelled = false;
    void (async () => {
      const result = await getProviderStatus();
      if (cancelled) return;
      if (result.ok) applyStatus(result.value);
      setLoading(false);
    })();
    return () => {
      cancelled = true;
    };
  }, [desktop, applyStatus]);

  const handleProviderChange = useCallback((next: string) => {
    setProvider(next);
    // A provider change replaces the endpoint, because a stale one from another
    // provider points at a host that will refuse the key. The user can still edit.
    if (ENDPOINT_HINTS[next]) setEndpoint(ENDPOINT_HINTS[next]);
    if (MODEL_HINTS[next] && model.trim() === '') setModel(MODEL_HINTS[next]);
  }, [model]);

  const saveSelection = useCallback(async () => {
    setSaving(true);
    setNotice(null);
    const result = await saveProviderConfig({ provider, model, endpoint });
    setSaving(false);
    if (result.ok) {
      applyStatus(result.value);
      setNotice({ tone: 'ok', text: t('settings.provider.saved') });
    } else {
      setNotice({ tone: 'error', text: result.error });
    }
  }, [applyStatus, endpoint, model, provider, t]);

  const saveKey = useCallback(async () => {
    if (keyDraft.trim() === '') return;
    setKeySaving(true);
    setNotice(null);
    const result = await saveApiKey(keyDraft);
    setKeySaving(false);
    if (result.ok) {
      applyStatus(result.value);
      // The draft is cleared the moment it is stored: leaving it in a controlled
      // input would keep the plaintext in the renderer's memory for no reason.
      setKeyDraft('');
      setNotice({ tone: 'ok', text: t('settings.provider.keySaved') });
    } else {
      setNotice({ tone: 'error', text: result.error });
    }
  }, [applyStatus, keyDraft, t]);

  const removeKey = useCallback(async () => {
    setKeySaving(true);
    setNotice(null);
    const result = await clearApiKey();
    setKeySaving(false);
    if (result.ok) {
      applyStatus(result.value);
      setNotice({ tone: 'ok', text: t('settings.provider.keyCleared') });
    } else {
      setNotice({ tone: 'error', text: result.error });
    }
  }, [applyStatus, t]);

  if (!desktop) {
    return (
      <div
        data-testid="provider-desktop-only"
        className="rounded-[18px] border border-amber-500/25 bg-amber-500/[0.06] px-4 py-3"
      >
        <p className="text-[11px] font-medium text-amber-800">{t('settings.provider.desktopOnly')}</p>
      </div>
    );
  }

  const requiresKey = providerNeedsKey(provider);
  const hasKey = status?.hasApiKey ?? false;

  return (
    <div className="space-y-3.5" data-testid="provider-section">
      {loading ? (
        <p className="text-[11px] text-muted">{t('settings.provider.loading')}</p>
      ) : (
        <>
          <div className="rounded-[18px] border border-line/[0.08] bg-surface/60 p-4">
            <div className="flex items-center gap-2">
              <ShieldCheck className="size-3.5 text-accent-strong" strokeWidth={2} />
              <h3 className="text-[12px] font-semibold text-ink">
                {t('settings.provider.title')}
              </h3>
            </div>
            <p className="mt-1 text-[10.5px] leading-relaxed text-muted">
              {t('settings.provider.description')}
            </p>

            <div className="mt-3 grid gap-2.5 sm:grid-cols-2">
              <label className="block">
                <span className="text-[10px] font-medium uppercase tracking-[0.06em] text-muted">
                  {t('settings.provider.provider')}
                </span>
                <select
                  data-testid="provider-select"
                  value={provider}
                  onChange={(event) => handleProviderChange(event.target.value)}
                  className="mt-1 w-full rounded-[12px] border border-line/15 bg-surface px-2.5 py-1.5 text-[11.5px] text-ink outline-none focus:border-accent/50"
                >
                  <option value="">{t('settings.provider.choose')}</option>
                  {KNOWN_PROVIDERS.map((id) => (
                    <option key={id} value={id}>
                      {id}
                    </option>
                  ))}
                </select>
              </label>

              <label className="block">
                <span className="text-[10px] font-medium uppercase tracking-[0.06em] text-muted">
                  {t('settings.provider.model')}
                </span>
                <input
                  data-testid="provider-model"
                  type="text"
                  value={model}
                  onChange={(event) => setModel(event.target.value)}
                  placeholder={MODEL_HINTS[provider] ?? ''}
                  className="mt-1 w-full rounded-[12px] border border-line/15 bg-surface px-2.5 py-1.5 text-[11.5px] text-ink outline-none placeholder:text-muted/60 focus:border-accent/50"
                />
              </label>

              <label className="block sm:col-span-2">
                <span className="text-[10px] font-medium uppercase tracking-[0.06em] text-muted">
                  {t('settings.provider.endpoint')}
                </span>
                <input
                  data-testid="provider-endpoint"
                  type="text"
                  value={endpoint}
                  onChange={(event) => setEndpoint(event.target.value)}
                  placeholder={ENDPOINT_HINTS[provider] ?? 'https://'}
                  className="mt-1 w-full rounded-[12px] border border-line/15 bg-surface px-2.5 py-1.5 font-mono text-[11px] text-ink outline-none placeholder:text-muted/60 focus:border-accent/50"
                />
                <span className="mt-1 block text-[9.5px] text-muted">
                  {t('settings.provider.endpointHint')}
                </span>
              </label>
            </div>

            <div className="mt-3 flex items-center gap-2">
              <button
                type="button"
                data-testid="provider-save"
                onClick={() => void saveSelection()}
                disabled={saving}
                className="inline-flex items-center gap-1.5 rounded-full bg-accent px-3 py-1.5 text-[10.5px] font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-40"
              >
                {saving && <Loader2 className="size-3 animate-spin" strokeWidth={2} />}
                {t('settings.provider.save')}
              </button>
              {status?.complete && status.problem === null && (
                <span
                  data-testid="provider-configured"
                  className="inline-flex items-center gap-1 text-[10px] text-positive"
                >
                  <Check className="size-3" strokeWidth={2.4} />
                  {t('settings.provider.configured')}
                </span>
              )}
              {status?.problem != null && (
                <span data-testid="provider-problem" className="text-[10px] text-rose-700">
                  {status.problem}
                </span>
              )}
            </div>
          </div>

          <div className="rounded-[18px] border border-line/[0.08] bg-surface/60 p-4">
            <div className="flex items-center gap-2">
              <KeyRound className="size-3.5 text-accent-strong" strokeWidth={2} />
              <h3 className="text-[12px] font-semibold text-ink">
                {t('settings.provider.keyTitle')}
              </h3>
              {hasKey && (
                <span
                  data-testid="provider-key-set"
                  className="inline-flex items-center gap-1 rounded-full bg-positive/10 px-2 py-0.5 text-[9px] font-medium text-positive"
                >
                  <Check className="size-2.5" strokeWidth={2.6} />
                  {t('settings.provider.keySet')}
                </span>
              )}
            </div>
            <p className="mt-1 text-[10.5px] leading-relaxed text-muted">
              {requiresKey
                ? t('settings.provider.keyDescription')
                : t('settings.provider.keyNotNeeded')}
            </p>

            <div className="mt-3 flex flex-wrap items-center gap-2">
              <input
                data-testid="provider-key"
                type="password"
                autoComplete="off"
                spellCheck={false}
                value={keyDraft}
                onChange={(event) => setKeyDraft(event.target.value)}
                placeholder={t('settings.provider.keyPlaceholder')}
                disabled={!requiresKey}
                className="min-w-[16rem] flex-1 rounded-[12px] border border-line/15 bg-surface px-2.5 py-1.5 font-mono text-[11px] text-ink outline-none placeholder:text-muted/60 focus:border-accent/50 disabled:opacity-40"
              />
              <button
                type="button"
                data-testid="provider-key-save"
                onClick={() => void saveKey()}
                disabled={keySaving || !requiresKey || keyDraft.trim() === ''}
                className="inline-flex items-center gap-1.5 rounded-full border border-line/15 px-3 py-1.5 text-[10.5px] font-medium text-ink transition-colors hover:bg-surface disabled:opacity-40"
              >
                {keySaving && <Loader2 className="size-3 animate-spin" strokeWidth={2} />}
                {t('settings.provider.saveKey')}
              </button>
              {hasKey && (
                <button
                  type="button"
                  data-testid="provider-key-clear"
                  onClick={() => void removeKey()}
                  disabled={keySaving}
                  className="rounded-full border border-line/15 px-3 py-1.5 text-[10.5px] font-medium text-rose-700 transition-colors hover:bg-rose-500/5 disabled:opacity-40"
                >
                  {t('settings.provider.clearKey')}
                </button>
              )}
            </div>

            <p className="mt-2 text-[9.5px] leading-relaxed text-muted">
              {t('settings.provider.keyStorage')}
            </p>
          </div>

          {notice && (
            <div
              data-testid="provider-notice"
              data-tone={notice.tone}
              className={cn(
                'flex items-start gap-2 rounded-[14px] px-3 py-2 text-[10.5px]',
                notice.tone === 'ok'
                  ? 'bg-positive/[0.08] text-positive'
                  : 'bg-rose-500/[0.07] text-rose-700',
              )}
            >
              {notice.tone === 'error' && (
                <AlertCircle className="mt-0.5 size-3 shrink-0" strokeWidth={2} />
              )}
              <span className="leading-relaxed">{notice.text}</span>
            </div>
          )}

          <p className="text-[9.5px] leading-relaxed text-muted">
            {t('settings.provider.restartHint')}
          </p>
        </>
      )}
    </div>
  );
}
