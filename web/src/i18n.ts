import { useEffect, useState } from 'react';

export type Locale = 'pt' | 'en';

const STORAGE_KEY = 'equinox_locale';

function detectInitialLocale(): Locale {
  try {
    const saved = localStorage.getItem(STORAGE_KEY);
    if (saved === 'pt' || saved === 'en') return saved;
  } catch {
    // ignore storage errors
  }
  const nav = typeof navigator !== 'undefined' ? (navigator.language || '').toLowerCase() : 'pt';
  return nav.startsWith('pt') ? 'pt' : 'en';
}

let currentLocale: Locale = detectInitialLocale();
const listeners = new Set<(l: Locale) => void>();

export function getLocale(): Locale {
  return currentLocale;
}

export function setLocale(next: Locale): void {
  currentLocale = next;
  try {
    localStorage.setItem(STORAGE_KEY, next);
  } catch {
    // ignore storage errors
  }
  listeners.forEach((fn) => fn(next));
}

export function useLocale() {
  const [locale, setLoc] = useState<Locale>(() => currentLocale);
  useEffect(() => {
    const fn = (l: Locale) => setLoc(l);
    listeners.add(fn);
    return () => {
      listeners.delete(fn);
    };
  }, []);
  const t = (pt: string, en: string) => (locale === 'en' ? en : pt);
  const toggle = () => setLocale(locale === 'pt' ? 'en' : 'pt');
  return { locale, setLocale, toggle, t };
}
