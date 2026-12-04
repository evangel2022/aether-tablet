/**
 * P1-7B: the only bridge between the renderer and the desktop shell.
 *
 * # Why this exists beside the HTTP client
 *
 * Everything a chat needs -- messages, runs, artifacts -- travels over loopback
 * HTTP to the Rust Host under its own bearer token and Origin policy. Provider
 * settings are the one exception: the API key would otherwise have to be posted
 * from the page to a socket, and the fewer places a secret is written to, the
 * fewer places it can leak from. So the four settings calls go to Tauri, and this
 * module is the single place that knows how.
 *
 * # What it does in a browser
 *
 * Not every build runs inside the desktop shell. Under `vite dev` -- and in the
 * whole Vitest suite -- `window.__TAURI_INTERNALS__` is absent. Every function
 * here reports `supported: false` in that case rather than throwing, so the
 * settings page can say "this is only available in the desktop app" instead of
 * rendering an error that looks like a defect.
 */

/** Whether this page is running inside the Tauri desktop shell. */
export function isDesktopShell(): boolean {
  if (typeof window === 'undefined') return false;
  const internals = (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  return typeof internals === 'object' && internals !== null;
}

/**
 * A provider as the shell reports it.
 *
 * Note what is absent: there is no field for the key. The shell says whether one
 * is stored (`hasApiKey`) and nothing else -- a UI cannot display a secret it is
 * never given.
 */
export interface ProviderStatus {
  provider: string;
  model: string;
  endpoint: string;
  hasApiKey: boolean;
  requiresApiKey: boolean;
  complete: boolean;
  problem: string | null;
}

export interface ProviderConfigInput {
  provider: string;
  model: string;
  endpoint: string;
}

/** Result of one bridge call. */
export type BridgeResult<T> =
  | { ok: true; value: T }
  | { ok: false; error: string };

/** The provider tokens the shell accepts, mirroring `KNOWN_PROVIDERS`. */
export const KNOWN_PROVIDERS = ['openai', 'deepseek', 'ollama'] as const;
export type KnownProvider = (typeof KNOWN_PROVIDERS)[number];

/** Whether a provider needs an API key. Ollama runs locally and does not. */
export function providerNeedsKey(provider: string): boolean {
  return provider.trim().toLowerCase() !== 'ollama';
}

/**
 * Invoke one command.
 *
 * Imported lazily so a browser bundle never evaluates the Tauri client at module
 * load; the import only happens when a call is actually attempted inside the
 * shell.
 */
async function invoke<T>(command: string, args?: Record<string, unknown>): Promise<BridgeResult<T>> {
  if (!isDesktopShell()) {
    return { ok: false, error: 'desktop-only' };
  }
  try {
    const { invoke: call } = await import('@tauri-apps/api/core');
    const value = await call<T>(command, args);
    return { ok: true, value };
  } catch (cause) {
    // The shell returns `Err(String)` for validation and storage failures, which
    // arrives here as the string itself. Anything else is unexpected and must not
    // be presented as if it were a message the user could act on.
    const error =
      typeof cause === 'string'
        ? cause
        : cause instanceof Error
          ? cause.message
          : 'the desktop shell reported an unknown error';
    return { ok: false, error };
  }
}

/** Read the current provider selection and whether a key is stored. */
export async function getProviderStatus(): Promise<BridgeResult<ProviderStatus>> {
  return invoke<ProviderStatus>('get_provider_status');
}

/** Persist the non-secret selection. */
export async function saveProviderConfig(
  input: ProviderConfigInput,
): Promise<BridgeResult<ProviderStatus>> {
  return invoke<ProviderStatus>('save_provider_config', { input });
}

/**
 * Store an API key.
 *
 * The value crosses to the shell once, is DPAPI-protected there, and is never
 * returned. Nothing in this module logs it or puts it in an error message.
 */
export async function saveApiKey(key: string): Promise<BridgeResult<ProviderStatus>> {
  return invoke<ProviderStatus>('save_api_key', { key });
}

/** Delete the stored key. */
export async function clearApiKey(): Promise<BridgeResult<ProviderStatus>> {
  return invoke<ProviderStatus>('clear_api_key');
}


/**
 * Hand a delivered file to Windows to open with its associated program.
 *
 * The bytes are fetched by the caller through the Host's authenticated download
 * route -- so the Host has already decided the artifact belongs to the
 * conversation being viewed and has already handed back the exact bytes. This
 * function only carries them to the shell, which writes them into a directory it
 * chooses and opens that one path.
 *
 * Nothing here names a storage key or an internal path, and the returned result is
 * a status message rather than a location.
 */
export async function openArtifact(
  filename: string,
  bytes: ArrayBuffer,
): Promise<BridgeResult<void>> {
  if (!isDesktopShell()) {
    return { ok: false, error: 'desktop-only' };
  }
  // Base64 rather than a JSON number array: Tauri's IPC serialises arguments as
  // JSON, and a 2 MB file would become tens of millions of characters if each byte
  // were spelled out.
  const bytesBase64 = toBase64(new Uint8Array(bytes));
  const result = await invoke<string>('open_artifact', { filename, bytesBase64 });
  return result.ok ? { ok: true, value: undefined } : result;
}

/** Encode bytes as standard base64 without relying on Buffer or btoa quirks. */
function toBase64(bytes: Uint8Array): string {
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  let out = '';
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i] ?? 0;
    const b1 = bytes[i + 1] ?? 0;
    const b2 = bytes[i + 2] ?? 0;
    const triple = (b0 << 16) | (b1 << 8) | b2;
    out += alphabet[(triple >> 18) & 63];
    out += alphabet[(triple >> 12) & 63];
    out += i + 1 < bytes.length ? alphabet[(triple >> 6) & 63] : '=';
    out += i + 2 < bytes.length ? alphabet[triple & 63] : '=';
  }
  return out;
}
