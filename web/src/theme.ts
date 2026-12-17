import { useEffect, useState } from 'react';

export type ThemeMode = 'light' | 'dark';

const listeners = new Set<(theme: ThemeMode) => void>();

function readInitialTheme(): ThemeMode {
  if (typeof window === 'undefined') return 'light';
  try {
    const stored = localStorage.getItem('equinox_theme');
    if (stored === 'light' || stored === 'dark') return stored;
  } catch {
    // ignore storage restriction and still honor OS dark-mode preference
  }
  try {
    if (window.matchMedia?.('(prefers-color-scheme: dark)').matches) return 'dark';
  } catch {
    // ignore matchMedia unavailability
  }
  return 'light';
}

let currentTheme: ThemeMode = readInitialTheme();

function applyDomTheme(theme: ThemeMode) {
  if (typeof document !== 'undefined') {
    document.documentElement.dataset.theme = theme;
  }
}

applyDomTheme(currentTheme);

export function setTheme(next: ThemeMode): void {
  currentTheme = next;
  try {
    localStorage.setItem('equinox_theme', next);
  } catch {
    // ignore
  }
  applyDomTheme(next);
  listeners.forEach((fn) => fn(next));
}

export function toggleTheme(): void {
  setTheme(currentTheme === 'dark' ? 'light' : 'dark');
}

export function useTheme(): {
  theme: ThemeMode;
  isDark: boolean;
  toggle: () => void;
  setTheme: (t: ThemeMode) => void;
} {
  const [theme, setLocal] = useState<ThemeMode>(currentTheme);

  useEffect(() => {
    applyDomTheme(currentTheme);
    listeners.add(setLocal);
    const onStorage = (e: StorageEvent) => {
      if (e.key === 'equinox_theme' && (e.newValue === 'light' || e.newValue === 'dark')) {
        currentTheme = e.newValue;
        applyDomTheme(e.newValue);
        setLocal(e.newValue);
      }
    };
    window.addEventListener('storage', onStorage);
    return () => {
      listeners.delete(setLocal);
      window.removeEventListener('storage', onStorage);
    };
  }, []);

  return {
    theme,
    isDark: theme === 'dark',
    toggle: toggleTheme,
    setTheme,
  };
}
