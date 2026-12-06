import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react';
import type { AetherSettings } from '@/types';

const STORAGE_KEY = 'aether-os-demo-settings-v1';

/* -------------------------------------------------------------------------- */
/*  P1-2E-B2-8.1: local operator self-description                             */
/* -------------------------------------------------------------------------- */

/**
 * Storage key for the operator display name.
 *
 * Deliberately NOT part of `AetherSettings`: that object is persisted and
 * validated as a whole, and bolting an audit label onto it would make the
 * label look like any other cosmetic preference. It also keeps this value out
 * of `resetSettings()`, which is about appearance, not attribution.
 */
const OPERATOR_NAME_KEY = 'aether-os-operator-name-v1';

/** Longest display name the UI accepts, in Unicode scalar values. */
export const MAX_OPERATOR_NAME_LENGTH = 64;

/**
 * Clean a display name the same way the Host does.
 *
 * Control characters are dropped, whitespace is collapsed, the value is capped,
 * and an empty result becomes `''`. Exported so the settings UI and the backend
 * agree on what "blank" means.
 */
export function normalizeOperatorName(raw: string): string {
  const cleaned = Array.from(raw)
    .filter((ch) => {
      const code = ch.codePointAt(0) ?? 0;
      // Match Rust's `char::is_control` closely enough for a display label:
      // C0 and C1 controls, plus DEL.
      return !(code < 0x20 || (code >= 0x7f && code <= 0x9f));
    })
    .join('');
  const collapsed = cleaned.split(/\s+/).filter(Boolean).join(' ');
  return Array.from(collapsed).slice(0, MAX_OPERATOR_NAME_LENGTH).join('').trim();
}

/**
 * Read the stored display name, or `''` when unset.
 *
 * # This is a self-description, not an identity
 *
 * Nothing verifies the value. It is a label the person at this machine typed,
 * used only so an audit row can say "the person here called themselves X". It
 * is never a credential and must never be presented as an authenticated user.
 *
 * USER-002: the profile (below) is now the source of truth; this stays as the
 * audit-label projection of it so the `X-Operator-Name` wiring keeps working.
 */
export function loadOperatorName(): string {
  try {
    const raw = window.localStorage.getItem(OPERATOR_NAME_KEY);
    if (raw !== null) {
      const cleaned = normalizeOperatorName(raw);
      if (cleaned !== '') return cleaned;
    }
  } catch {
    // fall through to the profile
  }
  // A profile created before this key existed still has a name to report.
  const profile = loadLocalProfile();
  return profile?.displayName ?? '';
}

/** Persist the display name. An empty value clears it. */
export function saveOperatorName(raw: string): void {
  try {
    const cleaned = normalizeOperatorName(raw);
    if (cleaned === '') {
      window.localStorage.removeItem(OPERATOR_NAME_KEY);
      return;
    }
    window.localStorage.setItem(OPERATOR_NAME_KEY, cleaned);
  } catch {
    // A storage failure must not break the app: the name is optional.
  }
}

/* -------------------------------------------------------------------------- */
/*  USER-002: the single local user profile                                  */
/* -------------------------------------------------------------------------- */

/**
 * Storage key for the local profile.
 *
 * Separate from `AetherSettings` for the same reason the operator name is: the
 * profile is the user's own record, not a cosmetic preference, and
 * `resetSettings()` must never be able to erase it.
 */
const LOCAL_PROFILE_KEY = 'aether-os-local-profile-v1';

/**
 * The avatar tones `Avatar` actually renders.
 *
 * Kept in sync with `src/components/ui/Avatar.tsx`'s `tones` map by
 * construction: an unrecognised value read from storage falls back to
 * `DEFAULT_AVATAR_TONE` rather than reaching the component.
 */
export const AVATAR_TONES = ['blue', 'iris', 'teal', 'sand', 'slate'] as const;

export type LocalAvatarTone = (typeof AVATAR_TONES)[number];

export const DEFAULT_AVATAR_TONE: LocalAvatarTone = 'blue';

