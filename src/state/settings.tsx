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
 */
export function loadOperatorName(): string {
  try {
    const raw = window.localStorage.getItem(OPERATOR_NAME_KEY);
    return raw === null ? '' : normalizeOperatorName(raw);
  } catch {
    return '';
  }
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
}

const SettingsContext = createContext<SettingsContextValue | null>(null);

function getSystemDark(): boolean {
  if (typeof window === 'undefined' || !window.matchMedia) return false;
  return window.matchMedia('(prefers-color-scheme: dark)').matches;
}

export function SettingsProvider({ children }: { children: ReactNode }) {
  const [settings, setSettings] = useState<AetherSettings>(loadSettings);
  const [systemDark, setSystemDark] = useState<boolean>(getSystemDark);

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

  const value = useMemo<SettingsContextValue>(
    () => ({ settings, resolvedTheme, updateSetting, resetSettings }),
    [settings, resolvedTheme, updateSetting, resetSettings],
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
