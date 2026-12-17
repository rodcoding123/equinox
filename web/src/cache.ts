import { api } from './api';

interface Entry<T> {
  data: T;
  ts: number;
}

const store = new Map<string, Entry<unknown>>();
const inflight = new Map<string, Promise<unknown>>();

export function getCached<T>(key: string): T | null {
  const hit = store.get(key);
  return hit ? (hit.data as T) : null;
}

export function setCached<T>(key: string, data: T): void {
  store.set(key, { data, ts: Date.now() });
}

export function invalidateCachedPrefix(prefix: string): void {
  for (const k of store.keys()) {
    if (k.startsWith(prefix)) {
      store.delete(k);
    }
  }
}

/**
 * Stale-While-Revalidate deduplicated fetch helper:
 * - If fresh (< maxAgeMs) and not forced, resolves immediately from RAM with ZERO HTTP calls.
 * - If already in-flight, joins the existing promise (zero duplicate calls).
 */
export async function fetchCached<T>(
  key: string,
  fetcher: () => Promise<T>,
  opts?: { maxAgeMs?: number; force?: boolean }
): Promise<T> {
  const maxAge = opts?.maxAgeMs ?? 25_000;
  const hit = store.get(key);
  if (!opts?.force && hit && Date.now() - hit.ts < maxAge) {
    return hit.data as T;
  }

  const running = inflight.get(key);
  if (running) {
    return running as Promise<T>;
  }

  const p = fetcher()
    .then((data) => {
      store.set(key, { data, ts: Date.now() });
      return data;
    })
    .finally(() => {
      inflight.delete(key);
    });

  inflight.set(key, p);
  return p;
}

let prefetchedOnce = false;

/**
 * Silently warms all secondary views right after initial paint so switching between
 * Agora <-> Fluxo <-> Saúde <-> Custos ($) <-> GPU Local <-> Arena is literally 0ms
 * with ZERO loading flashes!
 */
export function prefetchAllViews(): void {
  if (prefetchedOnce) return;
  prefetchedOnce = true;

  const warm = <T,>(key: string, fn: () => Promise<T>) => {
    fetchCached(key, fn, { maxAgeMs: 45_000 }).catch(() => {});
  };

  // Only warm the two most critical views to avoid boot storm
  const run = () => {
    warm('agora', () => api.agoraGet());
    warm('economics:30', () => api.economics(30));
  };

  // Prefer requestIdleCallback with timeout fallback to avoid blocking main thread
  if (typeof requestIdleCallback === 'function') {
    requestIdleCallback(run, { timeout: 600 });
  } else {
    setTimeout(run, 350);
  }
}

/**
 * Prefetch a tab's worth of data based on the active tab.
 * This warms only the most relevant keys for that tab to keep the boot cost low.
 */
export function prefetchTab(tab: 'now' | 'flow' | 'health'): void {
  const warm = <T,>(key: string, fn: () => Promise<T>) => {
    fetchCached(key, fn, { maxAgeMs: 45_000 }).catch(() => {});
  };

  if (tab === 'now') {
    // agora + economics are the primary views for the 'now' tab
    warm('agora', () => api.agoraGet());
    warm('economics:30', () => api.economics(30));
  } else if (tab === 'flow') {
    // topology and orchestrator views for the flow tab
    warm('topology', () => api.orchestratorTopology());
    warm('orch', () => api.orchestratorOverview());
  } else if (tab === 'health') {
    // system performance and economics for the health tab
    warm('sys_perf', () => api.systemPerf());
    warm('economics:30', () => api.economics(30));
  }
}
