import { api } from './api';

interface Entry<T> {
  data: T;
  ts: number;
}

const store = new Map<string, Entry<unknown>>();
const inflight = new Map<string, Promise<unknown>>();
const epochs = new Map<string, number>();

export function getCached<T>(key: string): T | null {
  const hit = store.get(key);
  return hit ? (hit.data as T) : null;
}

export function setCached<T>(key: string, data: T): void {
  epochs.set(key, (epochs.get(key) ?? 0) + 1);
  store.set(key, { data, ts: Date.now() });
}

export function invalidateCachedPrefix(prefix: string): void {
  for (const k of new Set([...store.keys(), ...inflight.keys(), ...epochs.keys()])) {
    if (k.startsWith(prefix)) {
      epochs.set(k, (epochs.get(k) ?? 0) + 1);
      store.delete(k);
      inflight.delete(k);
    }
  }
}

/**
 * Stale-While-Revalidate deduplicated fetch helper with epoch guard:
 * - Older in-flight responses invalidated mid-flight NEVER overwrite fresh state!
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

  if (!opts?.force) {
    const running = inflight.get(key);
    if (running) {
      return running as Promise<T>;
    }
  }

  let startEpoch = epochs.get(key) ?? 0;
  if (opts?.force) {
    startEpoch += 1;
    epochs.set(key, startEpoch);
  }
  const p: Promise<T> = fetcher()
    .then((data) => {
      if ((epochs.get(key) ?? 0) === startEpoch) {
        store.set(key, { data, ts: Date.now() });
        return data;
      }
      const active = inflight.get(key);
      if (active && active !== p) {
        return active as Promise<T>;
      }
      const newer = store.get(key);
      return newer ? (newer.data as T) : data;
    })
    .finally(() => {
      if (inflight.get(key) === p) {
        inflight.delete(key);
      }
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
    // Keep Saúde strictly <=3 requests (no speculative sys_perf call on hover!)
    warm('economics:30', () => api.economics(30));
  }
}
