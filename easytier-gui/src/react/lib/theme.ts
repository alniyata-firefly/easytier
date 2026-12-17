import { useEffect, useState } from 'react';

export const clientThemeKey = 'easytier.client.theme';
export const supportedThemes = ['system', 'light', 'dark'] as const;
export type ThemeMode = (typeof supportedThemes)[number];

export const isThemeMode = (value: unknown): value is ThemeMode =>
  value === 'system' || value === 'light' || value === 'dark';

let currentMode: ThemeMode = 'system';
let initialized = false;
const listeners = new Set<() => void>();

function resolveTheme(mode: ThemeMode): 'light' | 'dark' {
  if (mode !== 'system') return mode;
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  }
  return 'light';
}

function applyTheme(mode: ThemeMode) {
  if (typeof document === 'undefined') return;
  const resolved = resolveTheme(mode);
  document.documentElement.dataset.theme = resolved;
  document.documentElement.style.colorScheme = resolved;
}

export function initTheme() {
  if (initialized || typeof window === 'undefined') return;
  initialized = true;
  try {
    const saved = window.localStorage.getItem(clientThemeKey);
    if (isThemeMode(saved)) currentMode = saved;
  } catch {
    // 浏览器可能禁用了本地存储。
  }
  applyTheme(currentMode);
  if (typeof window.matchMedia === 'function') {
    const media = window.matchMedia('(prefers-color-scheme: dark)');
    const handleChange = () => {
      if (currentMode === 'system') {
        applyTheme(currentMode);
        listeners.forEach(listener => listener());
      }
    };
    media.addEventListener?.('change', handleChange);
  }
}

export function getThemeMode(): ThemeMode {
  initTheme();
  return currentMode;
}

export function setThemeMode(mode: ThemeMode) {
  initTheme();
  currentMode = mode;
  try {
    window.localStorage.setItem(clientThemeKey, mode);
  } catch {
    // 浏览器可能禁用了本地存储。
  }
  applyTheme(mode);
  listeners.forEach(listener => listener());
}

export function cycleThemeMode() {
  const index = supportedThemes.indexOf(getThemeMode());
  setThemeMode(supportedThemes[(index + 1) % supportedThemes.length]);
}

export function useTheme(): [ThemeMode, (mode: ThemeMode) => void] {
  const [mode, setMode] = useState<ThemeMode>(() => getThemeMode());
  useEffect(() => {
    const sync = () => setMode(currentMode);
    listeners.add(sync);
    sync();
    return () => {
      listeners.delete(sync);
    };
  }, []);
  return [mode, setThemeMode];
}
