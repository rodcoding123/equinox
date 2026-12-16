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

  setTimeout(() => {
    warm('agora', () => api.agoraGet());
    warm('economics:30', () => api.economics(30));
    warm('adaptive', () => api.adaptiveDashboard());
    warm('orch', () => api.orchestratorOverview());
    warm('topology', () => api.orchestratorTopology());
    warm('templates', () => api.templatesList());
    warm('tasks', () => api.tasksList());
    warm('work_orders', () => api.workOrdersList());
    warm('benchmarks:30', () => api.benchmarks(30));
    warm('context_diet', () => api.contextDiet());
    warm('gateway', () => api.mcpGateway());
    warm('filter_stats', () => api.filterStats());
    warm('kaizen', () => api.kaizenDashboard());
    warm('insights', () => api.insightsOverview());
    warm('models:for_you', () => api.modelsRecommend('for_you'));
    warm('arena', () => api.arenaOverview());
    warm('sys_perf', () => api.systemPerf());
  }, 220);
}