/**
 * One machine, one local person.
 *
 * `createdAtMs` is stamped once, the first time a profile is saved, and is
 * preserved across edits — it answers "when did this machine get its user",
 * which cannot be reconstructed later if edits overwrite it.
 *
 * `null` means the creation time is genuinely unknown: a profile carried over
 * from the legacy operator-name key never recorded one. That is different from
 * "created at the epoch", and rendering it as a date would be a fabrication.
 */
export interface LocalProfile {
  displayName: string;
  avatarTone: LocalAvatarTone;
  createdAtMs: number | null;
}

/**
 * A stored timestamp, or `null` when it cannot be trusted as a real instant.
 *
 * `0` is the sentinel an earlier build wrote for "unknown", so it is folded into
 * the same `null` here rather than surfacing as 1970-01-01 in the UI.
 */
function readCreatedAt(value: unknown): number | null {
  if (typeof value !== 'number' || !Number.isFinite(value) || value <= 0) {
    return null;
  }
  return value;
}

function isAvatarTone(value: unknown): value is LocalAvatarTone {
  return (
    typeof value === 'string' && (AVATAR_TONES as readonly string[]).includes(value)
  );
}

/**
 * Read the local profile, or `null` when this machine has none yet.
 *
 * `null` is meaningful: it is what drives the first-run prompt. A profile only
 * exists once someone typed a valid name, so there is no placeholder record to
 * mistake for a real one.
 *
 * Every failure mode — absent key, corrupt JSON, wrong shape, blank name —
 * returns `null` instead of throwing. A broken record must not take down the
 * provider that also renders settings.
 */
export function loadLocalProfile(): LocalProfile | null {
  try {
    const raw = window.localStorage.getItem(LOCAL_PROFILE_KEY);
    if (raw === null) {
      // Migration path: an older build only stored the operator label.
      const legacy = window.localStorage.getItem(OPERATOR_NAME_KEY);
      if (legacy === null) return null;
      const name = normalizeOperatorName(legacy);
      if (name === '') return null;
      return {
        displayName: name,
        avatarTone: DEFAULT_AVATAR_TONE,
        // The legacy key carried no timestamp at all. `null` says so; a number
        // here -- 0 or "now" -- would both be inventions.
        createdAtMs: null,
      };
    }
    const parsed: unknown = JSON.parse(raw);
    if (!isRecord(parsed)) return null;
    const displayName =
      typeof parsed.displayName === 'string'
        ? normalizeOperatorName(parsed.displayName)
        : '';
    if (displayName === '') return null;
    return {
      displayName,
      avatarTone: isAvatarTone(parsed.avatarTone)
        ? parsed.avatarTone
        : DEFAULT_AVATAR_TONE,
      createdAtMs: readCreatedAt(parsed.createdAtMs),
    };
  } catch {
    return null;
  }
}

/**
 * Persist the local profile.
 *
 * Returns the stored profile, or `null` when the name was blank — a machine
 * with no valid name has no profile, and silently keeping the previous one
 * would make "saved" mean nothing.
 *
 * # When the creation time is stamped
 *
 * Only a profile that did not exist before gets `Date.now()`. An edit carries
 * the previous value forward -- including `null`, which stays `null`: a legacy
 * profile whose origin nobody recorded must not acquire a creation date just
 * because someone renamed it.
 */
export function saveLocalProfile(input: {
  displayName: string;
  avatarTone: LocalAvatarTone;
  createdAtMs?: number | null;
}): LocalProfile | null {
  const displayName = normalizeOperatorName(input.displayName);
  if (displayName === '') return null;
  const existing = loadLocalProfile();
  const createdAtMs =
    input.createdAtMs !== undefined
      ? readCreatedAt(input.createdAtMs)
      : existing !== null
        ? existing.createdAtMs
        : Date.now();
  const profile: LocalProfile = {
    displayName,
    avatarTone: isAvatarTone(input.avatarTone) ? input.avatarTone : DEFAULT_AVATAR_TONE,
    createdAtMs,
  };
  try {
    window.localStorage.setItem(LOCAL_PROFILE_KEY, JSON.stringify(profile));
    // Keep the audit label in step so `X-Operator-Name` reports the same name.
    saveOperatorName(profile.displayName);
  } catch {
    // Storage unavailable: the caller sees `null` and can report the failure.
    return null;
  }
  return profile;
}

