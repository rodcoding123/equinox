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

function syncDocumentLang(loc: Locale): void {
  if (typeof document !== 'undefined') {
    document.documentElement.lang = loc === 'en' ? 'en' : 'pt-BR';
  }
}

let currentLocale: Locale = detectInitialLocale();
syncDocumentLang(currentLocale);
const listeners = new Set<(l: Locale) => void>();

export function getLocale(): Locale {
  return currentLocale;
}

export function setLocale(next: Locale): void {
  currentLocale = next;
  syncDocumentLang(next);
  try {
    localStorage.setItem(STORAGE_KEY, next);
  } catch {
    // ignore storage errors
  }
  listeners.forEach((fn) => fn(next));
}

export function tn(
  n: number,
  pt: [string, string],
  en: [string, string],
  locale: Locale = currentLocale
): string {
  const formatted = n.toLocaleString(locale === 'en' ? 'en-US' : 'pt-BR');
  const pair = locale === 'en' ? en : pt;
  return `${formatted} ${n === 1 ? pair[0] : pair[1]}`;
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
  const plural = (n: number, pt: [string, string], en: [string, string]) => tn(n, pt, en, locale);
  return { locale, setLocale, toggle, t, tn: plural };
}
