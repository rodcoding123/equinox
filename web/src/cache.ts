import { api } from './api';

interface Entry<T> {
  data: T;
  ts: number;
}

export class StaleRequestError extends Error {
  constructor(key: string) {
    super(`Stale superseded request: ${key}`);
    this.name = 'StaleRequestError';
  }
}

export function isStaleError(err: unknown): boolean {
  return err instanceof StaleRequestError;
}

const store = new Map<string, Entry<unknown>>();
const inflight = new Map<string, Promise<unknown>>();
const inflightForced = new Map<string, Promise<unknown>>();
const epochs = new Map<string, number>();
// C15-M01 + C16-L03: Bounded LRU per-run Arena mutation ledger surviving `invalidateCachedPrefix('arena')`
// while pruning server-acknowledged revisions (`incoming.mutation_revision >= ledger.mutation_revision`)!
const MAX_ARENA_LEDGER_ENTRIES = 25;
const arenaRunMutations = new Map<string, { id: string; mutation_revision?: number }>();

export function recordArenaRunMutation<R extends { id: string; mutation_revision?: number }>(
  run: R,
  merger: (existing: R | null, incoming: R) => R
): void {
  const existing = (arenaRunMutations.get(run.id) as R | undefined) ?? null;
  arenaRunMutations.delete(run.id);
  arenaRunMutations.set(run.id, merger(existing, run));
  while (arenaRunMutations.size > MAX_ARENA_LEDGER_ENTRIES) {
    const oldestKey = arenaRunMutations.keys().next().value;
    if (oldestKey === undefined) break;
    arenaRunMutations.delete(oldestKey);
  }
}

export function applyArenaRunLedger<
  R extends { id: string; mutation_revision?: number },
  T extends { runs: R[] },
>(
  overview: T,
  merger: (incoming: R, existing: R) => R,
  opts?: { pruneFromRaw?: boolean }
): T {
  if (arenaRunMutations.size === 0 || !overview.runs?.length) return overview;
  let changed = false;
  const mergedRuns = overview.runs.map((inRun) => {
    const ledgerEntry = arenaRunMutations.get(inRun.id) as R | undefined;
    if (!ledgerEntry) return inRun;
    const inRev = inRun.mutation_revision ?? 0;
    const ledRev = ledgerEntry.mutation_revision ?? 0;
    const next = merger(inRun, ledgerEntry);
    // C16-L03 + C17-L03: Prune ONLY against raw server overview revisions (never locally merged)!
    if (opts?.pruneFromRaw && inRev >= ledRev) {
      arenaRunMutations.delete(inRun.id);
    }
    if (next !== inRun) changed = true;
    return next;
  });
  return changed ? { ...overview, runs: mergedRuns } : overview;
}

export function getArenaRunLedgerSize(): number {
  return arenaRunMutations.size;
}

export function clearArenaRunLedger(): void {
  arenaRunMutations.clear();
}

export function getCached<T>(key: string): T | null {
  const hit = store.get(key);
  return hit ? (hit.data as T) : null;
}

export function getCachedIfFresh<T>(key: string, maxAgeMs: number): T | null {
  const hit = store.get(key);
  if (!hit || Date.now() - hit.ts >= maxAgeMs) return null;
  return hit.data as T;
}

export function setCached<T>(key: string, data: T): void {
  epochs.set(key, (epochs.get(key) ?? 0) + 1);
  store.set(key, { data, ts: Date.now() });
}

/**
 * C14-M01 + C14-M02: Mutates/writes the cached entry WITHOUT advancing the request epoch,
 * so accepted mutations (Arena vote/judge) and direct setup commits keep the shared cache fresh
 * without killing unrelated in-flight fetches with `StaleRequestError`.
 */
export function patchCachedSilent<T>(key: string, updater: (prev: T | null) => T | null): void {
  const hit = store.get(key);
  const prev = hit ? (hit.data as T) : null;
  const next = updater(prev);
  if (next === null) return;
  store.set(key, { data: next, ts: Date.now() });
}

export function invalidateCachedPrefix(prefix: string): void {
  for (const k of new Set([
    ...store.keys(),
    ...inflight.keys(),
    ...inflightForced.keys(),
    ...epochs.keys(),
  ])) {
    if (k.startsWith(prefix)) {
      epochs.set(k, (epochs.get(k) ?? 0) + 1);
      store.delete(k);
      inflight.delete(k);
      inflightForced.delete(k);
    }
  }
}

/**
 * Stale-While-Revalidate deduplicated fetch helper with epoch & forced-in-flight guard (M47-01):
 * - Non-forced consumers ALWAYS join a pending forced (or in-flight) refresh BEFORE consulting
 *   cached entries so a forced snapshot can NEVER be superseded by older cached data!
 * - Older in-flight responses invalidated or superseded mid-flight NEVER overwrite fresh state!
 */
export async function fetchCached<T>(
  key: string,
  fetcher: () => Promise<T>,
  opts?: { maxAgeMs?: number; force?: boolean; mergeIntoCache?: (incoming: T, existing: T | null) => T }
): Promise<T> {
  const maxAge = opts?.maxAgeMs ?? 25_000;
  if (!opts?.force) {
    const pendingForced = inflightForced.get(key);
    if (pendingForced) {
      return pendingForced as Promise<T>;
    }
    const running = inflight.get(key);
    if (running) {
      return running as Promise<T>;
    }
    const hit = store.get(key);
    if (hit && Date.now() - hit.ts < maxAge) {
      return hit.data as T;
    }
  }

  let startEpoch = epochs.get(key) ?? 0;
  if (opts?.force) {
    startEpoch += 1;
    epochs.set(key, startEpoch);
  }
  let p!: Promise<T>;
  p = fetcher()
    .then((data) => {
      if ((epochs.get(key) ?? 0) === startEpoch) {
        const existing = store.get(key)?.data as T | undefined;
        const merged = opts?.mergeIntoCache ? opts.mergeIntoCache(data, existing ?? null) : data;
        store.set(key, { data: merged, ts: Date.now() });
        return merged;
      }
      // Request was superseded or invalidated mid-flight: NEVER return stale/invalidated payload!
      const active = inflightForced.get(key) ?? inflight.get(key);
      if (active && active !== p) {
        return active as Promise<T>;
      }
      throw new StaleRequestError(key);
    })
    .catch((err) => {
      // On forced-refresh failure, evict stale ghost data so the next non-forced read retries cleanly!
      if (opts?.force && (epochs.get(key) ?? 0) === startEpoch) {
        store.delete(key);
      }
      throw err;
    })
    .finally(() => {
      if (inflight.get(key) === p) {
        inflight.delete(key);
      }
      if (inflightForced.get(key) === p) {
        inflightForced.delete(key);
      }
    });

  inflight.set(key, p);
  if (opts?.force) {
    inflightForced.set(key, p);
  }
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
    // Keep Saúde strictly <=3 requests TOTAL (warm filter_stats which Eficiência mounts — not economics!)
    warm('filter_stats', () => api.filterStats());
  }
}