/**
 * Remove the local profile and its audit-label copy.
 *
 * This touches exactly two keys. It cannot reach sessions, tasks, agent runs,
 * artifacts or appearance settings — none of them live here.
 */
export function clearLocalProfile(): void {
  try {
    window.localStorage.removeItem(LOCAL_PROFILE_KEY);
    window.localStorage.removeItem(OPERATOR_NAME_KEY);
  } catch {
    // Nothing to recover: the caller re-reads and reports whatever remains.
  }
}

export const DEFAULT_SETTINGS: AetherSettings = {
  language: 'zh-CN',
  appearance: 'light',
  accent: 'blue',
  wallpaper: 'dawn',
  dockMagnification: true,
  reduceMotion: false,
  showSeconds: false,
  memoryEnabled: true,
  localOnly: true,
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function loadSettings(): AetherSettings {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return DEFAULT_SETTINGS;
    const parsed: unknown = JSON.parse(raw);
    if (!isRecord(parsed)) return DEFAULT_SETTINGS;

    return {
      language:
        parsed.language === 'en-US' || parsed.language === 'zh-CN'
          ? parsed.language
          : DEFAULT_SETTINGS.language,
      appearance:
        parsed.appearance === 'dark' ||
        parsed.appearance === 'light' ||
        parsed.appearance === 'system'
          ? parsed.appearance
          : DEFAULT_SETTINGS.appearance,
      accent:
        parsed.accent === 'blue' ||
        parsed.accent === 'iris' ||
        parsed.accent === 'teal' ||
        parsed.accent === 'graphite'
          ? parsed.accent
          : DEFAULT_SETTINGS.accent,
      wallpaper:
        parsed.wallpaper === 'dawn' ||
        parsed.wallpaper === 'mist' ||
        parsed.wallpaper === 'linen'
          ? parsed.wallpaper
          : DEFAULT_SETTINGS.wallpaper,
      dockMagnification:
        typeof parsed.dockMagnification === 'boolean'
          ? parsed.dockMagnification
          : DEFAULT_SETTINGS.dockMagnification,
      reduceMotion:
        typeof parsed.reduceMotion === 'boolean'
          ? parsed.reduceMotion
          : DEFAULT_SETTINGS.reduceMotion,
      showSeconds:
        typeof parsed.showSeconds === 'boolean'
          ? parsed.showSeconds
          : DEFAULT_SETTINGS.showSeconds,
      memoryEnabled:
        typeof parsed.memoryEnabled === 'boolean'
          ? parsed.memoryEnabled
          : DEFAULT_SETTINGS.memoryEnabled,
      localOnly:
        typeof parsed.localOnly === 'boolean'
          ? parsed.localOnly
          : DEFAULT_SETTINGS.localOnly,
    };
  } catch {
    return DEFAULT_SETTINGS;
  }
}

interface SettingsContextValue {
  settings: AetherSettings;
  resolvedTheme: 'light' | 'dark';
  updateSetting: <Key extends keyof AetherSettings>(
    key: Key,
    value: AetherSettings[Key],
  ) => void;
  resetSettings: () => void;
  /** The machine's local user profile, or `null` before the first save. */
  profile: LocalProfile | null;
  /** Save the profile and publish it to every consumer in the same tick. */
  updateProfile: (input: {
    displayName: string;
    avatarTone: LocalAvatarTone;
  }) => LocalProfile | null;
  /** Remove the profile. Does not touch any other stored value. */
  resetProfile: () => void;
}

const SettingsContext = createContext<SettingsContextValue | null>(null);

function getSystemDark(): boolean {
  if (typeof window === 'undefined' || !window.matchMedia) return false;
  return window.matchMedia('(prefers-color-scheme: dark)').matches;
}

export function SettingsProvider({ children }: { children: ReactNode }) {
  const [settings, setSettings] = useState<AetherSettings>(loadSettings);
  const [systemDark, setSystemDark] = useState<boolean>(getSystemDark);
  // USER-002: read once at mount, then owned by this provider so every consumer
  // re-renders from the same value. Components must never read localStorage
  // themselves -- that is what made the old name a frozen string.
  const [profile, setProfile] = useState<LocalProfile | null>(loadLocalProfile);

  useEffect(() => {
    if (!window.matchMedia) return;
    const media = window.matchMedia('(prefers-color-scheme: dark)');
    const handleChange = (event: MediaQueryListEvent) => setSystemDark(event.matches);
    media.addEventListener('change', handleChange);
    return () => media.removeEventListener('change', handleChange);
  }, []);

  const resolvedTheme: 'light' | 'dark' =
    settings.appearance === 'system' ? (systemDark ? 'dark' : 'light') : settings.appearance;

  useEffect(() => {
    const root = document.documentElement;
    root.dataset.theme = resolvedTheme;
    root.dataset.accent = settings.accent;
    root.dataset.wallpaper = settings.wallpaper;
    root.classList.toggle('reduce-motion', settings.reduceMotion);
  }, [resolvedTheme, settings.accent, settings.wallpaper, settings.reduceMotion]);

  /**
   * Mirror the UI language into the desktop shell.
   *
   * AETHER-DB-BACKUP-ERROR-UX-1A. The startup-failure dialog is drawn from Rust
   * before any window exists, so it cannot read this provider's storage. The
   * shell keeps a small file beside the database instead, and this effect is the
   * only writer. It runs at mount (so a first launch is mirrored before any
   * failure can occur) and again whenever the language changes.
   *
   * Outside the desktop shell -- `vite dev`, Vitest -- there is no bridge and the
   * call is skipped: the mirror only exists for the shell to read.
   */
  useEffect(() => {
    const internals = (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    if (typeof internals !== 'object' || internals === null) return;
    void (async () => {
      try {
        // Call the shell's injected bridge directly: a dynamic `import()` of the
        // package's bare specifier does not resolve in a bundled renderer, so the
        // mirror was never written. See `src/state/auth.ts` for the full note.
        const bridge = internals as {
          invoke: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
        };
        await bridge.invoke('save_ui_locale', { language: settings.language });
      } catch {
        // A stale mirror only means the startup dialog may fall back to English.
        // It must never interrupt the app.
      }
    })();
  }, [settings.language]);

  useEffect(() => {
    try {
      window.localStorage.setItem(STORAGE_KEY, JSON.stringify(settings));
    } catch {
      // Local storage can be unavailable in private modes; the demo should still work.
    }
  }, [settings]);

  const updateSetting = useCallback(
    <Key extends keyof AetherSettings>(key: Key, value: AetherSettings[Key]) => {
      setSettings((current) => ({ ...current, [key]: value }));
    },
    [],
  );

  const resetSettings = useCallback(() => setSettings(DEFAULT_SETTINGS), []);

  const updateProfile = useCallback(
    (input: { displayName: string; avatarTone: LocalAvatarTone }) => {
      const saved = saveLocalProfile(input);
      setProfile(saved);
      return saved;
    },
    [],
  );

  const resetProfile = useCallback(() => {
    clearLocalProfile();
    setProfile(null);
  }, []);

  const value = useMemo<SettingsContextValue>(
    () => ({
      settings,
      resolvedTheme,
      updateSetting,
      resetSettings,
      profile,
      updateProfile,
      resetProfile,
    }),
    [settings, resolvedTheme, updateSetting, resetSettings, profile, updateProfile, resetProfile],
  );

  return <SettingsContext.Provider value={value}>{children}</SettingsContext.Provider>;
}

export function useSettings(): SettingsContextValue {
  const context = useContext(SettingsContext);
  if (!context) {
    throw new Error('useSettings must be used inside SettingsProvider');
  }
  return context;
}
