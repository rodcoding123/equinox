import type {
  AdaptiveDashboard,
  AgoraBlocker,
  AgoraSnapshot,
  DailyCostPoint,
  DailyTrendPoint,
  EconomicsReport,
  InstallJobState,
  KaizenWeekPoint,
  LiveTopologySnapshot,
  ProjectPulse,
  ProviderLanePulse,
  QuadrantPoint,
  SetupStatus,
  WorkOrder,
} from './api';
import { Locale, tn } from './i18n';

export type ProviderId = 'claude' | 'codex' | 'gemini' | 'local';
export type Tone = 'live' | 'need' | 'fail' | 'tip' | 'quiet' | 'ok' | 'empty';

/** Canonical display name — standardizes "Antigravity" everywhere and eliminates "AGY". */
export function providerName(id: string | null | undefined, locale: Locale = 'en'): string {
  const k = (id || '').trim().toLowerCase();
  if (k === 'claude' || k.includes('claude')) return 'Claude';
  if (k === 'codex' || k.includes('codex')) return 'Codex';
  if (k === 'gemini' || k.includes('antigravity') || k === 'agy') return 'Antigravity';
  if (k === 'local' || k.includes('gpu') || k.includes('ollama')) {
    return locale === 'en' ? 'Local GPU' : 'GPU local';
  }
  return id ? id.charAt(0).toUpperCase() + id.slice(1) : 'Claude';
}

export function normalizeProviderId(id: string | null | undefined): ProviderId {
  const k = (id || '').trim().toLowerCase();
  if (k === 'codex' || k.includes('codex')) return 'codex';
  if (k === 'gemini' || k.includes('antigravity') || k === 'agy') return 'gemini';
  if (k === 'local' || k.includes('gpu')) return 'local';
  return 'claude';
}

/**
 * M12-01: Safe data-URI conversion for QR SVGs (eliminates dangerouslySetInnerHTML XSS vector).
 * Accepts optional leading `<?xml ...?>` declaration emitted by QR encoders before validating `<svg ... </svg>`.
 */
export function qrSvgToDataUri(svg: string | null | undefined): string | null {
  if (!svg) return null;
  let s = svg.trim();
  if (s.startsWith('<?xml')) {
    const closeIdx = s.indexOf('?>');
    if (closeIdx === -1) return null;
    s = s.slice(closeIdx + 2).trim();
  }
  if (!s.startsWith('<svg') || !s.endsWith('</svg>')) return null;
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(s)}`;
}

export interface NextAiRecommendation {
  provider: 'claude' | 'codex' | 'gemini';
  name: string;
  unavailable: boolean;
  weeklyUsedPct: number | null;
  resetLabel: string | null;
  source: 'weekly' | 'fallback' | 'none';
  isEstimate: boolean;
  sourceWordPt: string;
  sourceWordEn: string;
  headlinePt: string;
  headlineEn: string;
}

/**
 * M12-10: Single source of truth for "Which AI to use next?" shared across Now, Health > Limits, and Handoff.
 * Never recommends a disconnected AI; returns explicit `unavailable: true` when no provider is connected.
 */
export interface ResolvedProviderQuota {
  provider: 'claude' | 'codex' | 'gemini';
  /** M18-03: Which snapshot supplied the finite percentage (`adaptive`, `topology`, or `none`). */
  origin: 'adaptive' | 'topology' | 'none';
  /** Finite integer percentage in 0..=100, or `null` when unavailable/non-finite (NEVER coerced to 0!). */
  usedPct: number | null;
  remainingPct: number | null;
  status: string | null;
  resetCountdown: string | null;
  resetDayPt: string | null;
  resetExactPt: string | null;
  dataSource: string;
  isLive: boolean;
  isSynced: boolean;
  isEstimate: boolean;
  sourceWordPt: string;
  sourceWordEn: string;
}

/**
 * M17-03: Single canonical provider quota & provenance resolver shared across `nextAi()`, `buildNeeds()`,
 * `NowView`, `HealthView`, and `FlowView`.
 * - Enforces finite numeric `weekly_used_pct` (rejects `null`, `undefined`, `NaN`, `Infinity` — NEVER coerces `null` to `0`!).
 * - Keeps percentage AND provenance strictly bound to the SAME source record (NEVER borrows `live_telemetry`
 *   from topology when adaptive usage is missing or non-finite!).
 * - Explicit provenance allowlist: only `live_telemetry`, `user_calibrated`, and `mcp_report` paired with a
 *   valid finite percentage are treated as trusted non-estimates.
 */
export function resolveProviderQuotaSnapshot(
  provider: 'claude' | 'codex' | 'gemini',
  adaptive?: AdaptiveDashboard | null,
  topology?: LiveTopologySnapshot | null
): ResolvedProviderQuota {
  const coordProv = adaptive?.weekly_coordinator?.providers.find((p) => p.provider === provider);
  const topoNode = topology?.providers.find((p) => p.provider === provider);

  const finitePct = (v: unknown): number | null =>
    typeof v === 'number' && Number.isFinite(v) ? Math.min(100, Math.max(0, Math.round(v))) : null;

  const coordPct = finitePct(coordProv?.weekly_used_pct);
  const topoPct = finitePct(topoNode?.weekly_used_pct);

  let origin: 'adaptive' | 'topology' | 'none' = 'none';
  let usedPct: number | null = null;
  let rawSrc: string | undefined;
  let status: string | null = null;
  let resetCountdown: string | null = null;
  let resetDayPt: string | null = null;
  let resetExactPt: string | null = null;

  if (coordProv && coordPct !== null) {
    origin = 'adaptive';
    usedPct = coordPct;
    rawSrc = coordProv.data_source;
    status = coordProv.status ?? null;
    resetCountdown = coordProv.reset_countdown_pt || null;
    resetDayPt = coordProv.reset_day_label_pt || null;
    resetExactPt = coordProv.reset_exact_label_pt || null;
  } else if (topoNode && topoPct !== null) {
    origin = 'topology';
    usedPct = topoPct;
    rawSrc = topoNode.weekly_data_source;
    status = topoNode.weekly_status ?? null;
    resetCountdown = topoNode.reset_countdown_pt || null;
    resetDayPt = topoNode.reset_day_label_pt || null;
    resetExactPt = null;
  } else if (coordProv) {
    resetCountdown = coordProv.reset_countdown_pt || null;
    resetDayPt = coordProv.reset_day_label_pt || null;
    resetExactPt = coordProv.reset_exact_label_pt || null;
  } else if (topoNode) {
    resetCountdown = topoNode.reset_countdown_pt || null;
    resetDayPt = topoNode.reset_day_label_pt || null;
  }

  const isLive = usedPct !== null && rawSrc === 'live_telemetry';
  const isSynced = usedPct !== null && (rawSrc === 'user_calibrated' || rawSrc === 'mcp_report');
  const isEstimate = !isLive && !isSynced;

  return {
    provider,
    origin,
    usedPct,
    remainingPct: usedPct !== null ? Math.max(0, 100 - usedPct) : null,
    status,
    resetCountdown,
    resetDayPt,
    resetExactPt,
    dataSource: isLive ? 'live_telemetry' : isSynced ? rawSrc! : 'estimated_api',
    isLive,
    isSynced,
    isEstimate,
    sourceWordPt: isLive ? 'medido' : isSynced ? 'calibrado' : 'estimativa',
    sourceWordEn: isLive ? 'measured' : isSynced ? 'synced' : 'estimate',
  };
}

export const QUOTA_EXHAUSTED_PCT = 98;

export function isProviderQuotaExhausted(snap: ResolvedProviderQuota | null | undefined): boolean {
  return Boolean(snap && !snap.isEstimate && snap.usedPct !== null && snap.usedPct >= QUOTA_EXHAUSTED_PCT);
}

export function nextAi(
  topology: LiveTopologySnapshot | null | undefined,
  setup: SetupStatus | null | undefined,
  agora: AgoraSnapshot | null | undefined,
  adaptive?: AdaptiveDashboard | null
): NextAiRecommendation {
  const connected: Record<'claude' | 'codex' | 'gemini', boolean> = {
    claude: setup ? setup.claude_connected : true,
    codex: setup ? setup.codex_connected : true,
    gemini: setup ? setup.gemini_connected : true,
  };
  const connectedIds = (['claude', 'codex', 'gemini'] as const).filter((id) => connected[id]);
  if (connectedIds.length === 0) {
    return {
      provider: 'claude',
      name: '',
      unavailable: true,
      weeklyUsedPct: null,
      resetLabel: null,
      source: 'none',
      isEstimate: false,
      sourceWordPt: '',
      sourceWordEn: '',
      headlinePt: 'Conecte pelo menos uma IA em Ajustes para receber recomendações de rodízio.',
      headlineEn: 'Connect at least one AI in Settings to get weekly rotation recommendations.',
    };
  }

  // M14-09 + M17-03 + UX-C1: Resolve EVERY connected provider through the single finite-pct + bound-provenance
  // resolver! Never recommend an exhausted (>= 98% measured/synced) provider!
  const allSnaps = connectedIds.map((id) => resolveProviderQuotaSnapshot(id, adaptive, topology));
  const validSnaps = allSnaps.filter(
    (snap): snap is ResolvedProviderQuota & { usedPct: number; remainingPct: number } => snap.usedPct !== null
  );

  if (validSnaps.length > 0) {
    const eligibleSnaps = validSnaps.filter((s) => !isProviderQuotaExhausted(s));
    const unknownConnected = connectedIds.filter(
      (id) => !validSnaps.some((s) => s.provider === id)
    );
    if (eligibleSnaps.length === 0) {
      // P0-02: If another connected provider lacks telemetry (unknown), NEVER fall back to an exhausted (>=98%) provider!
      if (unknownConnected.length > 0) {
        const rawFallback = normalizeProviderId(agora?.coolest_provider_id || agora?.coolest_provider || 'codex');
        const cand = rawFallback === 'local' ? 'codex' : rawFallback;
        const chosenProv = unknownConnected.includes(cand) ? cand : unknownConnected[0];
        const name = providerName(chosenProv);
        return {
          provider: chosenProv,
          name,
          unavailable: false,
          weeklyUsedPct: null,
          resetLabel: null,
          source: 'fallback',
          isEstimate: true,
          sourceWordPt: 'estimativa',
          sourceWordEn: 'estimate',
          headlinePt: `${name} é a melhor opção disponível agora. Use em seguida.`,
          headlineEn: `${name} is the best available AI right now. Use it next.`,
        };
      }
      const soonestReset = validSnaps.find((s) => s.resetCountdown || s.resetDayPt);
      const resetTxt = soonestReset?.resetCountdown || soonestReset?.resetDayPt || null;
      return {
        provider: validSnaps[0].provider,
        name: '',
        unavailable: true,
        weeklyUsedPct: 100,
        resetLabel: resetTxt,
        source: 'weekly',
        isEstimate: false,
        sourceWordPt: validSnaps[0].sourceWordPt,
        sourceWordEn: validSnaps[0].sourceWordEn,
        headlinePt: resetTxt
          ? `Todas as IAs conectadas atingiram o limite semanal. Use sua GPU local ($0) até a renovação (${resetTxt}).`
          : 'Todas as IAs conectadas atingiram o limite semanal. Use sua GPU local ($0) até o próximo reset.',
        headlineEn: resetTxt
          ? `All connected AIs are at their weekly limit. Use your local GPU ($0) until reset (${resetTxt}).`
          : 'All connected AIs are at their weekly limit. Use your local GPU ($0) until reset.',
      };
    }

    const pool = eligibleSnaps;
    const backendPrio = adaptive?.weekly_coordinator?.priority_provider;
    const prioSnap =
      typeof backendPrio === 'string'
        ? pool.find(
            (s) => s.provider === backendPrio && s.origin === 'adaptive' && !isProviderQuotaExhausted(s) && s.usedPct < QUOTA_EXHAUSTED_PCT
          )
        : undefined;
    const scoreOf = (s: ResolvedProviderQuota & { usedPct: number; remainingPct: number }) => {
      if (isProviderQuotaExhausted(s)) {
        return -1000;
      }
      const urgency = s.status === 'use_or_lose' && !s.isEstimate ? 200 : 0;
      return s.remainingPct + urgency + (s.isEstimate ? 0 : 35);
    };
    const chosen =
      prioSnap ?? pool.reduce((a, b) => (scoreOf(a) >= scoreOf(b) ? a : b));
    const name = providerName(chosen.provider);
    const resetTxt = chosen.resetCountdown || chosen.resetDayPt || null;
    const isUseOrLose =
      chosen.status === 'use_or_lose' && !chosen.isEstimate && !isProviderQuotaExhausted(chosen) && resetTxt;
    return {
      provider: chosen.provider,
      name,
      unavailable: false,
      weeklyUsedPct: chosen.usedPct,
      resetLabel: resetTxt,
      source: 'weekly',
      isEstimate: chosen.isEstimate,
      sourceWordPt: chosen.sourceWordPt,
      sourceWordEn: chosen.sourceWordEn,
      headlinePt: isUseOrLose
        ? `${name} renova em ${resetTxt} com ${chosen.remainingPct}% livre (${chosen.sourceWordPt}). Use antes de expirar.`
        : `${name} é quem tem mais folga nesta semana (${chosen.sourceWordPt}). Use em seguida.`,
      headlineEn: isUseOrLose
        ? `${name} resets in ${resetTxt} with ${chosen.remainingPct}% left (${chosen.sourceWordEn}). Use it before reset.`
        : `${name} has the most room this week (${chosen.sourceWordEn}). Use it next.`,
    };
  }

  const rawFallback = normalizeProviderId(agora?.coolest_provider_id || agora?.coolest_provider || 'codex');
  const candidate = rawFallback === 'local' ? 'codex' : rawFallback;
  const prov: 'claude' | 'codex' | 'gemini' = connected[candidate]
    ? candidate
    : connected.codex
      ? 'codex'
      : connected.claude
        ? 'claude'
        : 'gemini';
  const name = providerName(prov);
  return {
    provider: prov,
    name,
    unavailable: false,
    weeklyUsedPct: null,
    resetLabel: null,
    source: 'fallback',
    isEstimate: true,
    sourceWordPt: 'estimativa',
    sourceWordEn: 'estimate',
    headlinePt: `${name} está mais livre agora (estimativa). Use em seguida.`,
    headlineEn: `${name} is the least busy right now (estimate). Use it next.`,
  };
}

export interface ReconciledSavings {
  totalSavedUsd: number;
  localGrossUsd: number;
  reviewReworkUsd: number;
  powerUsd: number;
  cliFilterUsd: number;
  shadowAndSharedUsd: number;
  localNetLedgerUsd: number;
  /** M13-06: Minor-unit reconciled values ALREADY scaled to display currency (pass usdToBrl=1 to fmtMoney). */
  displayTotal: number;
  displayLocalGross: number;
  displayReviewRework: number;
  displayPower: number;
  displayCliFilter: number;
  displayShadowAndShared: number;
  isReconciled: boolean;
  windowDays: number;
}

/**
 * M12-03 + M12-04 + M13-05 + M13-06: Single cent-exact, time-windowed reconciled savings selector
 * shared by Now, the Savings drawer, and Health > Costs.
 * - Requires `economics?.window_days === windowDays` before mixing CLI savings into the selected window!
 * - Reconciles integer minor units AFTER FX multiplication so BOTH USD and BRL sum to 0.00 diff!
 * - Preserves honest negative net savings instead of clamping them to 0.
 */
export function savedUsd(
  economics: EconomicsReport | null | undefined,
  adaptive: AdaptiveDashboard | null | undefined,
  windowDays: 7 | 30 = 30,
  currency: string = 'USD',
  usdToBrl: number = 5.8
): ReconciledSavings {
  const fx = currency.toUpperCase() === 'BRL' && Number.isFinite(usdToBrl) && usdToBrl > 0 ? usdToBrl : 1;
  const econMatchesWindow = !economics || economics.window_days === windowDays;
  const cliUsdRaw = econMatchesWindow ? economics?.savings.cli_and_context_savings_usd ?? 0 : 0;
  const cliC = Math.round(cliUsdRaw * 100);
  const cliDispC = Math.round(cliUsdRaw * fx * 100);
  const shUsdRaw = econMatchesWindow ? economics?.savings.shadow_and_shared_savings_usd ?? 0 : 0;
  const shC = Math.round(shUsdRaw * 100);
  const shDispC = Math.round(shUsdRaw * fx * 100);

  const reconcileCents = (grossRaw: number, revRaw: number, pwrRaw: number, netRaw: number, mult: number) => {
    let gC = Math.round(grossRaw * mult * 100);
    let rC = Math.round(revRaw * mult * 100);
    const pC = Math.round(pwrRaw * mult * 100);
    const nC = Math.round(netRaw * mult * 100);
    const diff = nC - (gC - rC - pC);
    if (diff !== 0) {
      if (gC >= rC && gC + diff >= 0) {
        gC += diff;
      } else if (rC - diff >= 0) {
        rC -= diff;
      } else {
        gC += diff;
      }
    }
    return { gC, rC, pC, nC };
  };

  // M13-05: Never fall back to lifetime `summary_totals` when a specific 7d/30d window slice is missing!
  const totals =
    windowDays === 7 ? adaptive?.summary_totals_7d : adaptive?.summary_totals_30d;

  if (totals) {
    const u = reconcileCents(
      totals.total_gross_usd,
      totals.total_review_rework_usd,
      totals.total_energy_usd,
      totals.total_net_roi_usd,
      1
    );
    const d = reconcileCents(
      totals.total_gross_usd,
      totals.total_review_rework_usd,
      totals.total_energy_usd,
      totals.total_net_roi_usd,
      fx
    );
    return {
      totalSavedUsd: (u.nC + cliC + shC) / 100,
      localGrossUsd: u.gC / 100,
      reviewReworkUsd: u.rC / 100,
      powerUsd: u.pC / 100,
      cliFilterUsd: cliC / 100,
      shadowAndSharedUsd: shC / 100,
      localNetLedgerUsd: u.nC / 100,
      displayTotal: (d.nC + cliDispC + shDispC) / 100,
      displayLocalGross: d.gC / 100,
      displayReviewRework: d.rC / 100,
      displayPower: d.pC / 100,
      displayCliFilter: cliDispC / 100,
      displayShadowAndShared: shDispC / 100,
      isReconciled: true,
      windowDays,
    };
  }
  const grossUsdRaw = econMatchesWindow ? economics?.savings.local_gpu_savings_usd ?? 0 : 0;
  const pwrUsdRaw = econMatchesWindow ? economics?.savings.local_gpu_power_usd ?? 0 : 0;
  const grossC = Math.round(grossUsdRaw * 100);
  const pwrC = Math.round(pwrUsdRaw * 100);
  const netLocalC = grossC - pwrC;
  const grossDC = Math.round(grossUsdRaw * fx * 100);
  const pwrDC = Math.round(pwrUsdRaw * fx * 100);
  const netLocalDC = grossDC - pwrDC;
  return {
    totalSavedUsd: (netLocalC + cliC + shC) / 100,
    localGrossUsd: grossC / 100,
    reviewReworkUsd: 0,
    powerUsd: pwrC / 100,
    cliFilterUsd: cliC / 100,
    shadowAndSharedUsd: shC / 100,
    localNetLedgerUsd: netLocalC / 100,
    displayTotal: (netLocalDC + cliDispC + shDispC) / 100,
    displayLocalGross: grossDC / 100,
    displayReviewRework: 0,
    displayPower: pwrDC / 100,
    displayCliFilter: cliDispC / 100,
    displayShadowAndShared: shDispC / 100,
    isReconciled: false,
    windowDays,
  };
}

export interface NeedCard {
  id: string;
  rank: number;
  tone: 'need' | 'fail' | 'plain';
  urgent: boolean;
  projectKey: string | null;
  kicker: string;
  title: string;
  actionLabel: string;
  actionKind: 'summary' | 'review' | 'protect' | 'coordinate' | 'handoff';
  project?: ProjectPulse;
  blocker?: AgoraBlocker;
  targetProvider?: 'claude' | 'codex' | 'gemini';
  sourceProvider?: 'claude' | 'codex' | 'gemini';
  sourceSessionId?: string;
  detailPaths?: string;
  filesPreview?: string[];
  gitStatusUnavailable?: boolean;
  coordinationRecorded?: boolean;
  partialLeaseCoverage?: boolean;
}

/**
 * Builds ranked, plain-language Needs cards with ZERO file paths, ZERO lowercase provider IDs,
 * and ZERO `(s)` pseudo-plurals (Blueprint §3.3 + Critic §2.3).
 */
/**
 * Quota-aware target provider picker: ranks connected providers by remaining weekly headroom,
 * never preferring an exhausted (>= 98% measured/synced) provider when another connected AI has room.
 */
export function pickBestAvailableProvider(
  exclude: 'claude' | 'codex' | 'gemini' | null,
  setup: SetupStatus | null | undefined,
  topology: LiveTopologySnapshot | null | undefined,
  adaptive: AdaptiveDashboard | null | undefined,
  preferred?: 'claude' | 'codex' | 'gemini' | null
): {
  provider: 'claude' | 'codex' | 'gemini' | 'any';
  isFreshSameProvider: boolean;
  allExhausted: boolean;
} {
  const connected: Array<'claude' | 'codex' | 'gemini'> = (
    ['claude', 'codex', 'gemini'] as const
  ).filter((prov) =>
    !setup
      ? true
      : prov === 'claude'
        ? setup.claude_connected
        : prov === 'codex'
          ? setup.codex_connected
          : setup.gemini_connected
  );
  if (connected.length === 0) {
    return { provider: 'any', isFreshSameProvider: false, allExhausted: false };
  }

  const scored = connected.map((prov) => {
    const snap = resolveProviderQuotaSnapshot(prov, adaptive, topology);
    const exhausted = isProviderQuotaExhausted(snap);
    const room = snap.usedPct !== null ? Math.max(0, 100 - snap.usedPct) : 50;
    return { prov, exhausted, room, isPreferred: preferred === prov };
  });

  const othersAvailable = scored
    .filter((s) => s.prov !== exclude && !s.exhausted)
    .sort((a, b) => Number(b.isPreferred) - Number(a.isPreferred) || b.room - a.room);
  if (othersAvailable.length > 0) {
    return { provider: othersAvailable[0].prov, isFreshSameProvider: false, allExhausted: false };
  }

  // If all OTHER connected AIs are exhausted, check whether `exclude` itself still has room (start a fresh session!)
  if (exclude) {
    const selfEntry = scored.find((s) => s.prov === exclude && !s.exhausted);
    if (selfEntry) {
      return { provider: selfEntry.prov, isFreshSameProvider: true, allExhausted: false };
    }
  }

  // UX-C1 P0-02: Every connected provider is exhausted (>= 98%) — NEVER return an exhausted provider!
  return {
    provider: 'any',
    isFreshSameProvider: false,
    allExhausted: true,
  };
}

export function buildNeeds(
  agora: AgoraSnapshot | null | undefined,
  topology: LiveTopologySnapshot | null | undefined,
  nextRec: NextAiRecommendation,
  locale: Locale,
  adaptive?: AdaptiveDashboard | null,
  setup?: SetupStatus | null
): {
  all: NeedCard[];
  urgent: NeedCard[];
  suggestions: NeedCard[];
  top: NeedCard[];
  overflowCount: number;
  urgentCount: number;
} {
  if (!agora) {
    return { all: [], urgent: [], suggestions: [], top: [], overflowCount: 0, urgentCount: 0 };
  }
  const t = (pt: string, en: string) => (locale === 'en' ? en : pt);
  const byKey = new Map<string, ProjectPulse>();
  const byName = new Map<string, ProjectPulse>();
  for (const p of agora.projects) {
    if (p.project_key) byKey.set(p.project_key, p);
    byName.set(p.project.toLowerCase(), p);
  }
  const findProj = (b: AgoraBlocker): ProjectPulse | undefined =>
    (b.project_key ? byKey.get(b.project_key) : undefined) || byName.get(b.project.toLowerCase());

  const cards: NeedCard[] = [];
  const seen = new Set<string>();

  for (const b of agora.blockers) {
    const p = findProj(b);
    const pKey = p?.project_key ?? b.project_key ?? null;
    const rawProjName = p?.project ?? b.project;
    const pName = rawProjName === 'Sessões gerais' ? t('Sessões gerais', 'General sessions') : rawProjName;

    if (b.kind === 'needs_you') {
      const waitLane = p?.provider_lanes?.find(
        (l) => l.provider !== 'local' && l.state === 'attention' && l.status_pt.startsWith('Aguardando')
      );
      const waitSession = p?.sessions.find((s) => s.state === 'needs_attention') ?? p?.sessions[0];
      const aiLabel = waitLane
        ? providerName(waitLane.provider, locale)
        : waitSession
          ? providerName(waitSession.provider, locale)
          : t('Uma IA', 'An AI');
      const id = `needs_you:${pKey || pName}`;
      if (seen.has(id)) continue;
      seen.add(id);
      // P1-06: Only claim "waiting for your reply" when the blocker detail explicitly describes a pending answer/prompt
      // and NOT an obese/heavy-context session that merely shares the backend's attention bucket!
      const rawDetail = `${b.detail_pt || ''} ${b.detail_en || ''}`.trim();
      const isHeavyContextReason =
        Boolean(waitSession?.obese) ||
        /obesa|longa|contexto|tokens|heavy|bloat|stuck|erro|error|loop/i.test(
          `${rawDetail} ${waitSession?.state_reason || ''}`
        );
      const isReplyWait =
        !isHeavyContextReason &&
        /pergunta|question|esperando sua resposta|waiting for your (?:reply|answer|input)|aguardando sua resposta/i.test(
          rawDetail
        );
      cards.push({
        id,
        rank: 1,
        tone: 'need',
        urgent: true,
        projectKey: pKey,
        kicker: pName,
        title: isReplyWait
          ? t(
              `${aiLabel} está esperando sua resposta em ${pName}.`,
              `${aiLabel} is waiting for your reply in ${pName}.`
            )
          : t(
              `${aiLabel} precisa de atenção em ${pName}.`,
              `${aiLabel} needs your attention in ${pName}.`
            ),
        actionLabel: t('Ver sessão', 'Inspect session'),
        actionKind: 'summary',
        project: p,
        blocker: b,
        detailPaths: locale === 'en' ? b.detail_en || b.detail_pt : b.detail_pt,
      });
    } else if (b.kind === 'collision') {
      const activeAis = (p?.provider_lanes ?? []).filter(
        (l) => l.provider !== 'local' && l.state !== 'none' && l.state !== 'review' && l.session_count > 0
      );
      const id = `collision:${pKey || pName}`;
      if (seen.has(id)) continue;
      seen.add(id);
      const hasUnknownGit = Boolean(b.git_status_unavailable);
      const hasCoord = Boolean(b.coordination_recorded);
      const hasPartialLeases = Boolean(b.partial_lease_coverage);
      if (activeAis.length >= 2) {
        const aName = providerName(activeAis[0].provider, locale);
        const bName = providerName(activeAis[1].provider, locale);
        const title = hasUnknownGit
          ? hasCoord
            ? t(
                `${aName} e ${bName} em ${pName}: status do Git indisponível (coordenação registrada).`,
                `${aName} and ${bName} in ${pName}: Git status unavailable (coordination recorded).`
              )
            : t(
                `${aName} e ${bName} em ${pName}: status do Git indisponível — verifique conflitos.`,
                `${aName} and ${bName} in ${pName}: Git status unavailable — verify concurrent edits.`
              )
          : hasPartialLeases
            ? t(
                `${aName} e ${bName} em ${pName}: cobertura de travas de arquivo incompleta.`,
                `${aName} and ${bName} in ${pName}: file lease coverage is incomplete.`
              )
            : t(
                `${aName} e ${bName} estão editando ${pName} sem travas de arquivo.`,
                `${aName} and ${bName} are editing ${pName} without file leases.`
              );
        cards.push({
          id,
          rank: 2,
          tone: 'need',
          urgent: true,
          projectKey: pKey,
          kicker: pName,
          title,
          actionLabel: t('Coordenar no Fluxo', 'Coordinate in Flow'),
          actionKind: 'coordinate',
          project: p,
          blocker: b,
          detailPaths: locale === 'en' ? b.detail_en || b.detail_pt : b.detail_pt,
          filesPreview: Array.isArray(b.files_preview) ? b.files_preview : [],
          gitStatusUnavailable: hasUnknownGit,
          coordinationRecorded: hasCoord,
          partialLeaseCoverage: hasPartialLeases,
        });
      } else {
        const lone = activeAis[0];
        const aiLabel = lone ? providerName(lone.provider, locale) : 'Claude';
        const cnt = lone?.session_count ?? Math.max(2, p?.sessions.length ?? 2);
        cards.push({
          id,
          rank: hasUnknownGit ? 2 : 6,
          tone: hasUnknownGit ? 'need' : 'plain',
          urgent: hasUnknownGit,
          projectKey: pKey,
          kicker: pName,
          title: hasUnknownGit
            ? hasCoord
              ? t(
                  `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'pt')} de ${aiLabel} em ${pName}: Git indisponível (coordenação registrada).`,
                  `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'en')} of ${aiLabel} in ${pName}: Git status unavailable (coordination recorded).`
                )
              : t(
                  `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'pt')} de ${aiLabel} em ${pName}: Git indisponível.`,
                  `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'en')} of ${aiLabel} in ${pName}: Git status unavailable.`
                )
            : hasPartialLeases
              ? t(
                  `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'pt')} de ${aiLabel} em ${pName}: cobertura de travas incompleta.`,
                  `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'en')} of ${aiLabel} in ${pName}: file lease coverage is incomplete.`
                )
              : t(
                  `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'pt')} de ${aiLabel} estão editando ${pName} sem travas de arquivo.`,
                  `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'en')} of ${aiLabel} are editing ${pName} without file leases.`
                ),
          actionLabel: hasUnknownGit
            ? t('Coordenar no Fluxo', 'Coordinate in Flow')
            : t('Ver sessões', 'See sessions'),
          actionKind: hasUnknownGit ? 'coordinate' : 'summary',
          project: p,
          blocker: b,
          detailPaths: locale === 'en' ? b.detail_en || b.detail_pt : b.detail_pt,
          filesPreview: Array.isArray(b.files_preview) ? b.files_preview : [],
          gitStatusUnavailable: hasUnknownGit,
          coordinationRecorded: hasCoord,
          partialLeaseCoverage: hasPartialLeases,
        });
      }
    } else if (b.kind === 'review') {
      const rev = p?.latest_review;
      const isBlocker = rev?.verdict === 'blocker';
      const id = `review:${pKey || pName}`;
      if (seen.has(id)) continue;
      seen.add(id);
      cards.push({
        id,
        rank: 3,
        tone: isBlocker ? 'fail' : 'need',
        urgent: true,
        projectKey: pKey,
        kicker: pName,
        title: isBlocker
          ? t(`A revisão encontrou um problema em ${pName}.`, `The review found a problem in ${pName}.`)
          : t(
              `${pName} tem uma revisão esperando sua decisão.`,
              `${pName} has a review waiting for your decision.`
            ),
        actionLabel: t('Ver revisão', 'See review'),
        actionKind: 'review',
        project: p,
        blocker: b,
        detailPaths: locale === 'en' ? b.detail_en || b.detail_pt : b.detail_pt,
      });
    }
  }

  // Rank 4: Weekly use >= 90% on an AI currently working (ONLY when measured or user-synced — NEVER on uncalibrated estimates!)
  // M15-09 + M16-05 + C16-CL-M01 + M17-03: Centralized finite-pct + bound-provenance resolver!
  if (!nextRec.unavailable) {
    for (const pn of topology?.providers ?? []) {
      if (pn.provider !== 'claude' && pn.provider !== 'codex' && pn.provider !== 'gemini') continue;
      const snap = resolveProviderQuotaSnapshot(pn.provider, adaptive, topology);
      if (snap.isEstimate || snap.usedPct === null) continue;
      const pct = snap.usedPct;
      if (pct >= 90 && pn.active_count > 0 && pn.provider !== nextRec.provider) {
        const aiLabel = providerName(pn.provider, locale);
        const id = `quota:${pn.provider}`;
        if (seen.has(id)) continue;
        seen.add(id);
        const resetTxt = snap.resetCountdown || snap.resetDayPt || t('esta semana', 'this week');
        const srcWord = locale === 'en' ? snap.sourceWordEn : snap.sourceWordPt;
        // P1-07: Match exact topology session ID or canonical repo_path BEFORE falling back to display name.
        // Preserve POSIX case sensitivity (only fold Windows paths) and NEVER cross-bind ambiguous duplicate display names!
        const leadTopoSess = pn.sessions?.[0];
        const normRepo = (r: string | null | undefined) => {
          const rawPath = (r || '').trim();
          if (!rawPath) return '';
          // Only fold drive-letter (`C:\` / `C:/`), UNC (`\\server\share`), or Win32 extended (`//?/`) paths.
          // POSIX paths preserve exact case AND literal backslashes (e.g. `/srv/Alpha\Repo` !== `/srv/alpha/repo`).
          const isWindowsPath =
            /^[A-Za-z]:[\\/]/.test(rawPath) ||
            /^\\\\/.test(rawPath) ||
            /^\/\/\?\//.test(rawPath);
          if (isWindowsPath) {
            return rawPath.replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
          }
          return rawPath.replace(/\/+$/, '');
        };
        const leadRepo = normRepo(leadTopoSess?.repo_path);
        const targetName = (pn.current_project || '').toLowerCase();
        const nameMatches = targetName
          ? agora.projects.filter((p) => p.project.toLowerCase() === targetName)
          : [];
        const uniqueByName = nameMatches.length === 1 ? nameMatches[0] : undefined;
        const matchedProj =
          (leadTopoSess?.id
            ? agora.projects.find((p) => p.sessions.some((s) => s.id === leadTopoSess.id))
            : undefined) ??
          (leadRepo
            ? agora.projects.find((p) => normRepo(p.repo_path) === leadRepo)
            : undefined) ??
          uniqueByName;
        const matchedProvSessions = (matchedProj?.sessions ?? []).filter(
          (s) => normalizeProviderId(s.provider) === pn.provider
        );
        const exactTopoMatch = leadTopoSess?.id
          ? matchedProvSessions.find((s) => s.id === leadTopoSess.id)
          : undefined;
        const matchedProvHeaviest =
          exactTopoMatch ??
          matchedProvSessions.reduce<typeof matchedProvSessions[number] | undefined>(
            (best, cur) => (!best || (cur.billable_tokens ?? 0) > (best.billable_tokens ?? 0) ? cur : best),
            undefined
          );
        cards.push({
          id,
          rank: 4,
          tone: 'plain',
          urgent: false,
          projectKey: matchedProj?.project_key ?? null,
          kicker: aiLabel,
          title: t(
            `${aiLabel} já usou ${pct}% da semana (${srcWord}). Renova em ${resetTxt}.`,
            `${aiLabel} has used ${pct}% of this week (${srcWord}). Resets in ${resetTxt}.`
          ),
          actionLabel: t(`Passar para ${nextRec.name}…`, `Hand off to ${nextRec.name}…`),
          actionKind: 'handoff',
          project: matchedProj,
          sourceProvider: pn.provider,
          targetProvider: nextRec.provider,
          sourceSessionId: matchedProvHeaviest?.id ?? leadTopoSess?.id,
        });
      }
    }
  }

  // Rank 5: Long conversation (obese session or >= 200k tokens) — quota-aware AND bound to the actual heaviest session!
  if (!nextRec.unavailable) {
    for (const p of agora.projects) {
      if (p.has_obese_session || (p.peak_session_tokens ?? 0) >= 200_000) {
        const id = `long:${p.project_key ?? p.project}`;
        if (seen.has(id)) continue;
        seen.add(id);
        // P1-07: Derive source provider & session ID from the ACTUAL heaviest/obese session!
        const nonLocalSessions = (p.sessions ?? []).filter((s) => normalizeProviderId(s.provider) !== 'local');
        const heaviest = nonLocalSessions.reduce<typeof nonLocalSessions[number] | undefined>(
          (best, cur) => {
            if (!best) return cur;
            if (Boolean(cur.obese) !== Boolean(best.obese)) return cur.obese ? cur : best;
            return (cur.billable_tokens ?? 0) > (best.billable_tokens ?? 0) ? cur : best;
          },
          undefined
        );
        const fallbackLane = p.provider_lanes?.find((l) => l.provider !== 'local' && l.session_count > 0);
        const rawSrc = normalizeProviderId(heaviest?.provider ?? fallbackLane?.provider ?? 'claude');
        const srcProv: 'claude' | 'codex' | 'gemini' = rawSrc === 'local' ? 'claude' : rawSrc;
        const aiLabel = providerName(srcProv, locale);
        const pDisplay = p.project === 'Sessões gerais' ? t('Sessões gerais', 'General sessions') : p.project;
        const pick = pickBestAvailableProvider(srcProv, setup, topology, adaptive, nextRec.provider);
        // Never advertise an exhausted provider when all providers are exhausted
        if (pick.allExhausted || pick.provider === 'any') continue;
        const targetProv: 'claude' | 'codex' | 'gemini' = pick.provider;
        const actionLabel = pick.isFreshSameProvider
          ? t(
              `Nova sessão em ${providerName(targetProv, locale)}…`,
              `Start fresh on ${providerName(targetProv, locale)}…`
            )
          : t(
              `Passar para ${providerName(targetProv, locale)}…`,
              `Hand off to ${providerName(targetProv, locale)}…`
            );
        cards.push({
          id,
          rank: 5,
          tone: 'plain',
          urgent: false,
          projectKey: p.project_key ?? null,
          kicker: pDisplay,
          title: t(
            `A conversa de ${aiLabel} em ${pDisplay} está ficando longa.`,
            `${aiLabel}'s conversation in ${pDisplay} is getting long.`
          ),
          actionLabel,
          actionKind: 'handoff',
          project: p,
          sourceProvider: srcProv,
          targetProvider: targetProv,
          sourceSessionId: heaviest?.id,
        });
      }
    }
  }

  cards.sort((a, b) => a.rank - b.rank || a.kicker.localeCompare(b.kicker));
  const urgent = cards.filter((c) => c.urgent);
  const suggestions = cards.filter((c) => !c.urgent);
  const urgentCount = urgent.length;
  const top = urgent.length > 0 ? urgent.slice(0, 3) : [];
  return {
    all: cards,
    urgent,
    suggestions,
    top,
    overflowCount: Math.max(0, urgent.length - top.length) + suggestions.length,
    urgentCount,
  };
}

/** Lane summary for the Projects × AIs board (Blueprint §3.4: one dot, one word; fill ONLY for need/fail). */
export function laneView(
  lane: ProviderLanePulse | undefined,
  p: ProjectPulse,
  locale: Locale
): { tone: Tone; label: string } {
  if (!lane || lane.state === 'none') return { tone: 'empty', label: '' };
  const t = (pt: string, en: string) => (locale === 'en' ? en : pt);
  const n = lane.session_count;
  const times = n > 1 ? ` ×${n}` : '';
  if (lane.state === 'working') {
    return { tone: 'live', label: t('Trabalhando', 'Working') + times };
  }
  if (lane.state === 'review') {
    return { tone: 'need', label: t('Revisão pronta', 'Review ready') };
  }
  if (lane.state === 'attention') {
    const provSessions = (p.sessions ?? []).filter((s) => normalizeProviderId(s.provider) === lane.provider);
    const hasHeavyOnly =
      provSessions.length > 0 &&
      provSessions.some((s) => s.state === 'needs_attention') &&
      provSessions.filter((s) => s.state === 'needs_attention').every((s) => Boolean(s.obese));
    if (lane.status_pt.startsWith('Aguardando') && !hasHeavyOnly) {
      return { tone: 'need', label: t('Esperando você', 'Waiting on you') };
    }
    if (lane.status_pt.startsWith('Atenção') || hasHeavyOnly) {
      return { tone: 'need', label: t('Atenção', 'Attention') };
    }
    const aisHere = (p.provider_lanes ?? []).filter(
      (l) => l.provider !== 'local' && l.state !== 'none' && l.state !== 'review'
    ).length;
    return aisHere > 1
      ? { tone: 'need', label: t('Conflito', 'Conflict') }
      : {
          tone: 'tip',
          label: tn(Math.max(1, n), ['sessão', 'sessões'], ['session', 'sessions'], locale),
        };
  }
  if (lane.state === 'idle') {
    return lane.provider === 'local'
      ? {
          tone: 'quiet',
          label: tn(Math.max(1, n), ['entrega', 'entregas'], ['done', 'done'], locale),
        }
      : { tone: 'quiet', label: t('Livre', 'Idle') };
  }
  return { tone: 'empty', label: '' };
}

export type VerifyStrengthKind = 'tests' | 'build' | 'lint' | 'whitespace' | 'custom' | 'none';

/**
 * Codex M11-05 + M12-06 + M13-04 + M14-04 + C14-L-06: Conservative shell-safe verification classifier.
 * - Quote- and backtick-aware splitting (`echo "a; pytest"` stays `custom`).
 * - Preserves case for `-V` (version) vs `-v` (verbose `pytest -v` stays `tests`!).
 * - Downgrades pipelines (`pytest | cat`), fallback masking (`pytest || npm run build`, `pytest || true`),
 *   unconditional `;` trailing commands (`pytest; true`), and guarded non-executing commands (`false && pytest`).
 */
function splitShellCommands(raw: string): {
  tokens: Array<{ seg: string; opBefore: string | null }>;
  unclosedQuote: boolean;
} {
  const out: Array<{ seg: string; opBefore: string | null }> = [];
  let cur = '';
  let quote: '"' | "'" | '`' | null = null;
  let opBefore: string | null = null;
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i];
    if (quote) {
      if (ch === '\\' && quote !== "'" && i + 1 < raw.length) {
        cur += ch + raw[++i];
        continue;
      }
      if (ch === quote) quote = null;
      cur += ch;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === '`') {
      quote = ch;
      cur += ch;
      continue;
    }
    if (ch === '\\' && i + 1 < raw.length) {
      cur += ch + raw[++i];
      continue;
    }
    const two = raw.slice(i, i + 2);
    if (two === '&&' || two === '||') {
      // L17-02: Always emit segment (even empty) so malformed/incomplete chains like `&& pytest` or `pytest && && jest` reject!
      out.push({ seg: cur.trim(), opBefore });
      cur = '';
      opBefore = two;
      i++;
      continue;
    }
    if (ch === ';' || ch === '|' || ch === '&') {
      out.push({ seg: cur.trim(), opBefore });
      cur = '';
      opBefore = ch;
      continue;
    }
    cur += ch;
  }
  // M16-04 + L17-02: Preserve trailing operators (e.g. `pytest &`, `pytest &&`) as empty trailing segment!
  if (cur.trim() || opBefore) out.push({ seg: cur.trim(), opBefore });
  return { tokens: out, unclosedQuote: quote !== null };
}

/// L17-02: Splits a single command segment into whitespace-delimited tokens, unquoting outer quotes
/// on individual flags/args (e.g. `jest '--listTests=true'` -> `['jest', '--listTests=true']`)!
function tokenizeShellArgs(seg: string): string[] {
  const args: string[] = [];
  let cur = '';
  let quote: '"' | "'" | null = null;
  for (let i = 0; i < seg.length; i++) {
    const ch = seg[i];
    if (quote) {
      if (ch === '\\' && quote === '"' && i + 1 < seg.length) {
        cur += seg[++i];
        continue;
      }
      if (ch === quote) {
        quote = null;
        continue;
      }
      cur += ch;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      continue;
    }
    if (ch === '\\' && i + 1 < seg.length) {
      cur += seg[++i];
      continue;
    }
    if (/\s/.test(ch)) {
      if (cur.length > 0) {
        args.push(cur);
        cur = '';
      }
      continue;
    }
    cur += ch;
  }
  if (cur.length > 0) args.push(cur);
  return args;
}

function isShortCircuitControlNoop(seg: string): boolean {
  const s = seg
    .trim()
    .toLowerCase()
    .replace(/^(?:env\s+)?(?:[a-z_][a-z0-9_]*=\S+\s+)*/i, '');
  // M15-08: Reject `false`, `exit`, `exit 0`, `exit N`, `return` which can skip or mask subsequent `&&` commands!
  return /^(?:false\b|exit(?:\s+\d+)?(?:\s|$)|return(?:\s+\d+)?(?:\s|$))/.test(s);
}

function classifySingleVerifySegment(seg: string): VerifyStrengthKind {
  const trimmed = seg
    .trim()
    .replace(/^(?:env\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*/, '');
  const s = trimmed.toLowerCase();
  if (!s) return 'none';
  if (/^(?:echo|printf|true|false|:|exit|return|cd|pwd|ls|dir|type|cat)\b/.test(s)) return 'custom';
  // Preserve case for `-V` (version) so verbose `pytest -v` still counts as `'tests'`;
  // M15-08 + M16-04 + L17-02: normalize quoted individual flags (e.g. `jest '--listTests=true'`) and reject dry-run/list flags!
  const argTokens = tokenizeShellArgs(trimmed);
  if (
    argTokens.some((tok) =>
      /^(?:--help|-h|--version|-V|--dry-run|--list|--listTests|--list-tests|--collect-only|--co)(?:=.*)?$/.test(tok)
    )
  ) {
    return 'custom';
  }
  if (/^git\s+diff\b.*--check\b/.test(s)) return 'whitespace';
  if (/^cargo\s+test\b/.test(s)) {
    if (argTokens.some((tok) => /^(?:--no-run|--list)(?:=.*)?$/i.test(tok))) return 'build';
    return 'tests';
  }
  if (
    /^(?:(?:npx|pnpm|yarn|bun)\s+(?:run\s+)?)?(?:vitest|jest|playwright)\b/.test(s) ||
    /^(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?test(?:\b|:)/.test(s) ||
    /^(?:(?:python3?|py|uv\s+run)\s+(?:-m\s+)?)?pytest\b/.test(s) ||
    /^(?:go\s+test|node\s+--test|phpunit|rspec|dotnet\s+test)\b/.test(s)
  ) {
    return 'tests';
  }
  if (
    /^(?:cargo\s+(?:build|check)|(?:npx\s+)?tsc|vite\s+build|(?:npm|pnpm|yarn|bun)\s+run\s+(?:build|typecheck)|next\s+build|webpack|go\s+build)\b/.test(
      s
    )
  ) {
    return 'build';
  }
  if (
    /^(?:(?:npx|pnpm|yarn|bun)\s+)?(?:eslint|prettier|biome|stylelint|ruff|flake8|mypy)\b/.test(s) ||
    /^(?:cargo\s+clippy|node\s+--check)\b/.test(s)
  ) {
    return 'lint';
  }
  return 'custom';
}

export function verifyStrength(verifyCmd: string | null | undefined): VerifyStrengthKind {
  const raw = (verifyCmd || '').trim();
  if (!raw) return 'none';
  // M15-08: Reject subshell/background/redirection control constructs (`&`, `|`, `||`, `;`, newlines)
  if (/[\r\n]/.test(raw)) return 'custom';
  const { tokens, unclosedQuote } = splitShellCommands(raw);
  // L17-02: Reject unclosed quotes AND incomplete/empty command chains (`pytest &&`, `&& pytest`, `pytest && && jest`)!
  if (unclosedQuote || tokens.length === 0 || tokens.some((tok) => !tok.seg)) {
    return 'custom';
  }
  if (
    tokens.some(
      (tok) => tok.opBefore === '|' || tok.opBefore === '||' || tok.opBefore === ';' || tok.opBefore === '&'
    )
  ) {
    return 'custom';
  }
  if (tokens.some((tok) => isShortCircuitControlNoop(tok.seg))) {
    return 'custom';
  }
  const rank: Record<VerifyStrengthKind, number> = {
    tests: 5,
    build: 4,
    lint: 3,
    whitespace: 2,
    custom: 1,
    none: 0,
  };
  let best: VerifyStrengthKind = 'none';
  for (const { seg } of tokens) {
    const kind = classifySingleVerifySegment(seg);
    if (rank[kind] > rank[best]) best = kind;
  }
  return best;
}

export interface RunVerdictInfo {
  title: string;
  listLabel: string;
  sub: string | null;
  tone: 'ok' | 'live' | 'need' | 'fail' | 'quiet';
  action: 'apply' | 'send' | 'none';
  actionTarget: string;
  actionTargetId: 'claude' | 'codex' | 'gemini' | null;
  sendDisabledReason: string | null;
  strength: VerifyStrengthKind;
}

function mapKnownReason(raw: string | null | undefined, locale: Locale): string | null {
  if (!raw || !raw.trim()) return null;
  const s = raw.trim();
  if (locale === 'pt') {
    if (/worktree/i.test(s)) return 'A cópia isolada não estava disponível.';
    return s;
  }
  if (/timeout|tempo limite|timed out/i.test(s)) return 'The run timed out before finishing.';
  if (/verify_cmd|verifica[cç][aã]o falhou|test.*fail/i.test(s)) return 'The verification command failed.';
  if (/toctou|modificado ap[oó]s/i.test(s)) return 'Files changed after the check ran.';
  if (/worktree/i.test(s)) return 'The isolated copy was unavailable.';
  if (/nenhuma altera[cç][aã]o|no changes|empty/i.test(s)) return 'No file changes were produced.';
  if (/sem resposta|conex[aã]o|connection|ollama/i.test(s)) return 'Could not reach the local model.';
  return null;
}

/**
 * Shared verdict selector for BOTH Runs list AND Run Drawer (Blueprint §4.3 + Critic §2.2 + Codex M11-05).
 * Green tone ONLY when Tests or Build passed; in-place runs never show fingerprint language.
 */
export function runVerdict(
  wo: WorkOrder,
  locale: Locale,
  quotaCtx?: {
    topology?: LiveTopologySnapshot | null;
    adaptive?: AdaptiveDashboard | null;
    setup?: SetupStatus | null;
  }
): RunVerdictInfo {
  const t = (pt: string, en: string) => (locale === 'en' ? en : pt);
  const strength = verifyStrength(wo.verify_cmd);
  const rawTarget = normalizeProviderId(wo.escalate_to || wo.requested_by || 'codex');
  const preferredTarget: 'claude' | 'codex' | 'gemini' = rawTarget === 'local' ? 'codex' : rawTarget;
  let targetId: 'claude' | 'codex' | 'gemini' | null = preferredTarget;
  let sendDisabledReason: string | null = null;
  if (quotaCtx?.setup || quotaCtx?.topology || quotaCtx?.adaptive) {
    const isConnected = (p: 'claude' | 'codex' | 'gemini') =>
      !quotaCtx.setup
        ? true
        : p === 'claude'
          ? quotaCtx.setup.claude_connected
          : p === 'codex'
            ? quotaCtx.setup.codex_connected
            : quotaCtx.setup.gemini_connected;
    const prefSnap = resolveProviderQuotaSnapshot(preferredTarget, quotaCtx.adaptive, quotaCtx.topology);
    const prefEligible = isConnected(preferredTarget) && !isProviderQuotaExhausted(prefSnap);
    if (!prefEligible) {
      const pick = pickBestAvailableProvider(null, quotaCtx.setup, quotaCtx.topology, quotaCtx.adaptive, preferredTarget);
      if (pick.provider !== 'any' && !pick.allExhausted) {
        targetId = pick.provider;
      } else {
        targetId = null;
        sendDisabledReason = pick.allExhausted
          ? t(
              'Todas as IAs conectadas atingiram o limite semanal.',
              'All connected AIs are at their weekly limit.'
            )
          : t('Nenhuma IA conectada para receber este envio.', 'No connected AI available to send this run.');
      }
    }
  }
  const sendTarget = targetId ? providerName(targetId, locale) : '';
  const sendAction: 'send' | 'none' = targetId ? 'send' : 'none';
  const mappedSub = mapKnownReason(wo.error, locale);

  if (wo.status === 'queued') {
    return {
      title: t('Aguardando a vez.', 'Waiting its turn.'),
      listLabel: t('Na fila', 'Queued'),
      sub: null,
      tone: 'quiet',
      action: 'none',
      actionTarget: sendTarget,
      actionTargetId: targetId,
      sendDisabledReason,
      strength,
    };
  }
  if (wo.status === 'running') {
    return {
      title: t(
        `Trabalhando: passo ${wo.steps_taken} de ${wo.max_steps}.`,
        `Working: step ${wo.steps_taken} of ${wo.max_steps}.`
      ),
      listLabel: t('Trabalhando', 'Working'),
      sub: null,
      tone: 'live',
      action: 'none',
      actionTarget: sendTarget,
      actionTargetId: targetId,
      sendDisabledReason,
      strength,
    };
  }
  if (wo.status === 'applied') {
    return {
      title: t('Aplicado ao seu projeto.', 'Applied to your project.'),
      listLabel: t('Aplicado', 'Applied'),
      sub: null,
      tone: 'ok',
      action: 'none',
      actionTarget: sendTarget,
      actionTargetId: targetId,
      sendDisabledReason,
      strength,
    };
  }
  if (wo.status === 'succeeded') {
    if (wo.verify_passed === false) {
      return {
        title: t('Terminou, mas a conferência falhou.', 'Finished, but the check failed.'),
        listLabel: t('Conferência falhou', 'Check failed'),
        sub: mappedSub,
        tone: 'fail',
        action: sendAction,
        actionTarget: sendTarget,
        actionTargetId: targetId,
        sendDisabledReason,
        strength,
      };
    }
    if (wo.verify_passed !== true) {
      return {
        title: t('Terminou, mas ninguém conferiu.', 'Finished, but nobody checked it.'),
        listLabel: t('Sem conferência', 'Unverified'),
        sub: mappedSub,
        tone: 'need',
        action: sendAction,
        actionTarget: sendTarget,
        actionTargetId: targetId,
        sendDisabledReason,
        strength,
      };
    }

    const strengthLabel = {
      tests: t('Testes passaram', 'Tests passed'),
      build: t('Build passou', 'Build passed'),
      lint: t('Lint passou', 'Lint passed'),
      whitespace: t('Checagem de formatação passou', 'Whitespace check passed'),
      custom: t('Conferência passou', 'Check passed'),
      none: t('Conferência passou', 'Check passed'),
    }[strength];
    const strongOk = strength === 'tests' || strength === 'build';

    if (!wo.use_worktree || !wo.worktree_path) {
      return {
        title: t(
          `${strengthLabel}. As mudanças já estão nos seus arquivos.`,
          `${strengthLabel}. The changes are already in your files.`
        ),
        listLabel: strength === 'whitespace' ? t('Formatação conferida', 'Whitespace checked') : t('Conferido no local', 'Verified in place'),
        sub: null,
        tone: strongOk ? 'ok' : 'quiet',
        action: 'none',
        actionTarget: sendTarget,
        actionTargetId: targetId,
        sendDisabledReason,
        strength,
      };
    }

    if (wo.verified_patch_sha256) {
      return {
        title: t(`${strengthLabel}. Pronto para aplicar.`, `${strengthLabel}. Ready to apply.`),
        listLabel:
          strength === 'tests'
            ? t('Testes passaram', 'Tests passed')
            : strength === 'build'
              ? t('Build passou', 'Build passed')
              : strength === 'whitespace'
                ? t('Formatação conferida', 'Whitespace checked')
                : t('Pronto p/ aplicar', 'Ready to apply'),
        sub: null,
        tone: strongOk ? 'ok' : 'need',
        action: 'apply',
        actionTarget: sendTarget,
        actionTargetId: targetId,
        sendDisabledReason,
        strength,
      };
    }

    return {
      title: t(
        'Mudou depois da conferência. Confira de novo antes de aplicar.',
        'Changed after it was checked. Check it again before applying.'
      ),
      listLabel: t('Rever antes de aplicar', 'Recheck before apply'),
      sub: null,
      tone: 'need',
      action: sendAction,
      actionTarget: sendTarget,
      actionTargetId: targetId,
      sendDisabledReason,
      strength,
    };
  }

  return {
    title: t('Não terminou.', 'Did not finish.'),
    listLabel: t('Não terminou', 'Did not finish'),
    sub: mappedSub,
    tone: 'fail',
    action: sendAction,
    actionTarget: sendTarget,
    actionTargetId: targetId,
    sendDisabledReason,
    strength,
  };
}

/**
 * Compact 1-line failure reason for the Runs list so `"Did not finish"` is never opaque.
 */
export function summarizeRunFailure(wo: WorkOrder, locale: Locale): string | null {
  if (wo.status !== 'failed') return null;
  const t = (pt: string, en: string) => (locale === 'en' ? en : pt);
  const err = (wo.error || '').trim();
  const low = err.toLowerCase();

  if (low.includes('sla local') || low.includes('tempo limite do passo') || low.includes('timeout')) {
    return t('Tempo esgotado na GPU local', 'Local GPU timed out');
  }
  if (low.includes('git_diff vazio') || low.includes('sem alterar nenhum arquivo')) {
    return t('Modelo não aplicou edições (sem diff)', 'Model made no file edits');
  }
  if (low.includes('completeness gate')) {
    return t('Faltou editar arquivo pedido', 'Required file not updated');
  }
  if (low.includes('reiniciado')) {
    return t('Equinox reiniciou durante a execução', 'Daemon restarted mid-run');
  }
  if (low.includes('fila local ocupada')) {
    return t('Fila local estava cheia', 'Local queue was full');
  }
  if (low.includes('ram livre')) {
    return t('Proteção de RAM bloqueou o carregamento', 'RAM guard blocked cold load');
  }
  if (low.includes('model unloaded') || low.includes('http 409')) {
    return t('Modelo local descarregado durante a execução', 'Local model was unloaded mid-run');
  }
  if (low.includes('wddm vram guard') || low.includes('vram guard')) {
    return t('Proteção de VRAM bloqueou o carregamento', 'VRAM guard blocked model load');
  }
  if (low.includes('worktree')) {
    return t('A cópia isolada não estava disponível', 'Isolated copy was unavailable');
  }
  if (low.includes('not found') || low.includes('não encontrado')) {
    return t('Ferramenta ou CLI ausente', 'Missing tool or CLI');
  }
  if (!err && wo.verify_passed === false) {
    return t('Verificação falhou', 'Verification failed');
  }
  if (!err) {
    return t('Encerrou sem concluir a especificação', 'Stopped before finishing spec');
  }
  const stripped = err
    .replace(/\\\\\?\\/g, '')
    .replace(/\{[^{}]*"error"\s*:\s*\{[\s\S]*\}\s*\}/g, (m) => {
      try {
        const parsed = JSON.parse(m);
        return parsed?.error?.message || m;
      } catch {
        return m;
      }
    })
    .replace(/\s+/g, ' ')
    .trim();
  return stripped.length > 88 ? `${stripped.slice(0, 85)}…` : stripped;
}

/**
 * Generates a readable title for Runs rows when historical/legacy entries stored "Offloaded Task".
 */
export function runDisplayTitle(wo: Pick<WorkOrder, 'title' | 'files_hint' | 'spec'>): string {
  const sanitize = (s: string) =>
    s
      .replace(/\\\\\?\\/g, '')
      .replace(/\*\*([^*]+)\*\*/g, '$1')
      .replace(/`([^`]+)`/g, '$1')
      .trim();
  const raw = sanitize(wo.title || '');
  if (raw && raw.toLowerCase() !== 'offloaded task') {
    return raw;
  }
  const firstLine = (wo.spec || '')
    .split(/\r?\n/)
    .map((l) => l.trim())
    .find((l) => l.length > 0) || '';
  const cleanSpec = firstLine.replace(/^[#*>\-\s`]+/, '').trim();
  const lower = cleanSpec.toLowerCase();
  let verb = 'Update';
  if (lower.startsWith('create ')) verb = 'Create';
  else if (lower.startsWith('criar ')) verb = 'Criar';
  else if (lower.startsWith('add ')) verb = 'Add';
  else if (lower.startsWith('adicionar ')) verb = 'Adicionar';
  else if (lower.startsWith('fix ')) verb = 'Fix';
  else if (lower.startsWith('corrigir ')) verb = 'Corrigir';
  else if (lower.startsWith('write ')) verb = 'Write';
  else if (lower.startsWith('refactor ')) verb = 'Refactor';
  else if (lower.startsWith('implement ')) verb = 'Implement';
  else if (lower.startsWith('test ')) verb = 'Test';
  else if (lower.startsWith('testar ')) verb = 'Testar';

  const hints = (wo.files_hint || []).map((s) => s.trim()).filter(Boolean);
  if (hints.length > 0) {
    const extra = hints.length > 1 ? ` (+${hints.length - 1})` : '';
    return `${verb} ${hints[0]}${extra}`;
  }
  if (cleanSpec) {
    return cleanSpec.length > 68 ? `${cleanSpec.slice(0, 67)}…` : cleanSpec;
  }
  return raw || 'Local task';
}

/**
 * Compact lane/model label for Runs rows when executed locally.
 */
export function runLaneLabel(
  wo: WorkOrder,
  locale: Locale,
  modelLabels?: Record<string, string>
): string | null {
  if (wo.assigned_engine !== 'local') return null;
  const model = (wo.local_model || '').trim();
  if (!model) return null;
  const resolvedLabel = (wo.local_model_label || modelLabels?.[model] || '').trim();
  const lower = model.toLowerCase();
  if (lower.startsWith('local:')) {
    const clean = model.replace(/^local:/i, '').split(':')[0] || 'Magnitude';
    return `Magnitude · ${resolvedLabel || clean}`;
  }
  if (lower.includes('30b') || lower.includes('80b') || lower.includes('magnitude') || lower.startsWith('hf:')) {
    const short = lower.startsWith('hf:') ? (model.split('/').pop() || model).replace(/\.gguf$/i, '') : model;
    return resolvedLabel ? `Magnitude · ${resolvedLabel}` : (locale === 'en' ? `Coder · ${short}` : `Coder · ${short}`);
  }
  return model;
}

/**
 * M-07: Case-sensitive HTTP path comparison (scheme + hostname normalized per RFC 3986,
 * pathname & query compared strictly case-sensitively so `/Team/v1` !== `/team/v1`).
 */
export function endpointsEqualCaseSensitivePath(a: string, b: string): boolean {
  const ta = a.trim();
  const tb = b.trim();
  if (!ta || !tb) return ta === tb;
  try {
    const ua = new URL(ta);
    const ub = new URL(tb);
    const normPath = (p: string) => p.replace(/\/+$/, '');
    return (
      ua.protocol === ub.protocol &&
      ua.hostname === ub.hostname &&
      ua.port === ub.port &&
      normPath(ua.pathname) === normPath(ub.pathname) &&
      ua.search === ub.search
    );
  } catch {
    return ta.replace(/\/+$/, '') === tb.replace(/\/+$/, '');
  }
}

/**
 * F-L03 + C10-L01 + C11-L01: Strict loopback HTTP(S) endpoint validator with 1:1 parity to Rust's
 * `LocalEngineConfig::parse_http_endpoint_url` + `is_loopback_url`:
 * - Rejects ALL Unicode Cc control characters (`U+0000..=U+001F`, `U+007F..=U+009F`, including
 *   boundary NEL `\u0085`) and BOM `\uFEFF` BEFORE `.trim()` (1:1 parity with Rust `char::is_control()`!)
 * - Rejects embedded whitespace, raw `?` / `#` delimiters, `https://127.example.test/v1`, userinfo,
 *   and non-HTTP schemes; accepts `localhost`, `127.0.0.0/8`, and `[::1]`.
 */
const RAW_CONTROL_CHAR_RE = /[\u0000-\u001F\u007F-\u009F\uFEFF]/;

/**
 * C12-L01: Pre-trim raw control-character check (1:1 parity with Rust `char::is_control()` + BOM).
 */
export function hasEndpointControlChars(raw: string): boolean {
  return RAW_CONTROL_CHAR_RE.test(raw);
}
const INVALID_ENDPOINT_CHAR_RE = /[\u0000-\u001F\u007F-\u009F\uFEFF\s]/;

export function isLoopbackEndpointUrl(raw: string): boolean {
  // C11-L01: Reject control characters BEFORE `.trim()` identically to Rust!
  if (RAW_CONTROL_CHAR_RE.test(raw)) return false;
  const tRaw = raw.trim();
  if (!tRaw) return false;
  // F-L03 + C10-L01: Reject embedded whitespace and raw `?` / `#` BEFORE WHATWG URL normalization!
  if (INVALID_ENDPOINT_CHAR_RE.test(tRaw) || tRaw.includes('?') || tRaw.includes('#')) return false;
  try {
    const u = new URL(tRaw);
    if (u.protocol !== 'http:' && u.protocol !== 'https:') return false;
    if (u.username || u.password || u.search || u.hash) return false;
    const h = u.hostname.toLowerCase();
    if (!h) return false;
    if (h === 'localhost') return true;
    const clean = h.startsWith('[') && h.endsWith(']') ? h.slice(1, -1) : h;
    if (clean === '::1' || clean === '0:0:0:0:0:0:0:1') return true;
    const m = /^127\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(clean);
    if (m) {
      return Number(m[1]) <= 255 && Number(m[2]) <= 255 && Number(m[3]) <= 255;
    }
    return false;
  } catch {
    return false;
  }
}

export type EndpointBackendKind = 'ollama' | 'magnitude' | 'llama-server' | 'lm-studio' | 'custom';

/**
 * F-L03 + C10-L01 + C11-L01: Canonical endpoint-to-backend classifier with 1:1 parity to Rust's
 * `LocalEngineConfig::backend_kind_for_endpoint` and `is_magnitude_endpoint`:
 * - Rejects Unicode control chars (BEFORE `.trim()`!), embedded whitespace, and raw `?`/`#` (returns `custom`)
 * - Reserved ports `:11434` (ollama), `:8080` (llama-server), `:1234` (lm-studio), `:10100` (magnitude)
 * - Exact path `/inference/v1` (NOT suffix `/Team/inference/v1`!) on non-reserved ports -> `magnitude`
 * - Everything else -> `custom`.
 */
export function classifyEndpointToBackend(epRaw?: string | null): EndpointBackendKind | null {
  if (epRaw == null) return null;
  if (RAW_CONTROL_CHAR_RE.test(epRaw)) return 'custom';
  const ep = epRaw.trim();
  if (!ep) return null;
  if (INVALID_ENDPOINT_CHAR_RE.test(ep) || ep.includes('?') || ep.includes('#')) return 'custom';
  try {
    const u = new URL(ep);
    if (u.protocol !== 'http:' && u.protocol !== 'https:') return 'custom';
    if (u.username || u.password || u.search || u.hash) return 'custom';
    const port = u.port;
    if (port === '11434') return 'ollama';
    if (port === '8080') return 'llama-server';
    if (port === '1234') return 'lm-studio';
    if (port === '10100') return 'magnitude';
    const pathTrimmed = u.pathname.replace(/\/+$/, '').toLowerCase();
    if (pathTrimmed === '/inference/v1') return 'magnitude';
    return 'custom';
  } catch {
    return 'custom';
  }
}

/**
 * F-M09: Binds remote HTTPS consent to canonical endpoint identity (including case-sensitive path!),
 * resetting consent whenever `/Team/v1` -> `/team/v1` or any host/port/path changes.
 */
export function shouldResetRemoteConsent(prevEp: string, nextEp: string): boolean {
  return !endpointsEqualCaseSensitivePath(prevEp, nextEp);
}

/**
 * F-M02: Atomic cross-instance snapshot reconciliation for `SetupStatus`.
 * Rejects the ENTIRE stale/retired cross-instance snapshot (returning `accepted: false, shouldRefetch: true`)
 * so settings like `coder_model` from daemon A are NEVER combined with `install_job` from daemon B!
 */
export function reconcileSetupSnapshot<T extends { install_job: InstallJobState }>(
  prev: T | null,
  incoming: T,
  opts?: {
    pendingSseJob?: InstallJobState | null;
    staleSnapshot?: boolean;
    retiredInstanceIds?: ReadonlySet<string>;
  }
): {
  next: T | null;
  accepted: boolean;
  shouldRefetch: boolean;
  retiredInstanceId: string | null;
} {
  const baselineJob = prev?.install_job ?? opts?.pendingSseJob ?? undefined;
  const baseInst = (baselineJob?.instance_id || '').trim();
  const inInst = (incoming.install_job?.instance_id || '').trim();
  const mergedJob = mergeInstallJobState(baselineJob, incoming.install_job, {
    staleSnapshot: opts?.staleSnapshot,
    retiredInstanceIds: opts?.retiredInstanceIds,
  });

  if (baseInst && inInst && baseInst !== inInst) {
    // Incoming snapshot belongs to a stale or already-retired daemon instance:
    // Reject the ENTIRE snapshot (preserving coherent `prev`) and request a fresh snapshot!
    if (mergedJob === baselineJob) {
      return {
        next: prev,
        accepted: false,
        shouldRefetch: true,
        retiredInstanceId: null,
      };
    }
    return {
      next: { ...incoming, install_job: mergedJob },
      accepted: true,
      shouldRefetch: false,
      retiredInstanceId: baseInst,
    };
  }

  return {
    next: { ...incoming, install_job: mergedJob },
    accepted: true,
    shouldRefetch: false,
    retiredInstanceId: null,
  };
}

/**
 * F-M02: Accepts or rejects an SSE `install_job` update before ANY terminal notification,
 * cache invalidation, or toast side effect runs!
 */
export function reconcileSseInstallJob(
  prevJob: InstallJobState | undefined,
  incomingJob: InstallJobState,
  retiredInstanceIds?: ReadonlySet<string>
): {
  merged: InstallJobState;
  accepted: boolean;
  retiredInstanceId: string | null;
} {
  const inInst = (incomingJob.instance_id || '').trim();
  if (inInst && retiredInstanceIds?.has(inInst)) {
    return { merged: prevJob ?? incomingJob, accepted: false, retiredInstanceId: null };
  }
  const merged = mergeInstallJobState(prevJob, incomingJob, {
    staleSnapshot: false,
    retiredInstanceIds,
  });
  const accepted = merged === incomingJob;
  const prevInst = (prevJob?.instance_id || '').trim();
  const nextInst = (merged.instance_id || '').trim();
  const retiredInstanceId =
    accepted && prevInst && nextInst && prevInst !== nextInst ? prevInst : null;
  return { merged, accepted, retiredInstanceId };
}

/**
 * F-M02 + C10-M08: Atomic cross-daemon SetupStatus + SSE state machine used directly by `App.tsx`.
 * - NEVER mixes daemon A settings (`coder_model`) with daemon B's `install_job` when a cross-instance
 *   SSE event arrives: buffers B's job in `pendingSseJob`, retires A, and waits for B's full snapshot!
 * - Coalesces in-flight replacement fetches per pending daemon (`inFlightRefreshInstanceId`) so fast
 *   progress updates from daemon B NEVER abort/starve snapshot adoption (`C10-M08`)!
 * - Deduplicates terminal SSE notifications/toasts by `(instance_id, revision, state, outcome_code)`!
 */
export function isTerminalOrSupersededJob(job: InstallJobState | null | undefined): boolean {
  if (!job) return false;
  return (
    job.state === 'done' ||
    job.state === 'error' ||
    job.outcome_code === 'activation_superseded'
  );
}

export interface SetupSyncState<T extends { install_job: InstallJobState } = SetupStatus> {
  setup: T | null;
  pendingSseJob: InstallJobState | null;
  pendingTerminalBarrier: { instanceId: string; minRevision: number } | null;
  lastCommittedSnapshot: { instanceId: string; revision: number | null; jobId: number } | null;
  inFlightRefreshInstanceId: string | null;
  retiredInstanceIds: ReadonlySet<string>;
  handledTerminalKeys: ReadonlySet<string>;
}

export function createSetupSyncState<T extends { install_job: InstallJobState } = SetupStatus>(): SetupSyncState<T> {
  return {
    setup: null,
    pendingSseJob: null,
    pendingTerminalBarrier: null,
    lastCommittedSnapshot: null,
    inFlightRefreshInstanceId: null,
    retiredInstanceIds: new Set<string>(),
    handledTerminalKeys: new Set<string>(),
  };
}

export function markSetupRefreshFailed<T extends { install_job: InstallJobState }>(
  state: SetupSyncState<T>
): SetupSyncState<T> {
  if (state.inFlightRefreshInstanceId === null) return state;
  return { ...state, inFlightRefreshInstanceId: null };
}

function terminalSseKey(job: InstallJobState): string | null {
  const isTerminal =
    job.state === 'done' ||
    job.state === 'error' ||
    job.outcome_code === 'activation_superseded';
  if (!isTerminal) return null;
  return `${(job.instance_id || '').trim()}:${job.revision ?? 0}:${job.state}:${job.outcome_code || ''}`;
}

export function applySetupSnapshot<T extends { install_job: InstallJobState }>(
  state: SetupSyncState<T>,
  incoming: T,
  staleSnapshot: boolean,
  extraRetiredInstanceIds?: ReadonlySet<string>
): {
  nextState: SetupSyncState<T>;
  accepted: boolean;
  shouldRefetch: boolean;
} {
  const effectiveRetired = new Set(state.retiredInstanceIds);
  if (extraRetiredInstanceIds) {
    for (const id of extraRetiredInstanceIds) {
      const t = id.trim();
      if (t) effectiveRetired.add(t);
    }
  }
  // Always compare against buffered newer-daemon SSE job FIRST when present!
  const baselineJob = state.pendingSseJob ?? state.setup?.install_job ?? undefined;
  const baseInst = (baselineJob?.instance_id || '').trim();
  const inInst = (incoming.install_job?.instance_id || '').trim();

  // C15-M03: Reject an already-retired incoming daemon BEFORE same-instance comparison (even when
  // the retired daemon still sits as the current setup baseline after a dual-lane save moved to B)!
  if (inInst && effectiveRetired.has(inInst)) {
    return {
      nextState: {
        ...state,
        retiredInstanceIds: effectiveRetired,
        inFlightRefreshInstanceId: baseInst && !effectiveRetired.has(baseInst) ? baseInst : state.inFlightRefreshInstanceId,
      },
      accepted: false,
      shouldRefetch: true,
    };
  }

  // C15-M02 + C16-M02 + C17-M02 + C18-M01: Enforce `pendingTerminalBarrier` strictly:
  // - Reject ANY snapshot missing `instance_id` while a barrier is active.
  // - Reject behind-barrier or stale snapshots matching the barrier instance (or empty barrier).
  // - Reject stale or retired cross-instance snapshots (only a fresh, non-retired daemon may supersede).
  const barrier = state.pendingTerminalBarrier;
  if (barrier) {
    const inHasRev = typeof incoming.install_job?.revision === 'number' && Number.isFinite(incoming.install_job.revision);
    const belowBarrier = !inHasRev || (incoming.install_job.revision as number) < barrier.minRevision;
    const rejectMissingInst = !inInst;
    const rejectSameInst = Boolean(barrier.instanceId) && inInst === barrier.instanceId && (belowBarrier || staleSnapshot);
    const rejectEmptyBarrier = !barrier.instanceId && (belowBarrier || staleSnapshot);
    const rejectCrossInst = Boolean(barrier.instanceId) && inInst !== barrier.instanceId && (staleSnapshot || effectiveRetired.has(inInst));
    if (rejectMissingInst || rejectSameInst || rejectEmptyBarrier || rejectCrossInst) {
      return {
        nextState: {
          ...state,
          retiredInstanceIds: effectiveRetired,
          inFlightRefreshInstanceId: barrier.instanceId || state.inFlightRefreshInstanceId,
        },
        accepted: false,
        shouldRefetch: true,
      };
    }
  }

  // C20-M01: Per-instance watermark for the last committed full snapshot so delayed snapshots from
  // an earlier job/revision (e.g. job 1 rev 7, config `old`) can NEVER regress a committed snapshot
  // (job 1 rev 8, config `new`) even while job 2 rev 9 is actively running!
  const inHasRevWm = typeof incoming.install_job?.revision === 'number' && Number.isFinite(incoming.install_job.revision);
  const inJobIdWm = incoming.install_job?.job_id ?? 0;
  const wm = state.lastCommittedSnapshot;
  // C21-L01: Once a versioned daemon identity has been committed, reject identity-less snapshots.
  if (wm && wm.instanceId && !inInst) {
    return {
      nextState: {
        ...state,
        retiredInstanceIds: effectiveRetired,
        inFlightRefreshInstanceId: wm.instanceId,
      },
      accepted: false,
      shouldRefetch: true,
    };
  }
  if (wm && inInst && wm.instanceId === inInst) {
    const revBehindWm = wm.revision !== null && (!inHasRevWm || (incoming.install_job.revision as number) < wm.revision);
    const jobBehindWm = wm.jobId > 0 && inJobIdWm > 0 && inJobIdWm < wm.jobId;
    if (revBehindWm || jobBehindWm) {
      return {
        nextState: {
          ...state,
          retiredInstanceIds: effectiveRetired,
          inFlightRefreshInstanceId: inInst,
        },
        accepted: false,
        shouldRefetch: true,
      };
    }
  }

  // C19-M01 + C20-M01: Allow a coherent same-daemon HTTP snapshot arriving behind an active `running`
  // progress tick (when no terminal barrier is active AND not from an earlier job_id or behind the
  // committed snapshot watermark!) to merge refreshed config while keeping the newer running progress.
  const setupInst = (state.setup?.install_job?.instance_id || '').trim();
  if (baseInst && inInst && baseInst === inInst) {
    const baseHasRev = typeof baselineJob?.revision === 'number' && Number.isFinite(baselineJob.revision);
    const baseJobId = baselineJob?.job_id ?? 0;
    const behindJob = baseJobId > 0 && inJobIdWm > 0 && inJobIdWm < baseJobId;
    const behindRev = baseHasRev && inHasRevWm && (incoming.install_job.revision as number) < (baselineJob!.revision as number);
    const pendingTerminal = isTerminalOrSupersededJob(state.pendingSseJob);
    const baselineTerminal = isTerminalOrSupersededJob(baselineJob);
    if (
      behindJob ||
      (pendingTerminal && (behindRev || staleSnapshot)) ||
      (setupInst && setupInst === inInst && baselineTerminal && behindRev)
    ) {
      return {
        nextState: {
          ...state,
          retiredInstanceIds: effectiveRetired,
          inFlightRefreshInstanceId: baseInst,
        },
        accepted: false,
        shouldRefetch: true,
      };
    }
  }

  const mergedJob = mergeInstallJobState(baselineJob, incoming.install_job, {
    staleSnapshot,
    retiredInstanceIds: effectiveRetired,
  });

  const committedWm = inInst
    ? {
        instanceId: inInst,
        revision: inHasRevWm ? (incoming.install_job.revision as number) : null,
        jobId: inJobIdWm,
      }
    : state.lastCommittedSnapshot;

  if (baseInst && inInst && baseInst !== inInst) {
    if (mergedJob === baselineJob) {
      // Stale/retired snapshot returned: that HTTP fetch finished without delivering `baseInst`,
      // so schedule ONE fresh fetch targeting `baseInst`!
      return {
        nextState: {
          ...state,
          retiredInstanceIds: effectiveRetired,
          inFlightRefreshInstanceId: baseInst,
        },
        accepted: false,
        shouldRefetch: true,
      };
    }
    effectiveRetired.add(baseInst);
    return {
      nextState: {
        setup: { ...incoming, install_job: mergedJob },
        pendingSseJob: null,
        pendingTerminalBarrier: null,
        lastCommittedSnapshot: committedWm,
        inFlightRefreshInstanceId: null,
        retiredInstanceIds: effectiveRetired,
        handledTerminalKeys: state.handledTerminalKeys,
      },
      accepted: true,
      shouldRefetch: false,
    };
  }

  return {
    nextState: {
      setup: { ...incoming, install_job: mergedJob },
      pendingSseJob: null,
      pendingTerminalBarrier: null,
      lastCommittedSnapshot: committedWm,
      inFlightRefreshInstanceId: null,
      retiredInstanceIds: effectiveRetired,
      handledTerminalKeys: state.handledTerminalKeys,
    },
    accepted: true,
    shouldRefetch: false,
  };
}

export function applySetupSseEvent<T extends { install_job: InstallJobState }>(
  state: SetupSyncState<T>,
  incomingJob: InstallJobState,
  extraRetiredInstanceIds?: ReadonlySet<string>
): {
  nextState: SetupSyncState<T>;
  accepted: boolean;
  emitTerminalEffects: boolean;
  shouldRefetch: boolean;
} {
  const effectiveRetired = new Set(state.retiredInstanceIds);
  if (extraRetiredInstanceIds) {
    for (const id of extraRetiredInstanceIds) {
      const t = id.trim();
      if (t) effectiveRetired.add(t);
    }
  }
  const inInst = (incomingJob.instance_id || '').trim();
  // C15-M03: Reject an already-retired SSE daemon BEFORE same-instance comparison (even when it is
  // still the current `setup` baseline before HTTP catches up to the newer daemon observed by a save)!
  if (inInst && effectiveRetired.has(inInst)) {
    return {
      nextState:
        effectiveRetired.size === state.retiredInstanceIds.size
          ? state
          : { ...state, retiredInstanceIds: effectiveRetired },
      accepted: false,
      emitTerminalEffects: false,
      shouldRefetch: false,
    };
  }
  const baselineJob = state.pendingSseJob ?? state.setup?.install_job ?? undefined;
  const rec = reconcileSseInstallJob(baselineJob, incomingJob, effectiveRetired);
  if (!rec.accepted) {
    return {
      nextState:
        effectiveRetired.size === state.retiredInstanceIds.size
          ? state
          : { ...state, retiredInstanceIds: effectiveRetired },
      accepted: false,
      emitTerminalEffects: false,
      shouldRefetch: false,
    };
  }

  const tKey = terminalSseKey(rec.merged);
  if (tKey && state.handledTerminalKeys.has(tKey)) {
    // F-M02: Exact duplicate terminal SSE replay — drop without firing duplicate event or toast!
    return {
      nextState:
        effectiveRetired.size === state.retiredInstanceIds.size
          ? state
          : { ...state, retiredInstanceIds: effectiveRetired },
      accepted: false,
      emitTerminalEffects: false,
      shouldRefetch: false,
    };
  }

  const retired = new Set(effectiveRetired);
  if (rec.retiredInstanceId) {
    retired.add(rec.retiredInstanceId);
  }
  const handled = tKey ? new Set([...state.handledTerminalKeys, tKey]) : state.handledTerminalKeys;

  const curSetup = state.setup;
  const setupInst = (curSetup?.install_job?.instance_id || '').trim();
  const nextInst = (rec.merged.instance_id || '').trim();

  const isTerminal = isTerminalOrSupersededJob(rec.merged);
  const mergedHasRev = typeof rec.merged.revision === 'number' && Number.isFinite(rec.merged.revision);
  const barrierMinRev = mergedHasRev ? (rec.merged.revision as number) : 1;
  const prevBarrier = state.pendingTerminalBarrier;
  const nextBarrier = isTerminal
    ? {
        instanceId: nextInst,
        minRevision:
          prevBarrier && prevBarrier.instanceId === nextInst
            ? Math.max(prevBarrier.minRevision, barrierMinRev)
            : barrierMinRev,
      }
    : prevBarrier && prevBarrier.instanceId === nextInst
      ? prevBarrier
      : null;

  if (curSetup && setupInst && nextInst && setupInst !== nextInst) {
    // F-M02 + C10-M08 + C11-M09 + C17-M02: New daemon instance detected via SSE — retire previous daemon,
    // buffer the new daemon's latest job, and preserve `nextBarrier` across subsequent progress events!
    retired.add(setupInst);
    const alreadyFetchingTarget = state.inFlightRefreshInstanceId === nextInst;
    const shouldRefetch = isTerminal || !alreadyFetchingTarget;
    return {
      nextState: {
        setup: curSetup,
        pendingSseJob: rec.merged,
        pendingTerminalBarrier: nextBarrier,
        lastCommittedSnapshot: state.lastCommittedSnapshot,
        inFlightRefreshInstanceId: nextInst,
        retiredInstanceIds: retired,
        handledTerminalKeys: handled,
      },
      accepted: true,
      emitTerminalEffects: isTerminal,
      shouldRefetch,
    };
  }

  if (!curSetup) {
    const triggerFetch = isTerminal;
    return {
      nextState: {
        setup: null,
        pendingSseJob: rec.merged,
        pendingTerminalBarrier: nextBarrier,
        lastCommittedSnapshot: state.lastCommittedSnapshot,
        inFlightRefreshInstanceId: triggerFetch ? (nextInst || state.inFlightRefreshInstanceId) : state.inFlightRefreshInstanceId,
        retiredInstanceIds: retired,
        handledTerminalKeys: handled,
      },
      accepted: true,
      emitTerminalEffects: isTerminal,
      shouldRefetch: triggerFetch,
    };
  }

  // C15-M02 + C16-M02 + C17-M02: Keep `curSetup` unchanged whenever a terminal barrier is active
  // (whether this event is terminal OR subsequent progress before a coherent full snapshot arrives!).
  const holdForBarrier = isTerminal || nextBarrier !== null;
  return {
    nextState: {
      setup: holdForBarrier ? curSetup : { ...curSetup, install_job: rec.merged },
      pendingSseJob: holdForBarrier ? rec.merged : null,
      pendingTerminalBarrier: nextBarrier,
      lastCommittedSnapshot: state.lastCommittedSnapshot,
      inFlightRefreshInstanceId: holdForBarrier ? (nextInst || setupInst || null) : null,
      retiredInstanceIds: retired,
      handledTerminalKeys: handled,
    },
    accepted: true,
    emitTerminalEffects: isTerminal,
    shouldRefetch: isTerminal,
  };
}

/**
 * C19-M01: Pass `effectivePrevInst` (`pendingSseJob?.instance_id || setup?.install_job?.instance_id`)
 * captured BEFORE applying the incoming SSE event so repeated running ticks from daemon B while
 * displayed `setup` still belongs to A are NOT misclassified as configuration-changing!
 */
export function isSetupSseConfigChanging(
  sseRes: { accepted: boolean; emitTerminalEffects: boolean },
  effectivePrevInst: string | null | undefined,
  incomingJob: InstallJobState
): boolean {
  if (!sseRes.accepted) return false;
  if (sseRes.emitTerminalEffects) return true;
  const p = (effectivePrevInst || '').trim();
  const n = (incomingJob.instance_id || '').trim();
  return Boolean(p && n && p !== n);
}

/**
 * C10-M03: Computes Studio Dual-Lane activation modal outcome strictly from server-computed
 * credential-scoped readiness fields (`coder_ready`, `coder_online`, `coder_model_present`) —
 * NEVER from an endpoint-only scan of `discovered_backends`!
 */
export type DualLaneModalOutcome =
  | 'superseded'
  | 'magnitude_ready'
  | 'magnitude_model_missing'
  | 'magnitude_offline'
  | 'saved';

export interface DualLaneResponseShape {
  superseded?: boolean;
  instance_id?: string | null;
  activation_generation?: number;
  status?: {
    coder_ready?: boolean;
    coder_online?: boolean;
    coder_model_present?: boolean;
  } | null;
}

export function evaluateDualLaneModalOutcome(
  res: DualLaneResponseShape,
  backend: string,
  lastSeenGeneration = 0
): DualLaneModalOutcome {
  if (
    res.superseded ||
    (typeof res.activation_generation === 'number' && res.activation_generation < lastSeenGeneration)
  ) {
    return 'superseded';
  }
  if (backend === 'magnitude') {
    const st = res.status;
    if (st?.coder_ready || (st?.coder_online && st?.coder_model_present)) {
      return 'magnitude_ready';
    }
    if (st?.coder_online) {
      return 'magnitude_model_missing';
    }
    return 'magnitude_offline';
  }
  return 'saved';
}

/**
 * C11-M02: App-scoped, daemon-instance-aware Dual-Lane watermark that survives modal unmount/remount
 * AND daemon restarts (resetting generation tracking cleanly when `instance_id` changes while
 * rejecting delayed responses from retired daemon instances or older client request sequences!).
 */
export interface DualLaneWatermark {
  instanceId: string | null;
  maxGeneration: number;
  retiredInstanceIds: ReadonlySet<string>;
  latestRequestSeq: number;
}

export function createDualLaneWatermark(): DualLaneWatermark {
  return {
    instanceId: null,
    maxGeneration: 0,
    retiredInstanceIds: new Set<string>(),
    latestRequestSeq: 0,
  };
}

export function beginDualLaneRequest(watermark: DualLaneWatermark): {
  next: DualLaneWatermark;
  requestSeq: number;
} {
  const requestSeq = watermark.latestRequestSeq + 1;
  return {
    next: { ...watermark, latestRequestSeq: requestSeq },
    requestSeq,
  };
}

/**
 * C12-M02: Synchronizes hoisted `DualLaneWatermark` with `SetupSyncState` daemon identity and
 * retirement history so saves submitted to daemon A before an independent setup daemon switch to B
 * are deterministically suppressed even after Settings unmounts!
 */
export function syncDualLaneWatermarkWithSetup<T extends { install_job: InstallJobState }>(
  watermark: DualLaneWatermark,
  setupSync: Pick<SetupSyncState<T>, 'setup' | 'pendingSseJob' | 'retiredInstanceIds'>
): DualLaneWatermark {
  const mergedRetired = new Set(watermark.retiredInstanceIds);
  for (const id of setupSync.retiredInstanceIds) {
    const t = id.trim();
    if (t) mergedRetired.add(t);
  }
  const activeInst =
    (setupSync.pendingSseJob?.instance_id || setupSync.setup?.install_job?.instance_id || '').trim() || null;
  // C13-M05: If a save previously observed daemon B and authoritative setup now adopts daemon C
  // (even when setup never independently observed B!), retire B immediately and reset generation!
  const authoritativeSwitch = Boolean(
    activeInst && !mergedRetired.has(activeInst) && watermark.instanceId && watermark.instanceId !== activeInst
  );
  if (authoritativeSwitch && watermark.instanceId) {
    mergedRetired.add(watermark.instanceId);
  }
  const oldInstRetired = Boolean(watermark.instanceId && mergedRetired.has(watermark.instanceId));
  const instanceSwitched =
    authoritativeSwitch ||
    Boolean(activeInst && watermark.instanceId && activeInst !== watermark.instanceId && oldInstRetired);
  if (
    mergedRetired.size === watermark.retiredInstanceIds.size &&
    !instanceSwitched &&
    (watermark.instanceId !== null || activeInst === null)
  ) {
    return watermark;
  }
  return {
    instanceId: instanceSwitched ? activeInst : watermark.instanceId ?? activeInst,
    maxGeneration: instanceSwitched ? 0 : watermark.maxGeneration,
    retiredInstanceIds: mergedRetired,
    latestRequestSeq: watermark.latestRequestSeq,
  };
}

/**
 * C14-M03: Single authoritative daemon retirement synchronizer across setup snapshots,
 * SSE events, and save watermarks — so retiring save-only daemon B on setup transition A -> C
 * immediately populates BOTH `setupSync.retiredInstanceIds` AND `watermark.retiredInstanceIds`,
 * guaranteeing a delayed terminal SSE from B can NEVER poison C!
 */
export function reconcileSetupAndWatermark<T extends { install_job: InstallJobState }>(
  setupSync: SetupSyncState<T>,
  watermark: DualLaneWatermark
): {
  setupSync: SetupSyncState<T>;
  watermark: DualLaneWatermark;
} {
  const nextWatermark = syncDualLaneWatermarkWithSetup(watermark, setupSync);
  const needsSetupRetiredUpdate =
    nextWatermark.retiredInstanceIds.size !== setupSync.retiredInstanceIds.size ||
    Array.from(nextWatermark.retiredInstanceIds).some((id) => !setupSync.retiredInstanceIds.has(id));
  const nextSetupSync = needsSetupRetiredUpdate
    ? {
        ...setupSync,
        retiredInstanceIds: new Set(nextWatermark.retiredInstanceIds),
      }
    : setupSync;
  return { setupSync: nextSetupSync, watermark: nextWatermark };
}

export function reconcileDualLaneResponse(
  watermark: DualLaneWatermark,
  requestSeq: number,
  res: DualLaneResponseShape,
  backend: string,
  externalDaemon?: {
    retiredInstanceIds?: ReadonlySet<string>;
    activeInstanceId?: string | null;
  }
): {
  next: DualLaneWatermark;
  outcome: DualLaneModalOutcome;
  applyUiSideEffects: boolean;
} {
  const respInst = (res.instance_id || '').trim() || null;
  const respGen = typeof res.activation_generation === 'number' ? res.activation_generation : null;
  const mergedRetired = new Set(watermark.retiredInstanceIds);
  if (externalDaemon?.retiredInstanceIds) {
    for (const id of externalDaemon.retiredInstanceIds) {
      const t = id.trim();
      if (t) mergedRetired.add(t);
    }
  }
  const externalActive = (externalDaemon?.activeInstanceId || '').trim() || null;
  // C13-M05: Retire a save-only watermark daemon when authoritative setup has moved to a newer daemon!
  let effectiveInst = watermark.instanceId;
  let effectiveMaxGen = watermark.maxGeneration;
  if (
    externalActive &&
    !mergedRetired.has(externalActive) &&
    effectiveInst &&
    effectiveInst !== externalActive
  ) {
    mergedRetired.add(effectiveInst);
    effectiveInst = externalActive;
    effectiveMaxGen = 0;
  }

  // 1) Delayed response from a retired daemon instance (local OR setup-observed) -> strictly superseded!
  if (respInst && mergedRetired.has(respInst)) {
    return {
      next: {
        ...watermark,
        instanceId: effectiveInst || externalActive,
        maxGeneration: effectiveMaxGen,
        retiredInstanceIds: mergedRetired,
      },
      outcome: 'superseded',
      applyUiSideEffects: false,
    };
  }

  // 2) Stale client submission from an earlier modal/click after a newer request was dispatched!
  if (requestSeq < watermark.latestRequestSeq) {
    return {
      next: {
        ...watermark,
        instanceId: effectiveInst,
        maxGeneration: effectiveMaxGen,
        retiredInstanceIds: mergedRetired,
      },
      outcome: 'superseded',
      applyUiSideEffects: false,
    };
  }

  // 3) Daemon restarted (`instance_id` changed to a brand-new non-retired daemon):
  //    Retire old instance and reset `maxGeneration` so generation `1` on the new daemon succeeds!
  if (respInst && effectiveInst && respInst !== effectiveInst) {
    mergedRetired.add(effectiveInst);
    const nextWatermark: DualLaneWatermark = {
      instanceId: respInst,
      maxGeneration: respGen ?? 0,
      retiredInstanceIds: mergedRetired,
      latestRequestSeq: watermark.latestRequestSeq,
    };
    const outcome = evaluateDualLaneModalOutcome(res, backend, 0);
    return {
      next: nextWatermark,
      outcome,
      applyUiSideEffects: outcome !== 'superseded',
    };
  }

  // 4) Same daemon instance (or first observed response): enforce monotonic generation watermark!
  const outcome = evaluateDualLaneModalOutcome(res, backend, effectiveMaxGen);
  const nextWatermark: DualLaneWatermark = {
    instanceId: respInst ?? externalActive ?? effectiveInst,
    maxGeneration: respGen !== null ? Math.max(effectiveMaxGen, respGen) : effectiveMaxGen,
    retiredInstanceIds: mergedRetired,
    latestRequestSeq: watermark.latestRequestSeq,
  };
  return {
    next: nextWatermark,
    outcome,
    applyUiSideEffects: outcome !== 'superseded',
  };
}

/**
 * C10-H03: Determines whether an `ArenaModelResult` is a cloud target strictly from recorded
 * `provider_kind` (preventing local Ollama models with slash names like `codex/gpt-5:high` from
 * being misclassified as cloud!).
 */
export function isArenaResultCloud(mr: { provider_kind?: string | null; model?: string }): boolean {
  const pk = (mr.provider_kind || '').trim().toLowerCase();
  if (pk) {
    return pk !== 'local';
  }
  return false;
}

/**
 * F-H02 + C10-M06 + C11-M10: Resolves explicit recorded Ollama endpoint provenance for an Arena
 * model result. NEVER silently substitutes the current custom overview gateway for a legacy run
 * that lacks both `modelEndpointBase` and `runOllamaBase`, AND returns `undefined` whenever
 * `originInferredLegacy === true` so reused unknown-origin legacy records still require explicit
 * server confirmation!
 */
export function resolveArenaModelEndpoint(
  modelEndpointBase?: string | null,
  runOllamaBase?: string | null,
  originInferredLegacy?: boolean
): string | undefined {
  if (originInferredLegacy) return undefined;
  const fromBase = (b?: string | null) => {
    const t = b?.trim().replace(/\/+$/, '');
    return t ? `${t}/v1` : undefined;
  };
  return fromBase(modelEndpointBase) || fromBase(runOllamaBase) || undefined;
}

/**
 * C10-M06: Endpoint-scoped active check so a historical winner `M` on `/Team/v1` is NEVER marked
 * active when the current active model is `M` on `/Other/v1` (preserving the activation control!).
 */
export function isArenaLocalModelActive(
  model: string,
  modelEndpoint: string | undefined,
  activeModel: string | undefined,
  activeModelEndpoint: string | undefined
): boolean {
  if (!model || !activeModel || model !== activeModel) return false;
  // If we know the active endpoint AND either the model's endpoint differs OR the model's provenance is unknown
  // while active is on a custom endpoint, DO NOT falsely mark it active!
  if (activeModelEndpoint) {
    if (!modelEndpoint) return false;
    return endpointsEqualCaseSensitivePath(modelEndpoint, activeModelEndpoint);
  }
  return true;
}

/**
 * C10-M06 + C11-M08 + C11-M10: Collision-free canonical target identifier matching Rust's
 * `arena_model_result_key` byte-for-byte — separates same-name models across endpoints, separates
 * local Ollama models from cloud targets, and preserves `local:legacy-unknown:...` for inferred legacy reuse!
 */
function canonicalizeArenaEndpointForKey(ep: string): string {
  const trimmed = ep.trim();
  if (!trimmed || trimmed === 'legacy-unknown') return trimmed;
  try {
    const u = new URL(trimmed);
    const portPart = u.port ? `:${u.port}` : '';
    const pathClean = u.pathname.replace(/\/+$/, '');
    return `${u.protocol.toLowerCase()}//${u.hostname.toLowerCase()}${portPart}${pathClean}`;
  } catch {
    return trimmed;
  }
}

export function arenaModelHistoryKey(
  mr: {
    model: string;
    provider_kind?: string | null;
    endpoint_base?: string | null;
    origin_inferred_legacy?: boolean;
  },
  runOllamaBase?: string | null
): string {
  const canonModel = mr.model.trim().toLowerCase();
  if (isArenaResultCloud(mr)) {
    return `cloud:${(mr.provider_kind || 'cloud').trim().toLowerCase()}:${canonModel}`;
  }
  const ep =
    resolveArenaModelEndpoint(mr.endpoint_base, runOllamaBase, mr.origin_inferred_legacy) ??
    'legacy-unknown';
  return `local:${canonicalizeArenaEndpointForKey(ep)}:${canonModel}`;
}

/**
 * C11-M07: Endpoint-bound Arena selection state that:
 * - Binds local model selections to the exact Ollama gateway endpoint they were chosen from;
 * - Clears local selections & notifies the user when the gateway changes (NEVER migrating to another server!);
 * - Distinguishes initial default population from an intentionally empty local selection (e.g. cloud-only run!).
 */
export interface ArenaSelectionState {
  initialized: boolean;
  boundOllamaEndpoint: string | null;
  localModels: string[];
  cloudModels: string[];
  endpointChangedNotice: boolean;
}

function arenaEndpointsMatch(a: string, b: string): boolean {
  if (hasEndpointControlChars(a) || hasEndpointControlChars(b)) {
    return a === b;
  }
  return endpointsEqualCaseSensitivePath(a, b);
}

export function createArenaSelectionState(
  cachedOverview?: { installed_models?: string[]; ollama_endpoint?: string | null } | null
): ArenaSelectionState {
  if (cachedOverview) {
    return {
      initialized: true,
      boundOllamaEndpoint: preserveRawControlOrTrim(cachedOverview.ollama_endpoint) || null,
      localModels: [...(cachedOverview.installed_models ?? [])],
      cloudModels: [],
      endpointChangedNotice: false,
    };
  }
  return {
    initialized: false,
    boundOllamaEndpoint: null,
    localModels: [],
    cloudModels: [],
    endpointChangedNotice: false,
  };
}

export function reconcileArenaOverviewSelection(
  state: ArenaSelectionState,
  overview: { installed_models: string[]; ollama_endpoint?: string | null }
): ArenaSelectionState {
  const nextEp = preserveRawControlOrTrim(overview.ollama_endpoint) || null;
  if (!state.initialized) {
    return {
      initialized: true,
      boundOllamaEndpoint: nextEp,
      localModels: [...overview.installed_models],
      cloudModels: state.cloudModels,
      endpointChangedNotice: false,
    };
  }
  const endpointChanged =
    state.boundOllamaEndpoint !== null && nextEp !== null
      ? !arenaEndpointsMatch(state.boundOllamaEndpoint, nextEp)
      : state.boundOllamaEndpoint !== nextEp && state.localModels.length > 0;
  if (endpointChanged) {
    return {
      initialized: true,
      boundOllamaEndpoint: nextEp,
      localModels: [],
      cloudModels: state.cloudModels,
      endpointChangedNotice: state.localModels.length > 0,
    };
  }
  const avail = new Set(overview.installed_models);
  const kept = state.localModels.filter((m) => avail.has(m));
  return {
    initialized: true,
    boundOllamaEndpoint: nextEp ?? state.boundOllamaEndpoint,
    localModels: kept,
    cloudModels: state.cloudModels,
    endpointChangedNotice: state.endpointChangedNotice,
  };
}

export function toggleArenaLocalSelection(
  state: ArenaSelectionState,
  model: string,
  currentOverviewEndpoint?: string | null
): ArenaSelectionState {
  // C12-M07 + C14-L01: NEVER carry existing local selections onto a different endpoint or strip controls!
  const nextEp = preserveRawControlOrTrim(currentOverviewEndpoint) || null;
  const epChanged =
    nextEp !== null &&
    state.boundOllamaEndpoint !== null &&
    !arenaEndpointsMatch(state.boundOllamaEndpoint, nextEp);
  const baseLocal = epChanged ? [] : state.localModels;
  const nextLocal = baseLocal.includes(model)
    ? baseLocal.filter((m) => m !== model)
    : [...baseLocal, model];
  return {
    ...state,
    initialized: true,
    boundOllamaEndpoint: nextEp ?? state.boundOllamaEndpoint,
    localModels: nextLocal,
    endpointChangedNotice: epChanged,
  };
}

export function setArenaLocalSelection(
  state: ArenaSelectionState,
  models: string[],
  currentOverviewEndpoint?: string | null
): ArenaSelectionState {
  const nextEp = preserveRawControlOrTrim(currentOverviewEndpoint) || state.boundOllamaEndpoint;
  return {
    ...state,
    initialized: true,
    boundOllamaEndpoint: nextEp,
    localModels: [...models],
    endpointChangedNotice: false,
  };
}

export function toggleArenaCloudSelection(
  state: ArenaSelectionState,
  model: string
): ArenaSelectionState {
  const nextCloud = state.cloudModels.includes(model)
    ? state.cloudModels.filter((m) => m !== model)
    : [...state.cloudModels, model];
  return {
    ...state,
    initialized: true,
    cloudModels: nextCloud,
  };
}

export function addArenaCloudSelection(
  state: ArenaSelectionState,
  model: string
): ArenaSelectionState {
  if (state.cloudModels.includes(model)) return state;
  return {
    ...state,
    initialized: true,
    cloudModels: [...state.cloudModels, model],
  };
}

export function buildArenaRunPayload(
  state: ArenaSelectionState,
  suite: string,
  skipTested: boolean
): {
  suite: string;
  targets: Array<{ kind: 'local' | 'cloud'; model: string; endpoint?: string }>;
  ollama_endpoint?: string;
  skip_tested: boolean;
} {
  const boundEp = state.boundOllamaEndpoint || undefined;
  const targets: Array<{ kind: 'local' | 'cloud'; model: string; endpoint?: string }> = [
    ...state.localModels.map((m) => ({
      kind: 'local' as const,
      model: m,
      ...(boundEp ? { endpoint: boundEp } : {}),
    })),
    ...state.cloudModels.map((m) => ({
      kind: 'cloud' as const,
      model: m,
    })),
  ];
  return {
    suite,
    targets,
    ...(state.localModels.length > 0 && boundEp ? { ollama_endpoint: boundEp } : {}),
    skip_tested: skipTested,
  };
}

/**
 * C11-M08 + C12-M08 + C12-M09: Typed Arena Blind A/B vote tally & AI Judge lookup helpers that
 * strictly key by canonical `arenaModelHistoryKey` with case-sensitive URL paths (`/Team/v1` !== `/team/v1`),
 * validate blind-vote `task_id` membership when task rows are present, and fall back to legacy
 * bare model names ONLY when unambiguous within `run.results`!
 */
type ArenaTargetLike = {
  model: string;
  provider_kind?: string | null;
  endpoint_base?: string | null;
  origin_inferred_legacy?: boolean;
  legacy_tasks_omitted?: boolean;
  tasks?: Array<{ task_id: string }> | null;
};

type ArenaRunLike = {
  ollama_base?: string | null;
  results: ArenaTargetLike[];
  blind_votes?: Record<string, string> | null;
};

function splitLocalTypedKey(rest: string): [string, string] | null {
  const lower = rest.toLowerCase();
  if (lower.startsWith('http://') || lower.startsWith('https://')) {
    const v1Idx = lower.lastIndexOf('/v1:');
    if (v1Idx !== -1) {
      return [rest.slice(0, v1Idx + 3), rest.slice(v1Idx + 4)];
    }
    const afterScheme = rest.indexOf('://') + 3;
    const slashIdx = rest.indexOf('/', afterScheme);
    const searchFrom = slashIdx !== -1 ? slashIdx : afterScheme;
    const sep = rest.lastIndexOf(':');
    if (sep >= searchFrom) {
      return [rest.slice(0, sep), rest.slice(sep + 1)];
    }
  }
  return null;
}

/**
 * C13-M06: Structured candidate-aware matcher comparing a raw typed Arena key against a concrete
 * result's `(provider_kind, endpoint_base, model)` tuple — strips `local:` from the left and
 * `:<model>` from the right so embedded `/v1:` inside gateway paths stays strictly case-sensitive!
 */
export function arenaTypedKeyMatchesResult(
  rawKey: string,
  mr: ArenaTargetLike,
  runOllamaBase?: string | null
): boolean {
  const trimmed = rawKey.trim();
  if (!trimmed) return false;
  const model = mr.model.trim();
  const pk = (mr.provider_kind || '').trim().toLowerCase();
  if (pk && pk !== 'local') {
    return trimmed.toLowerCase() === `cloud:${pk}:${model.toLowerCase()}`;
  }
  const ep = resolveArenaModelEndpoint(mr.endpoint_base, runOllamaBase, mr.origin_inferred_legacy);
  if (!ep) {
    return trimmed.toLowerCase() === `local:legacy-unknown:${model.toLowerCase()}`;
  }
  if (!trimmed.toLowerCase().startsWith('local:')) return false;
  const rest = trimmed.slice(6);
  const suffix = `:${model}`;
  if (rest.length <= suffix.length) return false;
  const tail = rest.slice(rest.length - suffix.length);
  if (tail.toLowerCase() !== suffix.toLowerCase()) return false;
  const epSlice = rest.slice(0, rest.length - suffix.length);
  return endpointsEqualCaseSensitivePath(epSlice, ep);
}

/**
 * C14-L02: Mirrors Rust `is_arena_result_all_errors` (`src/arena.rs`) exactly — treats any
 * non-nullish `error` (including empty string `""`) OR case-insensitive `verified_by === "error"`
 * as an execution error!
 */
export function isArenaResultAllErrors(r: {
  tasks?: Array<{ error?: string | null; verified_by?: string | null }>;
}): boolean {
  const tasks = r.tasks || [];
  return (
    tasks.length > 0 &&
    tasks.every(
      (t) =>
        (t.error !== undefined && t.error !== null) ||
        (t.verified_by ?? '').trim().toLowerCase() === 'error'
    )
  );
}

/**
 * C13-M03 + C15-M01: Single monotonic Arena run merger shared across mutation handlers, overview
 * merges, and the durable post-invalidation mutation ledger!
 */
export function mergeSingleArenaRun<
  R extends ArenaRunLike & { id: string; mutation_revision?: number; judge_verdict?: unknown },
>(incoming: R, existing: R | null | undefined): R {
  if (!existing) return incoming;
  const exRev = existing.mutation_revision ?? 0;
  const inRev = incoming.mutation_revision ?? 0;
  if (inRev < exRev) return existing;
  if (inRev > exRev) return incoming;
  return {
    ...existing,
    ...incoming,
    blind_votes: {
      ...(existing.blind_votes || {}),
      ...(incoming.blind_votes || {}),
    },
    judge_verdict: incoming.judge_verdict ?? existing.judge_verdict,
  };
}

export function mergeArenaRunUpdate<
  R extends ArenaRunLike & { id: string; mutation_revision?: number; judge_verdict?: unknown },
  T extends { runs: R[] },
>(prev: T | null, updated: R): T | null {
  if (!prev) return prev;
  const existing = prev.runs.find((r) => r.id === updated.id);
  if (!existing) return prev;
  const nextRun = mergeSingleArenaRun(updated, existing);
  if (nextRun === existing) return prev;
  return {
    ...prev,
    runs: prev.runs.map((r) => (r.id === updated.id ? nextRun : r)),
  };
}

/**
 * C14-M01: Merges an incoming Arena overview snapshot with currently visible/cached runs so an
 * older overview resolving AFTER accepted blind votes or AI Judge verdicts can NEVER downgrade
 * any run's `mutation_revision` or erase newer votes/verdicts!
 */
export function mergeArenaOverviewRuns<
  R extends ArenaRunLike & { id: string; mutation_revision?: number; judge_verdict?: unknown },
  T extends { runs: R[] },
>(incoming: T, current: T | null): T {
  if (!current || !current.runs?.length) return incoming;
  const curById = new Map<string, R>();
  for (const r of current.runs) {
    curById.set(r.id, r);
  }
  const mergedRuns = incoming.runs.map((inRun) => mergeSingleArenaRun(inRun, curById.get(inRun.id)));
  return {
    ...incoming,
    runs: mergedRuns,
  };
}

export function arenaTypedKeysEqual(a: string, b: string): boolean {
  const ta = a.trim();
  const tb = b.trim();
  if (!ta || !tb) return false;
  const la = ta.toLowerCase();
  const lb = tb.toLowerCase();
  if (la.startsWith('local:') && lb.startsWith('local:')) {
    const ra = ta.slice(6);
    const rb = tb.slice(6);
    const rla = la.slice(6);
    const rlb = lb.slice(6);
    if (rla.startsWith('legacy-unknown:') || rlb.startsWith('legacy-unknown:')) {
      return rla === rlb;
    }
    const pa = splitLocalTypedKey(ra);
    const pb = splitLocalTypedKey(rb);
    if (pa && pb) {
      return (
        endpointsEqualCaseSensitivePath(pa[0], pb[0]) &&
        pa[1].trim().toLowerCase() === pb[1].trim().toLowerCase()
      );
    }
    return ra === rb;
  }
  if (la.startsWith('cloud:') && lb.startsWith('cloud:')) {
    return la === lb;
  }
  return ta === tb;
}

function countModelNames(results: ArenaTargetLike[]): Map<string, number> {
  const m = new Map<string, number>();
  for (const r of results) {
    const k = r.model.trim().toLowerCase();
    m.set(k, (m.get(k) || 0) + 1);
  }
  return m;
}

export function resolveArenaBlindVoteKeyForRun(
  rawVote: string | undefined | null,
  run: ArenaRunLike | null | undefined
): string | null {
  if (!rawVote || !run) return null;
  const trimmed = rawVote.trim();
  if (!trimmed) return null;
  if (trimmed.toLowerCase() === 'tie') return 'tie';
  const keys = run.results.map((mr) => ({
    mr,
    key: arenaModelHistoryKey(mr, run.ollama_base),
  }));
  const exact = keys.find((x) => arenaTypedKeyMatchesResult(trimmed, x.mr, run.ollama_base));
  if (exact) return exact.key;
  const lowerTrimmed = trimmed.toLowerCase();
  if (lowerTrimmed.startsWith('local:') || lowerTrimmed.startsWith('cloud:')) {
    return null;
  }
  const bareMatches = keys.filter(
    (x) => x.mr.model.trim().toLowerCase() === lowerTrimmed
  );
  return bareMatches.length === 1 ? bareMatches[0].key : null;
}

export function resolveArenaBlindVoteMatchesTarget(
  rawVote: string | undefined | null,
  mr: ArenaTargetLike,
  run: ArenaRunLike | null | undefined
): boolean {
  const resolved = resolveArenaBlindVoteKeyForRun(rawVote, run);
  if (!resolved || resolved === 'tie' || !run) return false;
  return arenaTypedKeyMatchesResult(resolved, mr, run.ollama_base);
}

function compareOrdinal(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

/**
 * C19-M04 + C20-L02: Single shared trimmed-key blind-vote normalizer reused across global tally,
 * pair tally, and Blind Duel rendering (exact trimmed key wins; non-exact padded aliases
 * kept iff unambiguous; case-insensitive `"tie"` canonicalized to lowercase `"tie"`).
 */
export function normalizeArenaBlindVotes(
  votes: Record<string, string> | undefined | null
): Map<string, string> {
  const exactVotes = new Map<string, string>();
  const aliasVotes = new Map<string, Set<string>>();
  for (const [rawTid, rawWinner] of Object.entries(votes || {})) {
    const tid = rawTid.trim();
    if (!tid) continue;
    const rawW = typeof rawWinner === 'string' ? rawWinner.trim() : '';
    const winner = rawW.toLowerCase() === 'tie' ? 'tie' : rawW;
    if (rawTid === tid) {
      exactVotes.set(tid, winner);
    } else {
      const set = aliasVotes.get(tid) ?? new Set<string>();
      set.add(winner);
      aliasVotes.set(tid, set);
    }
  }
  const normalizedVotes = new Map<string, string>();
  for (const [tid, winner] of exactVotes.entries()) {
    if (winner) normalizedVotes.set(tid, winner);
  }
  for (const [tid, winners] of aliasVotes.entries()) {
    if (!exactVotes.has(tid) && winners.size === 1) {
      const [only] = winners;
      if (only) normalizedVotes.set(tid, only);
    }
  }
  return normalizedVotes;
}

export function resolveNormalizedArenaBlindVote(
  votes: Record<string, string> | undefined | null,
  taskId: string
): string | undefined {
  const tid = taskId.trim();
  if (!tid) return undefined;
  return normalizeArenaBlindVotes(votes).get(tid);
}

/**
 * C20-M03: Detects historical trimmed `task_id` collisions (`"x"` = Sort vs `" x "` = Parse) so
 * distinct prompts NEVER collapse into an invalid duel or accept votes!
 */
function getConflictingTrimmedTaskIds(run: ArenaRunLike | null | undefined): Set<string> {
  const conflicts = new Set<string>();
  if (!run?.results?.length) return conflicts;
  const rawsByCompTid = new Map<string, Set<string>>();
  const rawsByTid = new Map<string, Set<string>>();
  const titlesByTid = new Map<string, Set<string>>();
  for (const mr of run.results) {
    const compKey = arenaModelHistoryKey(mr, run.ollama_base);
    for (const rawTask of mr.tasks || []) {
      const rawId = rawTask.task_id || '';
      const tid = rawId.trim();
      if (!tid) continue;
      const ckTid = `${compKey}\0${tid}`;
      const cr = rawsByCompTid.get(ckTid) ?? new Set<string>();
      cr.add(rawId);
      rawsByCompTid.set(ckTid, cr);
      if (cr.size > 1) conflicts.add(tid);

      const rs = rawsByTid.get(tid) ?? new Set<string>();
      rs.add(rawId);
      rawsByTid.set(tid, rs);

      const title = ((rawTask as { task_title?: string }).task_title || '').trim();
      if (title) {
        const ts = titlesByTid.get(tid) ?? new Set<string>();
        ts.add(title);
        titlesByTid.set(tid, ts);
      }
    }
  }
  for (const [tid, raws] of rawsByTid.entries()) {
    if (raws.size > 1 && (titlesByTid.get(tid)?.size ?? 0) > 1) {
      conflicts.add(tid);
    }
  }
  return conflicts;
}

type TaskOutcomeLike = {
  task_id?: string;
  task_title?: string;
  total_score?: number;
  duration_ms?: number;
  tokens_per_sec?: number;
  output_tokens?: number;
  error?: string | null;
  output_preview?: string | null;
};

function compareDuplicateOutcomes(
  cand: { outcome: TaskOutcomeLike; rowScore: number },
  prev: { outcome: TaskOutcomeLike; rowScore: number }
): number {
  if (cand.rowScore !== prev.rowScore) return cand.rowScore - prev.rowScore;
  const cTot = cand.outcome.total_score ?? 0;
  const pTot = prev.outcome.total_score ?? 0;
  if (cTot !== pTot) return cTot - pTot;
  const cOk = !cand.outcome.error ? 1 : 0;
  const pOk = !prev.outcome.error ? 1 : 0;
  if (cOk !== pOk) return cOk - pOk;
  const cNonEmpty = (cand.outcome.output_preview || '').trim().length > 0 ? 1 : 0;
  const pNonEmpty = (prev.outcome.output_preview || '').trim().length > 0 ? 1 : 0;
  if (cNonEmpty !== pNonEmpty) return cNonEmpty - pNonEmpty;
  const pOrd = compareOrdinal(
    String(cand.outcome.output_preview || ''),
    String(prev.outcome.output_preview || '')
  );
  if (pOrd !== 0) return pOrd;
  const eOrd = compareOrdinal(String(cand.outcome.error || ''), String(prev.outcome.error || ''));
  if (eOrd !== 0) return eOrd;
  const cDur = cand.outcome.duration_ms ?? Infinity;
  const pDur = prev.outcome.duration_ms ?? Infinity;
  if (cDur !== pDur) return pDur - cDur; // shorter duration wins
  const cTps = cand.outcome.tokens_per_sec ?? 0;
  const pTps = prev.outcome.tokens_per_sec ?? 0;
  if (cTps !== pTps) return cTps - pTps;
  const cTok = cand.outcome.output_tokens ?? 0;
  const pTok = prev.outcome.output_tokens ?? 0;
  if (cTok !== pTok) return cTok - pTok;
  return compareOrdinal(JSON.stringify(cand.outcome), JSON.stringify(prev.outcome));
}

function compareDuplicateRep(cand: ArenaTargetLike, prev: ArenaTargetLike): number {
  const cScore = (cand as { overall_score?: number }).overall_score ?? 0;
  const pScore = (prev as { overall_score?: number }).overall_score ?? 0;
  if (cScore !== pScore) return cScore - pScore;
  const cLen = cand.tasks?.length ?? 0;
  const pLen = prev.tasks?.length ?? 0;
  if (cLen !== pLen) return cLen - pLen;
  const mOrd = compareOrdinal(prev.model, cand.model);
  if (mOrd !== 0) return mOrd;
  const epOrd = compareOrdinal(String(prev.endpoint_base || ''), String(cand.endpoint_base || ''));
  if (epOrd !== 0) return epOrd;
  const tsOrd = compareOrdinal(
    String((cand as { tested_at?: string }).tested_at || ''),
    String((prev as { tested_at?: string }).tested_at || '')
  );
  if (tsOrd !== 0) return tsOrd;
  return compareOrdinal(JSON.stringify(cand), JSON.stringify(prev));
}

/**
 * C17-M04 + C18-M04 + C19-M03 + C19-M04 + C20-M02 + C20-M03: Deterministically selects two
 * DISTINCT canonical competitors maximizing shared non-conflicting trimmed `task_id` overlap
 * using strict ordinal code-unit tie-breakers across both outcomes and representatives!
 */
export function selectDistinctBlindDuelPair<M extends ArenaTargetLike>(
  run: { ollama_base?: string | null; results: M[] } | null | undefined
): [M, M] | null {
  if (!run || !run.results?.length) return null;
  const conflicts = getConflictingTrimmedTaskIds(run);
  const repByKey = new Map<string, M>();
  const outcomesByKey = new Map<string, Map<string, { outcome: TaskOutcomeLike; rowScore: number }>>();
  for (const mr of run.results) {
    const k = arenaModelHistoryKey(mr, run.ollama_base);
    const rowScore = (mr as { overall_score?: number }).overall_score ?? 0;
    const prevRep = repByKey.get(k);
    if (!prevRep || compareDuplicateRep(mr, prevRep) > 0) {
      repByKey.set(k, mr);
    }
    const oMap = outcomesByKey.get(k) ?? new Map<string, { outcome: TaskOutcomeLike; rowScore: number }>();
    for (const t of mr.tasks || []) {
      const tid = (t.task_id || '').trim();
      if (!tid || conflicts.has(tid)) continue;
      const cand = { outcome: { ...t, task_id: tid }, rowScore };
      const prev = oMap.get(tid);
      if (!prev || compareDuplicateOutcomes(cand, prev) > 0) {
        oMap.set(tid, cand);
      }
    }
    outcomesByKey.set(k, oMap);
  }
  const byKey = new Map<string, M>();
  const taskIdSets = new Map<string, Set<string>>();
  for (const [k, rep] of repByKey.entries()) {
    const oMap = outcomesByKey.get(k)!;
    const sortedTids = [...oMap.keys()].sort(compareOrdinal);
    byKey.set(k, {
      ...rep,
      tasks: sortedTids.map((tid) => oMap.get(tid)!.outcome),
    });
    taskIdSets.set(k, new Set(sortedTids));
  }
  const sortedKeys = [...byKey.keys()].sort(compareOrdinal);
  if (sortedKeys.length < 2) return null;

  let bestPair: [M, M] | null = null;
  let bestShared = 0;
  let bestScoreSum = -Infinity;
  for (let i = 0; i < sortedKeys.length; i++) {
    const ka = sortedKeys[i];
    const ma = byKey.get(ka)!;
    const sa = taskIdSets.get(ka)!;
    const scoreA = (ma as { overall_score?: number }).overall_score ?? 0;
    for (let j = i + 1; j < sortedKeys.length; j++) {
      const kb = sortedKeys[j];
      const mb = byKey.get(kb)!;
      const sb = taskIdSets.get(kb)!;
      let shared = 0;
      for (const tid of sa) {
        if (sb.has(tid)) shared += 1;
      }
      if (shared < 1) continue;
      const scoreSum = scoreA + ((mb as { overall_score?: number }).overall_score ?? 0);
      if (shared > bestShared || (shared === bestShared && scoreSum > bestScoreSum)) {
        bestShared = shared;
        bestScoreSum = scoreSum;
        bestPair = [ma, mb];
      }
    }
  }
  return bestPair;
}

/**
 * C18-M04 + C19-M04 + C20-M03: Computes Blind Duel tally strictly over the shared non-conflicting
 * trimmed `task_id`s of the selected pair using the shared normalized vote map!
 */
export function computeArenaBlindDuelPairTally<M extends ArenaTargetLike>(
  run: ArenaRunLike | null | undefined,
  pair: [M, M] | null | undefined
): {
  eligibleTaskIds: string[];
  eligibleVotesCount: number;
  counts: Record<string, number>;
  ties: number;
} {
  if (!run || !pair) {
    return { eligibleTaskIds: [], eligibleVotesCount: 0, counts: {}, ties: 0 };
  }
  const [m0, m1] = pair;
  const k0 = arenaModelHistoryKey(m0, run.ollama_base);
  const k1 = arenaModelHistoryKey(m1, run.ollama_base);
  if (arenaTypedKeysEqual(k0, k1)) {
    return { eligibleTaskIds: [], eligibleVotesCount: 0, counts: {}, ties: 0 };
  }
  const conflicts = getConflictingTrimmedTaskIds(run);
  const s0 = new Set((m0.tasks || []).map((t) => (t.task_id || '').trim()).filter((tid) => tid && !conflicts.has(tid)));
  const s1 = new Set((m1.tasks || []).map((t) => (t.task_id || '').trim()).filter((tid) => tid && !conflicts.has(tid)));
  const eligibleTaskIds: string[] = [];
  for (const tid of s0) {
    if (s1.has(tid)) eligibleTaskIds.push(tid);
  }
  const normalizedVotes = normalizeArenaBlindVotes(run.blind_votes);
  const counts: Record<string, number> = {};
  let ties = 0;
  let eligibleVotesCount = 0;
  for (const tid of eligibleTaskIds) {
    const raw = normalizedVotes.get(tid);
    if (!raw) continue;
    if (raw === 'tie') {
      ties += 1;
      eligibleVotesCount += 1;
    } else if (resolveArenaBlindVoteMatchesTarget(raw, m0, run)) {
      counts[k0] = (counts[k0] || 0) + 1;
      eligibleVotesCount += 1;
    } else if (resolveArenaBlindVoteMatchesTarget(raw, m1, run)) {
      counts[k1] = (counts[k1] || 0) + 1;
      eligibleVotesCount += 1;
    }
  }
  return { eligibleTaskIds, eligibleVotesCount, counts, ties };
}

export function computeArenaBlindTally(run: ArenaRunLike | null | undefined): {
  totalVotes: number;
  counts: Record<string, number>;
  ties: number;
} {
  if (!run) return { totalVotes: 0, counts: {}, ties: 0 };
  const votes = run.blind_votes || {};
  const conflicts = getConflictingTrimmedTaskIds(run);
  // C15-M04: Preserve absent legacy `tasks` metadata when backend marks `legacy_tasks_omitted: true`!
  const hasTaskMetadata = run.results.some((r) => Array.isArray(r.tasks) && !r.legacy_tasks_omitted);
  const validTaskIds = new Set<string>();
  const taskIdsByTarget = new Map<string, Set<string>>();
  const competitorsByTask = new Map<string, Set<string>>();
  const distinctCanonicalKeys = new Set<string>();
  for (const r of run.results) {
    const k = arenaModelHistoryKey(r, run.ollama_base);
    distinctCanonicalKeys.add(k);
    if (hasTaskMetadata) {
      // C15-M07: UNION task IDs per canonical competitor so unequal duplicate rows are order-independent!
      const tset = taskIdsByTarget.get(k) ?? new Set<string>();
      for (const t of r.tasks || []) {
        const tid = (t.task_id || '').trim();
        if (tid && !conflicts.has(tid)) {
          validTaskIds.add(tid);
          tset.add(tid);
          const cset = competitorsByTask.get(tid) ?? new Set<string>();
          cset.add(k);
          competitorsByTask.set(tid, cset);
        }
      }
      taskIdsByTarget.set(k, tset);
    }
  }
  // C18-M04: Duplicate-only runs (fewer than 2 distinct canonical competitors) cannot yield valid duel tallies!
  if (distinctCanonicalKeys.size < 2) {
    return { totalVotes: 0, counts: {}, ties: 0 };
  }
  const normalizedVotes = normalizeArenaBlindVotes(votes);
  const counts: Record<string, number> = {};
  let ties = 0;
  let totalVotes = 0;
  for (const [tid, raw] of normalizedVotes.entries()) {
    // C12-M09 + C18-M04: Filter out votes whose task_id doesn't exist or lacks >= 2 distinct competitors!
    if (hasTaskMetadata && (!validTaskIds.has(tid) || (competitorsByTask.get(tid)?.size ?? 0) < 2)) continue;
    const resolved = resolveArenaBlindVoteKeyForRun(raw, run);
    if (resolved === 'tie') {
      totalVotes += 1;
      ties += 1;
    } else if (resolved) {
      if (hasTaskMetadata && !taskIdsByTarget.get(resolved)?.has(tid)) continue;
      totalVotes += 1;
      counts[resolved] = (counts[resolved] || 0) + 1;
    }
  }
  return { totalVotes, counts, ties };
}

export function resolveArenaJudgeEntry<V>(
  map: Record<string, V> | undefined | null,
  mr: ArenaTargetLike,
  run: ArenaRunLike | null | undefined
): V | undefined {
  if (!map || !run) return undefined;
  const targetKey = arenaModelHistoryKey(mr, run.ollama_base);
  if (Object.prototype.hasOwnProperty.call(map, targetKey)) {
    return map[targetKey];
  }
  for (const [k, v] of Object.entries(map)) {
    if (arenaTypedKeyMatchesResult(k, mr, run.ollama_base)) return v;
  }
  // Legacy bare model fallback ONLY when unambiguous within this run!
  const counts = countModelNames(run.results);
  const bareLower = mr.model.trim().toLowerCase();
  if ((counts.get(bareLower) || 0) !== 1) return undefined;
  for (const [k, v] of Object.entries(map)) {
    const t = k.trim();
    const tl = t.toLowerCase();
    if (!tl.startsWith('local:') && !tl.startsWith('cloud:') && tl === bareLower) {
      return v;
    }
  }
  return undefined;
}

/**
 * N-L01 + C10-L02 + C11-L02: Pure Hugging Face search & background-refresh coordinator keeping
 * manual-search loading ownership (`manualSeq`) strictly separate from result ordering (`resultSeq`
 * + `lastCommittedSeq`) AND tracking which query produced the displayed results (`resultsQuery`):
 * - Overlapping auto-refresh can NEVER strand the Search button disabled (`N-L01`),
 * - A failed background auto-refresh (`gems === null`) NEVER wipes successful manual search results (`C10-L02`), AND
 * - A failed NEW manual query (`gamma`) clears stale results from an earlier query (`beta`) so the UI
 *   never displays results belonging to a different query (`C11-L02`)!
 */
export interface HfSearchState<G = unknown> {
  query: string;
  resultsQuery: string;
  results: G[] | null;
  searching: boolean;
  resultSeq: number;
  lastCommittedSeq: number;
  manualSeq: number;
}

export function createHfSearchState<G = unknown>(): HfSearchState<G> {
  return {
    query: '',
    resultsQuery: '',
    results: null,
    searching: false,
    resultSeq: 0,
    lastCommittedSeq: 0,
    manualSeq: 0,
  };
}

export function startManualHfSearch<G>(
  state: HfSearchState<G>,
  rawQuery: string
): { next: HfSearchState<G>; query: string; resultSeq: number; manualSeq: number } | null {
  const q = rawQuery.trim();
  if (!q) return null;
  const resultSeq = state.resultSeq + 1;
  const manualSeq = state.manualSeq + 1;
  return {
    next: { ...state, query: q, searching: true, resultSeq, manualSeq },
    query: q,
    resultSeq,
    manualSeq,
  };
}

export function startAutoHfRefresh<G>(
  state: HfSearchState<G>
): { next: HfSearchState<G>; query: string; resultSeq: number } | null {
  const q = state.query.trim();
  if (state.results === null || !q) return null;
  const resultSeq = state.resultSeq + 1;
  return {
    next: { ...state, resultSeq },
    query: q,
    resultSeq,
  };
}

export function settleManualHfSearch<G>(
  state: HfSearchState<G>,
  query: string,
  resultSeq: number,
  manualSeq: number,
  gems: G[] | null
): HfSearchState<G> {
  const acceptResults =
    gems !== null &&
    resultSeq > state.lastCommittedSeq &&
    state.query.trim() === query;
  const clearLoading = state.manualSeq === manualSeq;
  // C11-L02: If the latest manual search for a NEW query fails, clear mismatched results belonging
  // to an earlier query instead of displaying stale results under the new query text!
  const clearMismatchedOnFail =
    gems === null &&
    clearLoading &&
    state.query.trim() === query &&
    state.results !== null &&
    state.resultsQuery !== query;
  return {
    ...state,
    results: acceptResults ? gems : clearMismatchedOnFail ? null : state.results,
    resultsQuery: acceptResults ? query : clearMismatchedOnFail ? '' : state.resultsQuery,
    lastCommittedSeq: acceptResults ? resultSeq : state.lastCommittedSeq,
    searching: clearLoading ? false : state.searching,
  };
}

export function settleAutoHfRefresh<G>(
  state: HfSearchState<G>,
  query: string,
  resultSeq: number,
  gems: G[] | null
): HfSearchState<G> {
  // C10-L02: A failed automatic background refresh (`gems === null`) MUST NEVER wipe successful results!
  if (
    gems === null ||
    resultSeq <= state.lastCommittedSeq ||
    state.results === null ||
    state.query.trim() !== query
  ) {
    return state;
  }
  return { ...state, results: gems, resultsQuery: query, lastCommittedSeq: resultSeq };
}

export function clearHfSearchState<G>(state: HfSearchState<G>): HfSearchState<G> {
  const nextSeq = state.resultSeq + 1;
  return {
    query: '',
    resultsQuery: '',
    results: null,
    searching: false,
    resultSeq: nextSeq,
    lastCommittedSeq: nextSeq,
    manualSeq: state.manualSeq + 1,
  };
}

function isTerminalInstallState(state: string | undefined): boolean {
  return state === 'done' || state === 'error';
}

/**
 * M-08 + M3: Durable, restart-aware monotonic installation-job merger preventing:
 * - Same-job terminal (`done`/`error`) regression back to `running`
 * - Stale instantaneous activation A overwriting newer instantaneous activation B
 * - Stale snapshot or retired daemon `instance_id` A overwriting a newer daemon B
 * - Same-instance revision `0` (idle) overwriting revision `>= 1` (running/done)
 */
export function mergeInstallJobState(
  prev: InstallJobState | undefined,
  incoming: InstallJobState,
  opts?: { staleSnapshot?: boolean; retiredInstanceIds?: ReadonlySet<string> }
): InstallJobState {
  if (!prev) return incoming;

  const prevInst = (prev.instance_id || '').trim();
  const inInst = (incoming.instance_id || '').trim();
  if (prevInst && inInst && prevInst !== inInst) {
    // M3: Reject cross-instance transitions when incoming snapshot is stale OR from an already-retired daemon!
    if (opts?.staleSnapshot || opts?.retiredInstanceIds?.has(inInst)) {
      return prev;
    }
    return incoming;
  }

  // Within the same daemon instance, monotonic `revision` (including `0` as the valid ordered
  // initial state!) orders EVERY state change — preventing `(B, rev 0, idle)` from regressing `(B, rev 1, running)`!
  const prevHasRev = typeof prev.revision === 'number' && Number.isFinite(prev.revision);
  const inHasRev = typeof incoming.revision === 'number' && Number.isFinite(incoming.revision);
  if (prevHasRev && inHasRev) {
    const prevRev = prev.revision as number;
    const inRev = incoming.revision as number;
    if (prevInst || inInst || prevRev > 0 || inRev > 0) {
      if (inRev < prevRev) return prev;
      if (inRev === prevRev) {
        if (isTerminalOrSupersededJob(prev) && !isTerminalOrSupersededJob(incoming)) {
          return prev;
        }
        if (prev.state === 'running' && incoming.state === 'running' && incoming.percent < prev.percent) {
          return prev;
        }
        if (opts?.staleSnapshot) {
          return prev;
        }
      }
      return incoming;
    }
  }

  // C19-L03: Check demonstrably newer `job_id` BEFORE the revisionless terminal fallback so
  // `daemon B job 1 done (no rev)` -> `daemon B job 2 running rev 3` is permitted while
  // `done (no rev)` -> `idle rev 0` remains blocked!
  const prevId = prev.job_id ?? 0;
  const inId = incoming.job_id ?? 0;

  if (prevId > 0 && inId > 0) {
    if (inId < prevId) return prev;
    if (inId > prevId) return incoming;
    if (isTerminalOrSupersededJob(prev) && !isTerminalOrSupersededJob(incoming)) {
      return prev;
    }
    if (prev.state === 'running' && incoming.state === 'running' && incoming.percent < prev.percent) {
      return prev;
    }
  }

  // C18-M01: A revisionless terminal/superseded job MUST NOT regress to a non-terminal job (e.g. idle rev 0)!
  if (!prevHasRev && isTerminalOrSupersededJob(prev) && !isTerminalOrSupersededJob(incoming)) {
    return prev;
  }

  if (opts?.staleSnapshot) {
    if (isTerminalOrSupersededJob(prev)) {
      return prev;
    }
    if (prevId > 0 && inId === 0) {
      return prev;
    }
    if (prev.state === 'running' && incoming.state === 'running' && incoming.percent < prev.percent) {
      return prev;
    }
  }

  return incoming;
}

/**
 * L-04: Consistent PT/EN feedback formatter driven by structured backend `outcome_code`
 * across BOTH HTTP activation responses (`LocalModelExplorer`) AND SSE events (`App`).
 */
export function formatInstallJobFeedback(
  job: InstallJobState,
  locale: Locale,
  fallbackDisplayName?: string,
  fallbackBackend?: string
): string {
  const isEn = locale === 'en';
  const name = job.model_name || fallbackDisplayName || '';
  const bk = job.backend || fallbackBackend || '';
  const code = job.outcome_code;

  switch (code) {
    case 'activation_superseded':
      // F-M03: Suppress stale success toast when a newer activation already won!
      return '';
    case 'magnitude_ready':
      return isEn
        ? `Coder lane configuration saved (Magnitude · ${name || 'model'} · ready).`
        : `Configuração da faixa Coder salva (Magnitude · ${name || 'modelo'} · pronto).`;
    case 'magnitude_model_missing':
      return isEn
        ? `Magnitude is online, but ${name || 'the selected model'} is missing from /models. Run \`magnitude pull ${name || '<model>'}\`.`
        : `Magnitude está online, mas ${name || 'o modelo'} não consta em /models. Rode \`magnitude pull ${name || '<modelo>'}\`.`;
    case 'magnitude_offline':
      return isEn
        ? `Coder lane configuration saved (Magnitude · ${name || 'model'} — daemon offline; start with \`magnitude serve\`).`
        : `Configuração da faixa Coder salva (Magnitude · ${name || 'modelo'} — daemon offline; inicie com \`magnitude serve\`).`;
    case 'coder_ready':
      return isEn
        ? `Coder lane (${bk || 'local'}) ready with ${name || 'model'}.`
        : `Faixa Coder (${bk || 'local'}) pronta com ${name || 'modelo'}.`;
    case 'coder_configured':
      return isEn
        ? `Coder lane (${bk || 'local'}) saved with ${name || 'model'}. Verify your local server is online with the model loaded.`
        : `Faixa Coder (${bk || 'local'}) salva com ${name || 'modelo'}. Verifique se o servidor local está online com o modelo carregado.`;
    case 'ollama_activated':
      return isEn
        ? `Local model activated: ${name || 'model'}.`
        : `Modelo local ativado: ${name || 'modelo'}.`;
    case 'ollama_downloaded':
      return isEn
        ? `${name || 'Local model'} downloaded and activated as your free local AI.`
        : `${name || 'Modelo local'} instalado e ativado como sua IA local gratuita.`;
    case 'qwen4_configured':
      return isEn
        ? `${name || 'Qwen4-35B Coding (Fable-5)'} configured as your local AI (loads on demand on your local engine).`
        : `${name || 'Qwen4-35B Coding (Fable-5)'} agora é sua IA local ativa (carrega sob demanda no motor local).`;
    case 'qwen4_ready':
      return isEn
        ? `${name || 'Qwen4-35B Coding (Fable-5)'} is ready on your local engine.`
        : `${name || 'Qwen4-35B Coding (Fable-5)'} está pronto no motor local.`;
    case 'install_error':
      if (!isEn) return job.message || 'Erro na instalação do modelo.';
      return job.message
        ? `Model installation failed${name ? ` (${name})` : ''}: ${job.message}`
        : `Model installation failed${name ? ` (${name})` : ''}.`;
    default:
      break;
  }

  // Fallback for legacy payloads without `outcome_code`: distinguish pending model vs offline daemon!
  const stepL = (job.step || '').toLowerCase();
  const msgL = (job.message || '').toLowerCase();
  const isMag = bk === 'magnitude' || stepL.includes('magnitude');
  if (isMag) {
    if (stepL.includes('pronta') || stepL.includes('ready')) {
      return isEn
        ? `Coder lane configuration saved (Magnitude · ${name || 'model'} · ready).`
        : job.message || `Configuração da faixa Coder salva (Magnitude · ${name || 'modelo'} · pronto).`;
    }
    if (stepL.includes('pendente') || stepL.includes('missing') || msgL.includes('magnitude pull')) {
      return isEn
        ? `Magnitude is online, but ${name || 'the selected model'} is missing from /models. Run \`magnitude pull ${name || '<model>'}\`.`
        : job.message || `Magnitude online, mas modelo pendente em /models.`;
    }
    return isEn
      ? `Coder lane configuration saved (Magnitude · ${name || 'model'} — daemon offline; start with \`magnitude serve\`).`
      : job.message || `Configuração da faixa Coder salva (Magnitude · ${name || 'modelo'} — offline até rodar magnitude serve).`;
  }
  if (job.state === 'error') {
    return isEn
      ? `Model installation failed${job.message ? `: ${job.message}` : '.'}`
      : job.message || 'Erro na instalação do modelo.';
  }
  if (job.state === 'done') {
    return isEn
      ? `Local model activated${name ? `: ${name}` : ''}.`
      : job.message || `Modelo local ativado${name ? `: ${name}` : ''}.`;
  }
  return isEn
    ? `Installing/activating ${name || 'model'}…`
    : job.message || `Instalando/ativando ${name || 'modelo'}…`;
}

/**
 * C12-H01 + C12-M13: Immutable catalog install/uninstall target identity helpers.
 * - Binds uninstall confirmation strictly to `(modelId, sourceRef, backend, canonical endpoint)`
 *   so a background catalog refresh swapping `/Team/v1` -> `/team/v1` clears the armed confirmation
 *   instead of transferring destructive intent to another Ollama gateway!
 * - Omits `endpoint` on BOTH install and uninstall for managed Qwen4 (`llama_server_qwen4`) so
 *   managed filesystem operations never send an extraneous `:8080/v1` hint!
 */
export interface CatalogActionTargetLike {
  id: string;
  source_ref?: string | null;
  install_method?: string | null;
  recommended_backend?: string | null;
  target_endpoint?: string | null;
  installed_tag?: string | null;
  already_installed?: boolean;
}

export interface PendingUninstallConfirmation {
  readonly modelId: string;
  readonly sourceRef: string;
  readonly backend: string;
  readonly installedTag?: string;
  readonly deleteTargetId: string;
  readonly endpoint?: string;
}

function preserveRawControlOrTrim(raw: string | null | undefined): string {
  if (!raw) return '';
  return hasEndpointControlChars(raw) ? raw : raw.trim();
}

function isManagedQwen4Target(m: CatalogActionTargetLike): boolean {
  // C13-M01: Rely strictly on explicit `install_method` / backend metadata — NEVER match Ollama `qwen4`!
  const method = (m.install_method || '').trim().toLowerCase();
  if (method) return method === 'llama_server_qwen4';
  const rec = (m.recommended_backend || '').trim().toLowerCase();
  if (rec === 'ollama' || rec === 'magnitude') return false;
  const idLower = m.id.trim().toLowerCase();
  return idLower === 'qwen4-fable5' || rec === 'llama-server' || rec === 'llama_server_qwen4';
}

function normalizedCatalogBackend(m: CatalogActionTargetLike): string {
  if (isManagedQwen4Target(m)) return 'llama-server';
  const rec = (m.recommended_backend || '').trim().toLowerCase();
  const inst = (m.install_method || '').trim().toLowerCase();
  if (inst === 'magnitude' || rec === 'magnitude') return 'magnitude';
  return rec || inst || 'ollama';
}

export function buildCatalogInstallOptions(m: CatalogActionTargetLike): {
  backend?: string;
  endpoint?: string;
} {
  const isManagedQwen4 = isManagedQwen4Target(m);
  const backend = normalizedCatalogBackend(m);
  if (isManagedQwen4) {
    return { backend };
  }
  const ep = preserveRawControlOrTrim(m.target_endpoint);
  return ep ? { backend, endpoint: ep } : { backend };
}

/**
 * C14-H01: True ONLY when a catalog row has a safe, unambiguous destructive disk target.
 * - Magnitude rows are never deleted via Studio disk uninstall.
 * - Ollama rows MUST expose an exact resolved `installed_tag` (ambiguous multi-tag inventory fails closed!).
 */
export function canUninstallCatalogModel(m: CatalogActionTargetLike | null | undefined): boolean {
  if (!m || !m.already_installed) return false;
  if (isManagedQwen4Target(m)) return true;
  const backend = normalizedCatalogBackend(m);
  if (backend === 'magnitude') return false;
  if (backend === 'ollama') {
    return Boolean(m.installed_tag && m.installed_tag.trim().length > 0);
  }
  return false;
}

/**
 * C14-M06: Resolves the exact target ID submitted by catalog Use / Download actions.
 * For installed Ollama models, submits the exact resolved `installed_tag` (or `null` if ambiguous
 * so activation cannot silently pick an inventory-order-dependent tag!).
 */
export function resolveCatalogInstallTargetId(m: CatalogActionTargetLike): string | null {
  if (isManagedQwen4Target(m)) return m.id;
  const backend = normalizedCatalogBackend(m);
  if (backend === 'ollama' && m.already_installed) {
    const exact = m.installed_tag?.trim();
    return exact ? exact : null;
  }
  return m.id;
}

export function createPendingUninstallConfirmation(
  m: CatalogActionTargetLike
): PendingUninstallConfirmation | null {
  // C14-H01: Refuse to arm an unbound tagless confirmation for ambiguous Ollama inventory!
  if (!canUninstallCatalogModel(m)) return null;
  const isManagedQwen4 = isManagedQwen4Target(m);
  const backend = normalizedCatalogBackend(m);
  const installedTag = m.installed_tag?.trim() || undefined;
  const deleteTargetId = !isManagedQwen4 && installedTag ? installedTag : m.id;
  const ep = !isManagedQwen4 ? preserveRawControlOrTrim(m.target_endpoint) : '';
  const tuple: PendingUninstallConfirmation = {
    modelId: m.id,
    sourceRef: (m.source_ref || m.id).trim(),
    backend,
    ...(installedTag ? { installedTag } : {}),
    deleteTargetId,
    ...(ep ? { endpoint: ep } : {}),
  };
  return Object.freeze(tuple);
}

export function matchesPendingUninstallConfirmation(
  pending: PendingUninstallConfirmation | null | undefined,
  m: CatalogActionTargetLike | null | undefined
): boolean {
  if (!pending || !m || !canUninstallCatalogModel(m)) return false;
  if (pending.modelId !== m.id) return false;
  if (pending.sourceRef !== (m.source_ref || m.id).trim()) return false;
  const backend = normalizedCatalogBackend(m);
  if (pending.backend !== backend) return false;
  // C13-H01 + C14-H01: Require exact non-empty installed-tag equality for Ollama so rotation & ambiguity clear confirmation!
  const pendingTag = (pending.installedTag || '').trim().toLowerCase();
  const currentTag = (m.installed_tag || '').trim().toLowerCase();
  if (backend === 'ollama' && (!pendingTag || !currentTag)) return false;
  if (pendingTag !== currentTag) return false;
  const targetEp = !isManagedQwen4Target(m) ? preserveRawControlOrTrim(m.target_endpoint) : '';
  const pendingEp = preserveRawControlOrTrim(pending.endpoint);
  if (!pendingEp && !targetEp) return true;
  if (!pendingEp || !targetEp) return false;
  if (hasEndpointControlChars(pendingEp) || hasEndpointControlChars(targetEp)) {
    return pendingEp === targetEp;
  }
  return endpointsEqualCaseSensitivePath(pendingEp, targetEp);
}

export function reconcilePendingUninstallAfterCatalogRefresh(
  pending: PendingUninstallConfirmation | null,
  models: CatalogActionTargetLike[] | null | undefined
): PendingUninstallConfirmation | null {
  if (!pending) return null;
  if (!models || models.length === 0) return null;
  const stillPresent = models.some(
    (m) => Boolean(m.already_installed) && matchesPendingUninstallConfirmation(pending, m)
  );
  return stillPresent ? pending : null;
}

/**
 * P1-05: Translate backend PT adaptive / resource-envelope / subscription-portfolio copy cleanly to EN.
 * Uses callback replacers for monetary templates so `$` + capture group never collides with JS `$$` escaping.
 */
export function translateAdaptiveText(raw: string | null | undefined, isEn: boolean): string {
  if (!raw) return '';
  const cleaned = raw.replace(/\+-(\d+)/g, '-$1');
  if (!isEn) {
    // Cycle 4: Humanize backend PT "Envelope" jargon consistently in PT too!
    return cleaned
      .replace(/Envelope de recursos ativo protegeu seu PC:/gi, 'Limites do computador protegeram seu PC:')
      .replace(/Envelope de recursos/gi, 'Limites do computador')
      .replace(/Dentro do envelope\s*\(/gi, 'Dentro dos limites (')
      .replace(/Envelope dentro do teto/gi, 'Dentro dos limites')
      .replace(/Envelope pausou/gi, 'Limites pausaram');
  }
  // Run full-sentence backend templates FIRST so small token rules never fragment them!
  return cleaned
    .replace(
      /Envelope de recursos ativo protegeu seu PC:\s*(.+?)\.\s*Escalada de complexidade pausada automaticamente até liberar folga\.?/gi,
      'Active computer limits protected your PC: $1. Complexity scaling paused automatically until headroom recovers.'
    )
    .replace(/Escalada pausada\s*—\s*/gi, 'Scaling paused — ')
    .replace(/Dentro do envelope\s*\(/gi, 'Within computer limits (')
    .replace(/([\d.,]+)\s*GB RAM livre/gi, '$1 GB free RAM')
    .replace(
      /RAM livre \(([^)]+)\) abaixo do piso \(([^)]+)\)/gi,
      'Free RAM ($1) below floor ($2)'
    )
    .replace(
      /RAM livre abaixo do piso \(([^)]+)\)/gi,
      'Free RAM below floor ($1)'
    )
    .replace(
      /GPU ocupada externamente em (\d+%)\s*\(teto (\d+%)\)/gi,
      'GPU busy externally at $1 (cap $2)'
    )
    .replace(
      /VRAM (?:ocupada )?em (\d+%)\s*\(teto (\d+%)\)/gi,
      'VRAM at $1 (cap $2)'
    )
    .replace(
      /CPU (?:ocupada )?em (\d+%)\s*\(teto (\d+%)\)/gi,
      'CPU at $1 (cap $2)'
    )
    .replace(
      /Cobre (\d+%) do seu volume real \(com GPU local \+ relay\) e economiza US\$\s*([\d.,]+)\/mês \(US\$\s*([\d.,]+)\/ano\) frente ao plano atual\.?/gi,
      (_, pct, mo, yr) =>
        `Covers ${pct} of your actual volume (with local GPU + relay) and saves $${mo}/mo ($${yr}/yr) vs. your current plan.`
    )
    .replace(
      /Trio escalonado \((\d+) resets\/sem\):\s*cobre (\d+%) do uso com força máxima por dólar \(([^)]+)\)\.?/gi,
      'Staggered trio ($1 resets/wk): covers $2 of usage with maximum value per dollar ($3).'
    )
    .replace(
      /Cobertura total \((\d+%)\) para picos pesados paralelos nos 3 provedores \(([^)]+)\)\.?/gi,
      'Full coverage ($1) for heavy parallel peaks across all 3 providers ($2).'
    )
    .replace(
      /Cobre (\d+%) da demanda real atual \(([^)]+)\)\s*—\s*ideal se intensificar offload na GPU local\.?/gi,
      'Covers $1 of current real demand ($2) — ideal if you increase local GPU offload.'
    )
    .replace(
      /Seu volume real \(US\$\s*([\d.,]+)\/30d em API\) justifica planos altos\s*—\s*mesmo assim, o slider abaixo mostra o combo ótimo para qualquer teto mensal entre US\$ 20 e US\$ 600\.?/gi,
      (_, vol) =>
        `Your actual volume ($${vol}/30d in API equivalent) justifies higher tiers — use the slider below to find the optimal bundle for any monthly cap between $20 and $600.`
    )
    .replace(
      /Janela Use-ou-Perca:\s*(.+?) reseta em ([^(]+)\(([^)]+)\) com (\d+%) livre\s*—\s*concentre o trabalho pesado nele antes de virar!?/gi,
      'Use-or-Lose window: $1 resets in $2($3) with $4 free — focus heavy work there before reset!'
    )
    .replace(
      /Semana equilibrada nos (\d+) provedores \((\d+) dias de reset escalonados\)\s*·\s*Maior folga agora:\s*(.+?)\s*\((\d+%) livre\)\.?/gi,
      'Balanced week across $1 providers ($2 staggered reset days) · Most headroom now: $3 ($4 free).'
    )
    .replace(
      /Estimativa local \(([^)]+)\)\s*—\s*clique em Sincronizar para informar a % real do seu painel e calibrar este plano\.?/gi,
      'Local estimate ($1) — click Sync to enter your real plan % and calibrate.'
    )
    .replace(
      /Sonda manual em (L\d+) iniciada\s*—\s*próxima tarefa do ([^p]+?) pode testar esse degrau\.?/gi,
      'Manual probe at $1 started — the next $2 task can test this level.'
    )
    .replace(
      /GPU livre há (\S+) com IA ativa\s*—\s*sonda automática (L\d+) aberta para retomar offload\.?/gi,
      'GPU idle for $1 with an active AI — automatic $2 probe opened to resume offload.'
    )
    .replace(
      /Sua GPU local ficou livre (\d+%) do tempo enquanto (\d+) IA\(s\) trabalhava\(m\) em paralelo\s*—\s*o Auto-Dialer está liberando sondas graduais \(\+1 degrau\) dentro do seu teto\.?/gi,
      'Your local GPU stayed idle $1 of the time while $2 AI(s) were working in parallel — Auto-Dialer is releasing gradual probes (+1 level) within your cap.'
    )
    .replace(
      /Melhor ponto econômico comprovado até agora:\s*(.+?) em (L\d+) \(\+US\$\s*([\d.,]+) líquidos\/task · (\d+%) 1ª passagem em (\d+) jobs\)\.?/gi,
      (_, label, lvl, net, fp, jobs) =>
        `Best proven economic sweet spot so far: ${label} at ${lvl} (+$${net} net/task · ${fp} 1st-pass across ${jobs} jobs).`
    )
    .replace(
      /Fronteira atingida em (.+?):\s*custo de revisão\/falhas superou a economia \(ROI US\$\s*([-\d.,]+)\/task\)\s*—\s*mantenha este par um degrau abaixo\.?/gi,
      (_, pair, roi) =>
        `Frontier reached at ${pair}: review/failure cost exceeded savings (ROI $${roi}/task) — keep this pair one level lower.`
    )
    .replace(
      /Detector automático de retrabalho interceptou (\d+) correção\(ões\) direta\(s\) pós-worker e descontou o custo real de revisão do ROI líquido\.?/gi,
      'Automatic rework detector caught $1 direct post-worker fix(es) and deducted actual review cost from net ROI.'
    )
    .replace(
      /(\d+) provedor\(es\) com sonda de complexidade aberta\s*—\s*próximos jobs calibrarão automaticamente a fronteira real\.?/gi,
      '$1 provider(s) with an active complexity probe — upcoming jobs will calibrate the real frontier automatically.'
    )
    .replace(
      /Conforme Claude, Codex e Antigravity delegam tarefas locais, o Equinox traça a curva real Complexidade × ROI Líquido e calibra cada provedor individualmente\.?/gi,
      'As Claude, Codex, and Antigravity offload local tasks, Equinox plots the real Complexity × Net ROI curve and calibrates each provider individually.'
    )
    // Token & phrase rules (run AFTER full-sentence templates!)
    .replace(/Telemetria real/gi, 'Live telemetry')
    .replace(/Calibrado/gi, 'Calibrated')
    .replace(/Estimado/gi, 'Estimated')
    .replace(/Reportado MCP/gi, 'MCP reported')
    .replace(/Cota crítica/gi, 'Critical quota')
    .replace(/Poupe cota/gi, 'Save quota')
    .replace(/Ritmo ok/gi, 'On track')
    .replace(/No ritmo/gi, 'On pace')
    .replace(/Use ou perca/gi, 'Use or lose')
    .replace(/Folga semanal/gi, 'Weekly surplus')
    .replace(/Consumo alinhado ao calendário/gi, 'Usage aligned with weekly schedule')
    .replace(/(\d+%)\s+usado\s*·\s*(\d+%)\s+da semana/gi, '$1 used · $2 of week')
    .replace(/da semana/gi, 'of week')
    .replace(/\busado\b/gi, 'used')
    .replace(/Seu combo atual já está no ponto ótimo/gi, 'Your current bundle is already optimal')
    .replace(/economia potencial de/gi, 'potential savings of')
    .replace(/economizando/gi, 'saving')
    .replace(/absorvidos pela GPU local, o combo ótimo sai por/gi, 'absorbed by local GPU, the optimal bundle is')
    .replace(/o combo ótimo sai por/gi, 'the optimal bundle is')
    .replace(/absorvidos pela GPU local/gi, 'absorbed by local GPU')
    .replace(/cobre\s+(\d+%)\s+da demanda real atual/gi, 'covers $1 of current real demand')
    .replace(/cobre\s+(\d+%)\s+da demanda e poupa/gi, 'covers $1 of demand and saves')
    .replace(/cobre\s+(\d+%)\s+da demanda/gi, 'covers $1 of demand')
    .replace(/\breal atual\b/gi, 'current actual')
    .replace(/e poupa/gi, 'and saves')
    .replace(/ideal se intensificar offload na GPU local/gi, 'ideal if you increase local GPU offload')
    .replace(/GPU (?:livre|free) em (\d+%)/gi, 'GPU idle $1')
    .replace(/do tempo com/gi, 'of the time with')
    .replace(/do tempo/gi, 'of the time')
    .replace(/US\$\s*/g, '$')
    .replace(/Abaixo do teto/gi, 'Under budget')
    .replace(/Dentro do teto/gi, 'Within budget')
    .replace(/Acima do teto/gi, 'Above cap')
    .replace(/Manteve nível/gi, 'Kept level')
    .replace(/Subiu para/gi, 'Stepped up to')
    .replace(/Recuou para/gi, 'Stepped down to')
    .replace(/Estabilizou em/gi, 'Stabilized at')
    .replace(/sem retrabalho/gi, 'with zero rework')
    .replace(/retrabalho detectado/gi, 'rework detected')
    .replace(/próxima tarefa/gi, 'next task')
    .replace(/retomar offload/gi, 'resume offload')
    .replace(/esse degrau/gi, 'this level')
    .replace(/\bdegrau\b/gi, 'level')
    .replace(/\bcom (\d+%)\s+de acerto/gi, 'with $1 accuracy')
    .replace(/por tarefa/gi, 'per task')
    .replace(/Recomendado/gi, 'Recommended')
    .replace(/Mais enxuto/gi, 'Leanest')
    .replace(/Máx\. por dólar/gi, 'Max per dollar')
    .replace(/Estratégia/gi, 'Strategy')
    .replace(/Priorize/gi, 'Prioritize')
    .replace(/Poupe/gi, 'Save')
    .replace(/com GPU local \+ passagem de bastão/gi, 'with local GPU + handoffs')
    .replace(/livre, reset em/gi, 'free, resets in')
    .replace(/Limite semanal próximo/gi, 'Approaching weekly limit')
    .replace(/faltando ([^p]+) p\/ reset/gi, 'with $1 until reset')
    .replace(/delegue à GPU local ou passe bastão para/gi, 'offload to local GPU or hand off to')
    .replace(/Queimando ([+-]?\d+) pts acima do ritmo da semana/gi, 'Burning $1 pts above weekly pace')
    .replace(/Ritmo em ([+-]?\d+) pts acima do esperado na semana/gi, 'Pacing $1 pts above weekly target')
    .replace(/Ritmo em (\d+) pts abaixo do esperado na semana/gi, 'Pacing $1 pts below weekly target')
    .replace(/sub[a-z]* offload local e desvie tarefas pesadas para/gi, 'increase local offload and route heavy tasks to')
    .replace(/Reseta em/gi, 'Resets in')
    .replace(/com (\d+%) da cota semanal livre — PRIORIZE agora para não desperdiçar cota paga!/gi, 'with $1 weekly quota free — PRIORITIZE now to avoid unused quota!')
    .replace(/\bSeg\b/g, 'Mon')
    .replace(/\bTer\b/g, 'Tue')
    .replace(/\bQua\b/g, 'Wed')
    .replace(/\bQui\b/g, 'Thu')
    .replace(/\bSex\b/g, 'Fri')
    .replace(/\bSáb\b/g, 'Sat')
    .replace(/\bDom\b/g, 'Sun')
    .replace(/livre/gi, 'free')
    .replace(/\/mês/gi, '/mo')
    .replace(/\/ano/gi, '/yr')
    .replace(/Escalada pausada — GPU ocupada externamente em/gi, 'Scaling paused — GPU externally busy at')
    .replace(/Envelope pausou/gi, 'Computer limits paused')
    .replace(/\(teto /gi, '(cap ')
    .replace(/pronto para calibrar com uso real/gi, 'ready to calibrate with live usage')
    .replace(/custo de revisão\/falhas reduziu ROI líquido/gi, 'review/failure cost reduced net ROI')
    .replace(/ótimo destino para receber tarefas de outros provedores quentes/gi, 'ideal target for overflow tasks from busy providers')
    .replace(/Com seu volume real de/gi, 'With your real volume of')
    .replace(/da demanda real atual/gi, 'of current real demand')
    .replace(/Cobre /g, 'Covers ')
    .replace(/ajustado/gi, 'adjusted')
    .replace(/Com folga/gi, 'Healthy headroom')
    .replace(/Dentro do limite/gi, 'Within budget')
    .replace(/de folga na semana/gi, 'weekly headroom')
    .replace(/folga na semana/gi, 'weekly headroom')
    .replace(/de folga/gi, 'headroom')
    .replace(/GPU livre em/gi, 'GPU idle')
    .replace(/Pronto p\/ calibrar/gi, 'Ready to calibrate')
    .replace(/Enxuto Inteligente/gi, 'Smart Lean')
    .replace(/Máximo por Dólar/gi, 'Max per Dollar')
    .replace(/Melhor Custo-Benefício/gi, 'Best Value')
    .replace(/Codex Grátis/gi, 'Free Codex')
    .replace(/cobertura/gi, 'coverage')
    .replace(/Micro-cirúrgico/gi, 'Micro-surgical')
    .replace(/Padrão Seguro/gi, 'Safe Default')
    .replace(/arquivos/gi, 'files')
    .replace(/arquivo/gi, 'file')
    .replace(/Recuou /g, 'Stepped down ')
    .replace(/Subiu /g, 'Stepped up ')
    .replace(/IA\(s\) ativa\(s\)/gi, 'active AI(s)')
    .replace(/espaço pronto para absorver mais complexidade/gi, 'ready to absorb higher complexity')
    .replace(/folga/gi, 'headroom')
    .replace(/Envelope dentro do teto/gi, 'Within computer limits')
    .replace(/Ponto ótimo/gi, 'Sweet spot')
    .replace(/Sondando/gi, 'Probing')
    .replace(/Estável/gi, 'Stable')
    .replace(/Trabalhando/gi, 'Working');
}

// ---------- Cycle 2: Apple-grade Chart Analytics, Labels & Human Takeaways ----------

function fmtTokens(n: number): string {
  const v = Number.isFinite(n) ? n : 0;
  if (Math.abs(v) >= 1_000_000_000) return `${(v / 1_000_000_000).toFixed(2)}B`;
  if (Math.abs(v) >= 1_000_000) return `${(v / 1_000_000).toFixed(1)}M`;
  if (Math.abs(v) >= 1_000) return `${(v / 1_000).toFixed(1)}k`;
  return String(Math.round(v));
}

function fmtMoney(
  usd: number,
  currency = 'USD',
  usdToBrl = 5.8,
  opts?: { decimals?: number }
): string {
  const isBrl = currency === 'BRL';
  const raw = (Number.isFinite(usd) ? usd : 0) * (isBrl ? usdToBrl : 1);
  const abs = Math.abs(raw);
  const dec = opts?.decimals ?? (abs >= 100 ? 0 : 2);
  const sign = raw < 0 ? '-' : '';
  const sym = isBrl ? 'R$ ' : '$';
  const numStr = abs.toLocaleString(isBrl ? 'pt-BR' : 'en-US', {
    minimumFractionDigits: dec,
    maximumFractionDigits: dec,
  });
  return `${sign}${sym}${numStr}`;
}

/** Full untruncated canonical model/provider identity used for exact deduplication (never truncates distinct quant/model variants!). */
export function canonicalChartModelName(
  raw: string | null | undefined,
  kind?: string,
  id?: string
): string {
  const idLow = (id || '').trim().toLowerCase();
  const lbl = (raw || '').trim();
  const lblLow = lbl.toLowerCase();

  if (idLow === 'local:peer:gemini' || idLow === 'peer:gemini' || lblLow === 'peer:gemini' || lblLow === 'antigravity (peer)') {
    return kind === 'local' ? 'Antigravity (peer)' : 'Antigravity';
  }
  if (idLow === 'gemini' || (lblLow.includes('antigravity') && kind !== 'local')) {
    return 'Antigravity';
  }
  if (lblLow.includes('antigravity') && kind === 'local') {
    return 'Antigravity (peer)';
  }
  if (idLow === 'local:peer:codex' || idLow === 'peer:codex' || lblLow === 'peer:codex' || lblLow === 'codex (peer)') {
    return kind === 'local' ? 'Codex (peer)' : 'Codex';
  }
  if (idLow === 'local:peer:claude' || idLow === 'peer:claude' || lblLow === 'peer:claude' || lblLow === 'claude (peer)') {
    return kind === 'local' ? 'Claude (peer)' : 'Claude';
  }
  if (idLow === 'claude' || lblLow === 'claude') return 'Claude';
  if (idLow === 'codex' || lblLow === 'codex') return 'Codex';

  let cleaned = lbl
    .replace(/^local:/i, '')
    .replace(/:[0-9a-f]{8,}$/i, '')
    .replace(/^hf:[^/]+\//i, '')
    .replace(/-\d{5}-of-\d{5}(?:\.gguf)?$/i, '')
    .replace(/\.gguf$/i, '')
    .replace(/[-_](?:GSQ[-_]RCO|GSQ|RCO|GGUF)(?=$|[-_\s])/gi, '')
    .trim();

  // Strip embedded hex digest suffixes like `source-q4_k_m-18dee0193217`
  cleaned = cleaned.replace(/[-_][0-9a-f]{10,}$/i, '').trim();

  const sourceQuant = cleaned.match(/^source[-_](.+)$/i);
  if (sourceQuant) {
    cleaned = `Local (${sourceQuant[1].toUpperCase()})`;
  } else {
    cleaned = cleaned.replace(/-/g, ' ').replace(/\s+/g, ' ').trim();
  }
  return cleaned || 'Local GPU';
}

/** Clean, compact display label for SVG dots/tooltips (preserves trailing quant tags when truncating long names). */
export function cleanChartModelLabel(
  raw: string | null | undefined,
  kind?: string,
  id?: string
): string {
  const full = canonicalChartModelName(raw, kind, id);
  if (full.length <= 22) return full;
  const quantMatch = full.match(/\b((?:IQ|Q)\d(?:_[A-Z0-9_]+)?)$/i);
  if (quantMatch) {
    const q = quantMatch[1].toUpperCase();
    const headMax = Math.max(8, 21 - q.length - 2);
    return `${full.slice(0, headMax).trim()}… ${q}`;
  }
  return `${full.slice(0, 21).trim()}…`;
}

/** Deduplicate QuadrantScatterChart points by FULL untruncated canonical identity + kind so distinct quants/models NEVER collide! */
export function dedupeQuadrantPoints(points: QuadrantPoint[]): QuadrantPoint[] {
  if (!points.length) return [];
  const groups = new Map<
    string,
    {
      rep: QuadrantPoint;
      fullName: string;
      tasks: number;
      weightedQ: number;
      weightedTok: number;
    }
  >();

  for (const pt of points) {
    const fullName = canonicalChartModelName(pt.label, pt.kind, pt.id);
    const key = `${pt.kind}:${fullName.toLowerCase()}`;
    const w = Math.max(1, pt.tasks_count || 0);
    const ex = groups.get(key);
    if (!ex) {
      groups.set(key, {
        rep: { ...pt, label: fullName },
        fullName,
        tasks: pt.tasks_count || 0,
        weightedQ: pt.quality_score * w,
        weightedTok: pt.avg_tokens_per_task * w,
      });
    } else {
      const prevW = Math.max(1, ex.tasks);
      const nextTasks = ex.tasks + (pt.tasks_count || 0);
      const denom = prevW + w;
      ex.weightedQ += pt.quality_score * w;
      ex.weightedTok += pt.avg_tokens_per_task * w;
      ex.tasks = nextTasks;
      ex.rep = {
        ...ex.rep,
        label: fullName,
        tasks_count: nextTasks,
        quality_score: Math.round((ex.weightedQ / denom) * 10) / 10,
        avg_tokens_per_task: Math.round(ex.weightedTok / denom),
      };
    }
  }
  return Array.from(groups.values()).map((g) => g.rep);
}

/** Format YYYY-MM-DD cleanly into short human date (e.g. "Dec 19" / "19/12"). */
export function formatShortChartDay(isoDay: string, locale: Locale): string {
  const m = (isoDay || '').match(/^(\d{4})-(\d{2})-(\d{2})/);
  if (!m) return isoDay;
  const monthIdx = parseInt(m[2], 10) - 1;
  const dayNum = parseInt(m[3], 10);
  if (monthIdx < 0 || monthIdx > 11 || !Number.isFinite(dayNum)) return isoDay.slice(5);
  if (locale === 'en') {
    const months = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
    return `${months[monthIdx]} ${dayNum}`;
  }
  return `${String(dayNum).padStart(2, '0')}/${m[2]}`;
}

export function summarizeDailyTrend(series: DailyTrendPoint[], locale: Locale): string {
  const en = locale === 'en';
  if (!series.length) {
    return en
      ? 'No daily token activity recorded in this window yet.'
      : 'Ainda não há consumo diário registrado neste período.';
  }
  let peakDay = series[0];
  let peakTotal = 0;
  let totalSaved = 0;
  let totalBurn = 0;
  for (const d of series) {
    const burn = d.claude_tokens + d.codex_tokens + d.gemini_tokens;
    totalBurn += burn;
    totalSaved += d.saved_tokens;
    if (burn > peakTotal) {
      peakTotal = burn;
      peakDay = d;
    }
  }
  if (peakTotal <= 0 && totalSaved <= 0) {
    return en
      ? 'Quiet period — no billed AI tokens or local GPU offloads recorded.'
      : 'Período tranquilo — nenhum token faturado ou offload local registrado.';
  }
  const peakLabel = formatShortChartDay(peakDay.day, locale);
  if (totalSaved > 0) {
    return en
      ? `Peak day was ${peakLabel} (${fmtTokens(peakTotal)} tokens) · Local GPU saved ${fmtTokens(totalSaved)} tokens across ${series.length} days.`
      : `Pico em ${peakLabel} (${fmtTokens(peakTotal)} tokens) · A GPU local poupou ${fmtTokens(totalSaved)} tokens em ${series.length} dias.`;
  }
  return en
    ? `Peak day was ${peakLabel} (${fmtTokens(peakTotal)} tokens) out of ${fmtTokens(totalBurn)} total in this window.`
    : `Pico em ${peakLabel} (${fmtTokens(peakTotal)} tokens) de ${fmtTokens(totalBurn)} no período.`;
}

export interface KaizenWeeklySummary {
  takeaway: string;
  latestStatus: 'improved' | 'regressed' | 'steady';
  regressionReason: 'heavier' | 'quality' | 'both' | null;
  tokDeltaPct: number | null;
  qualDelta: number | null;
}

export function summarizeKaizenWeekly(weeks: KaizenWeekPoint[], locale: Locale): KaizenWeeklySummary {
  const en = locale === 'en';
  if (!weeks.length) {
    return {
      takeaway: en
        ? 'Collecting weekly history to measure whether tasks are getting leaner.'
        : 'Coletando histórico semanal para medir se as tarefas estão ficando mais enxutas.',
      latestStatus: 'steady',
      regressionReason: null,
      tokDeltaPct: null,
      qualDelta: null,
    };
  }
  const latest = weeks[weeks.length - 1];
  const latestQ = Math.round(latest.avg_quality);
  if (weeks.length < 2) {
    return {
      takeaway: en
        ? `Current week averages ${fmtTokens(latest.avg_tokens_per_task)} tok/task at ${latestQ}/100 quality.`
        : `Semana atual com média de ${fmtTokens(latest.avg_tokens_per_task)} tok/tarefa e qualidade ${latestQ}/100.`,
      latestStatus: 'steady',
      regressionReason: null,
      tokDeltaPct: null,
      qualDelta: null,
    };
  }
  const prev = weeks[weeks.length - 2];
  const hasValidBaseline =
    prev.avg_tokens_per_task > 0 &&
    latest.avg_tokens_per_task > 0 &&
    prev.avg_quality > 0 &&
    latest.avg_quality > 0;

  if (!hasValidBaseline) {
    return {
      takeaway: en
        ? `This week averaged ${fmtTokens(latest.avg_tokens_per_task)} tok/task at ${latestQ}/100 quality (waiting for prior week baseline).`
        : `Esta semana teve média de ${fmtTokens(latest.avg_tokens_per_task)} tok/tarefa com qualidade ${latestQ}/100 (aguardando base anterior).`,
      latestStatus: 'steady',
      regressionReason: null,
      tokDeltaPct: null,
      qualDelta: null,
    };
  }

  // Compare exact UNROUNDED metrics and enforce strict non-deterioration for `improved`!
  const tokChangeRatio = (latest.avg_tokens_per_task - prev.avg_tokens_per_task) / prev.avg_tokens_per_task;
  const qualDiff = latest.avg_quality - prev.avg_quality;
  const tokDeltaPct = Math.round(tokChangeRatio * 100);
  const qualDelta = Math.round(qualDiff);

  const tokensImproved = tokChangeRatio <= -0.05;
  const qualityImproved = qualDiff >= 3;
  const tokensWorsened = latest.avg_tokens_per_task > prev.avg_tokens_per_task;
  const qualityWorsened = latest.avg_quality < prev.avg_quality;
  const tokensRegressed = tokChangeRatio >= 0.10;
  const qualityRegressed = qualDiff <= -5;

  let latestStatus: 'improved' | 'regressed' | 'steady' = 'steady';
  let regressionReason: 'heavier' | 'quality' | 'both' | null = null;
  if (!tokensWorsened && !qualityWorsened && (tokensImproved || qualityImproved)) {
    latestStatus = 'improved';
  } else if (tokensRegressed || qualityRegressed) {
    latestStatus = 'regressed';
    regressionReason =
      tokensRegressed && qualityRegressed
        ? 'both'
        : qualityRegressed
          ? 'quality'
          : 'heavier';
  }

  const deltaCopy =
    tokDeltaPct < 0
      ? en
        ? ` (${Math.abs(tokDeltaPct)}% leaner vs last week)`
        : ` (${Math.abs(tokDeltaPct)}% mais enxuta que a semana anterior)`
      : tokDeltaPct > 0
        ? en
          ? ` (+${tokDeltaPct}% heavier vs last week)`
          : ` (+${tokDeltaPct}% mais pesada que a semana anterior)`
        : en
          ? ' (steady vs last week)'
          : ' (estável vs semana anterior)';

  const qualNote =
    qualDelta <= -5
      ? en
        ? ` (${qualDelta} pts vs last week)`
        : ` (${qualDelta} pts vs semana anterior)`
      : qualDelta >= 3
        ? en
          ? ` (+${qualDelta} pts vs last week)`
          : ` (+${qualDelta} pts vs semana anterior)`
        : '';

  const takeaway = en
    ? `This week averaged ${fmtTokens(latest.avg_tokens_per_task)} tok/task${deltaCopy} at ${latestQ}/100 quality${qualNote}.`
    : `Esta semana teve média de ${fmtTokens(latest.avg_tokens_per_task)} tok/tarefa${deltaCopy} com qualidade ${latestQ}/100${qualNote}.`;

  return { takeaway, latestStatus, regressionReason, tokDeltaPct, qualDelta };
}

export interface QuadrantRankedEntry {
  point: QuadrantPoint;
  label: string;
  isIdeal: boolean;
}

export function summarizeQuadrant(
  rawPoints: QuadrantPoint[],
  locale: Locale
): { takeaway: string; points: QuadrantPoint[]; ranked: QuadrantRankedEntry[] } {
  const en = locale === 'en';
  const points = dedupeQuadrantPoints(rawPoints);
  if (!points.length) {
    return {
      takeaway: en
        ? 'Not enough completed tasks yet to compare AI quality against token efficiency.'
        : 'Ainda não há tarefas suficientes para comparar qualidade × eficiência.',
      points: [],
      ranked: [],
    };
  }
  const maxTok = Math.max(10_000, ...points.map((p) => p.avg_tokens_per_task * 1.15));
  const idealTokCutoff = Math.pow(10, Math.log10(500) + 0.48 * Math.log10(Math.max(10_000, maxTok) / 500));

  const ranked = points
    .map((point) => {
      const label = cleanChartModelLabel(point.label, point.kind, point.id);
      const isIdeal = point.quality_score >= 70 && point.avg_tokens_per_task <= idealTokCutoff;
      const effScore =
        point.quality_score - Math.log10(Math.max(500, point.avg_tokens_per_task) / 500) * 14 + (isIdeal ? 12 : 0);
      return { point, label, isIdeal, effScore };
    })
    .sort((a, b) => b.effScore - a.effScore || b.point.quality_score - a.point.quality_score)
    .map(({ point, label, isIdeal }) => ({ point, label, isIdeal }));

  const topFrontier = ranked.find((r) => r.point.kind !== 'local');
  const topLocal = ranked.find((r) => r.point.kind === 'local');
  let takeaway = '';
  if (topFrontier && topLocal) {
    takeaway = en
      ? `${topFrontier.label} leads cloud efficiency (${Math.round(topFrontier.point.quality_score)}/100 · ${fmtTokens(topFrontier.point.avg_tokens_per_task)} tok/task), while ${topLocal.label} hits ${Math.round(topLocal.point.quality_score)}/100 at $0 API cost.`
      : `${topFrontier.label} lidera em eficiência na nuvem (${Math.round(topFrontier.point.quality_score)}/100 · ${fmtTokens(topFrontier.point.avg_tokens_per_task)} tok/tarefa), enquanto ${topLocal.label} entrega ${Math.round(topLocal.point.quality_score)}/100 a custo zero de API.`;
  } else {
    const best = ranked[0];
    takeaway = en
      ? `${best.label} delivers the best balance at ${Math.round(best.point.quality_score)}/100 quality using ${fmtTokens(best.point.avg_tokens_per_task)} tok/task.`
      : `${best.label} entrega o melhor equilíbrio com qualidade ${Math.round(best.point.quality_score)}/100 usando ${fmtTokens(best.point.avg_tokens_per_task)} tok/tarefa.`;
  }

  return { takeaway, points, ranked };
}

export interface DailyCostSummary {
  takeaway: string;
  savingsDeltaPct: number | null;
  firstHalfSaved: number;
  secondHalfSaved: number;
  peakDay: DailyCostPoint | null;
  totalSaved: number;
  totalApi: number;
}

export function summarizeDailyCost(
  series: DailyCostPoint[],
  currency: string,
  usdToBrl: number,
  locale: Locale
): DailyCostSummary {
  const en = locale === 'en';
  if (!series.length) {
    return {
      takeaway: en
        ? 'No daily cost or savings data recorded in this window yet.'
        : 'Ainda não há custos ou economias diárias registradas neste período.',
      savingsDeltaPct: null,
      firstHalfSaved: 0,
      secondHalfSaved: 0,
      peakDay: null,
      totalSaved: 0,
      totalApi: 0,
    };
  }

  let peakDay = series[0];
  let totalApi = 0;
  let totalSaved = 0;
  for (const d of series) {
    totalApi += d.total_usd;
    totalSaved += d.saved_usd;
    if (d.total_usd > peakDay.total_usd) peakDay = d;
  }

  // Compare EQUAL-DURATION halves (e.g. 15 days vs 15 days on a 31-day rolling array) so constant daily savings = 0%!
  const halfLen = Math.floor(series.length / 2);
  let firstHalfSaved = 0;
  let secondHalfSaved = 0;
  if (halfLen > 0) {
    const startIdx = series.length - 2 * halfLen;
    const midIdx = series.length - halfLen;
    for (let i = startIdx; i < midIdx; i++) firstHalfSaved += series[i].saved_usd;
    for (let i = midIdx; i < series.length; i++) secondHalfSaved += series[i].saved_usd;
  }

  const savingsDeltaPct =
    firstHalfSaved >= 0.05
      ? Math.round(((secondHalfSaved - firstHalfSaved) / firstHalfSaved) * 100)
      : null;

  const peakLabel = formatShortChartDay(peakDay.day, locale);
  const peakDisplayAbs = Math.abs(peakDay.total_usd * (currency === 'BRL' ? usdToBrl : 1));
  const peakVal = fmtMoney(peakDay.total_usd, currency, usdToBrl, {
    decimals: peakDisplayAbs < 10 ? 2 : 0,
  });
  const savedVal = fmtMoney(totalSaved, currency, usdToBrl, { decimals: 2 });

  let deltaPart = '';
  if (savingsDeltaPct !== null) {
    const sign = savingsDeltaPct > 0 ? '+' : '';
    deltaPart = en
      ? ` (${sign}${savingsDeltaPct}% vs prior ${halfLen}d)`
      : ` (${sign}${savingsDeltaPct}% vs ${halfLen}d anteriores)`;
  } else if (secondHalfSaved >= 0.05 && Math.abs(totalSaved - secondHalfSaved) < 0.005) {
    deltaPart = en ? ' (all earned in the recent half)' : ' (concentrada na metade recente)';
  }

  let takeaway = '';
  if (totalApi <= 0.01 && totalSaved <= 0.01) {
    takeaway = en
      ? 'No billable usage or savings recorded in this window.'
      : 'Nenhum uso faturável ou economia registrada neste período.';
  } else if (totalSaved >= 0.01) {
    takeaway = en
      ? `Peak usage was ${peakLabel} (${peakVal} API equiv.) · Local GPU saved ${savedVal} in this window${deltaPart}.`
      : `Pico em ${peakLabel} (${peakVal} equiv. API) · GPU local poupou ${savedVal} no período${deltaPart}.`;
  } else {
    takeaway = en
      ? `Peak usage was ${peakLabel} (${peakVal} API equiv.) · Offload small tasks to local GPU to start building daily savings.`
      : `Pico em ${peakLabel} (${peakVal} equiv. API) · Delegue micro-tarefas à GPU local para gerar economia diária.`;
  }

  return {
    takeaway,
    savingsDeltaPct,
    firstHalfSaved,
    secondHalfSaved,
    peakDay,
    totalSaved,
    totalApi,
  };
}

export function humanComplexityLabel(level: number, locale: Locale): string {
  const en = locale === 'en';
  switch (level) {
    case 0:
      return en ? 'Tiny' : 'Micro';
    case 1:
      return en ? 'Small' : 'Pequena';
    case 2:
      return en ? 'Medium' : 'Média';
    case 3:
      return en ? 'Large' : 'Grande';
    default:
      return en ? 'Complex' : 'Complexa';
  }
}

export interface RealCurveLevelPoint {
  level: number;
  runs: number;
  verifiedRuns: number;
  avgGross: number;
  avgReview: number;
  avgNet: number;
  okPct: number;
  optimal: boolean;
}

export function summarizeRealCurve(
  levels: RealCurveLevelPoint[],
  currency: string,
  usdToBrl: number,
  locale: Locale
): string {
  const en = locale === 'en';
  const measured = levels.filter((l) => l.verifiedRuns > 0);
  if (!measured.length) {
    return en
      ? 'Waiting for verified local GPU runs to plot which task size yields the highest net return.'
      : 'Aguardando execuções locais verificadas para medir qual tamanho de tarefa dá maior retorno líquido.';
  }
  // Always select the aggregated level with the strictly highest net ROI (never trust a stale negative star!)
  const best = measured.reduce(
    (a, b) =>
      b.avgNet > a.avgNet || (b.avgNet === a.avgNet && b.verifiedRuns > a.verifiedRuns) ? b : a,
    measured[0]
  );
  const higherSaturated = measured.filter((l) => l.level > best.level && l.avgNet < 0).map((l) => `L${l.level}`);
  const lowerSaturated = measured.filter((l) => l.level < best.level && l.avgNet < 0).map((l) => `L${l.level}`);
  const netFmt = `${best.avgNet > 0.0004 ? '+' : ''}${fmtMoney(best.avgNet, currency, usdToBrl, { decimals: 3 })}`;
  const sizeName = humanComplexityLabel(best.level, locale);

  if (best.avgNet <= 0) {
    return en
      ? `Rework currently outweighs savings across tested levels — best observed is L${best.level} (${sizeName}, ${netFmt}/task at ${best.okPct}% first-pass).`
      : `O retrabalho ainda supera a economia nos níveis testados — melhor resultado em L${best.level} (${sizeName}, ${netFmt}/tarefa com ${best.okPct}% na 1ª passagem).`;
  }
  let satCopy = '';
  if (higherSaturated.length > 0 && lowerSaturated.length === 0) {
    satCopy = en
      ? ` · above L${best.level} (${higherSaturated.join(', ')}), rework turns net ROI negative`
      : ` · acima de L${best.level} (${higherSaturated.join(', ')}), o retrabalho deixa o saldo negativo`;
  } else if (higherSaturated.length > 0 || lowerSaturated.length > 0) {
    const allSat = [...lowerSaturated, ...higherSaturated];
    satCopy = en
      ? ` · ${allSat.join(', ')} currently run negative due to rework`
      : ` · ${allSat.join(', ')} operam no negativo por retrabalho`;
  }

  return en
    ? `Sweet spot is L${best.level} (${sizeName}) at ${netFmt} net/task (${best.okPct}% first-pass across ${best.verifiedRuns} verified runs)${satCopy}.`
    : `Ponto ótimo em L${best.level} (${sizeName}) com ${netFmt} líquidos/tarefa (${best.okPct}% na 1ª passagem em ${best.verifiedRuns} jobs verificados)${satCopy}.`;
}

// ---------- Cycle 3: Global Project Scope, Fuzzy Command Palette & Automation Diagnostics ----------

export interface ProjectScope {
  key: string;
  name: string;
  repoPath: string | null;
}

/** Canonical repo key preserving POSIX case & literal backslashes while folding Windows drive/UNC/`//?/` paths. */
export function normalizeRepoKey(path: string | null | undefined): string {
  const raw = (path || '').trim();
  if (!raw) return '';
  const isWindows =
    /^[A-Za-z]:[\\/]/.test(raw) || /^\\\\/.test(raw) || /^\/\/\?\//.test(raw);
  if (isWindows) {
    return raw.replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
  }
  return raw.replace(/\/+$/, '');
}

/** Matches a project/session/run/task against the active global ProjectScope with exact key/repo priority. */
export function matchesProjectScope(
  target: { projectKey?: string | null; project?: string | null; repoPath?: string | null },
  scope: ProjectScope | null | undefined
): boolean {
  if (!scope) return true;
  const tKey = (target.projectKey || '').trim();
  const sKey = (scope.key || '').trim();
  if (tKey && sKey) {
    return tKey === sKey;
  }
  const tRepo = normalizeRepoKey(target.repoPath);
  const sRepo = normalizeRepoKey(scope.repoPath);
  if (tRepo && sRepo) {
    return tRepo === sRepo;
  }
  // If one side has a concrete repoPath and the other has none, only allow name fallback when
  // the target genuinely lacks both projectKey and repoPath (e.g. aggregated Economics rows).
  if (tRepo && !sRepo) return false;
  const tName = (target.project || '').trim().toLowerCase();
  const sName = (scope.name || '').trim().toLowerCase();
  return Boolean(tName && sName && tName === sName);
}

/** Returns the set of lowercased project display names that occur across multiple distinct checkouts. */
export function buildDuplicateProjectNameSet(
  projects: Array<{ project: string }>
): Set<string> {
  const counts = new Map<string, number>();
  for (const p of projects) {
    const k = (p.project || '').trim().toLowerCase();
    if (!k) continue;
    counts.set(k, (counts.get(k) ?? 0) + 1);
  }
  const dups = new Set<string>();
  for (const [k, c] of counts) {
    if (c > 1) dups.add(k);
  }
  return dups;
}

/** Disambiguates duplicate checkout display names using minimal unique path suffix (collision-free even for `/a/work/Alpha` vs `/b/work/Alpha`!). */
export function buildProjectCheckoutLabelMap(
  projects: Array<{ key: string; name: string; repoPath?: string | null }>
): Map<string, string> {
  const byLowerName = new Map<string, Array<{ key: string; name: string; repoPath?: string | null }>>();
  for (const p of projects) {
    const lk = (p.name || '').trim().toLowerCase();
    const list = byLowerName.get(lk) ?? [];
    list.push(p);
    byLowerName.set(lk, list);
  }
  const result = new Map<string, string>();
  for (const group of byLowerName.values()) {
    if (group.length === 1) {
      result.set(group[0].key, group[0].name.trim());
      continue;
    }
    const splitParts = (raw: string): string[] => {
      const isWin = /^[A-Za-z]:[\\/]/.test(raw) || /^\\\\/.test(raw) || /^\/\/\?\//.test(raw);
      return (isWin ? raw.replace(/\\/g, '/') : raw).split('/').filter(Boolean);
    };
    const partsByKey = new Map<string, string[]>();
    let maxDepth = 2;
    for (const item of group) {
      const pts = splitParts((item.repoPath || item.key || '').trim());
      partsByKey.set(item.key, pts);
      if (pts.length > maxDepth) maxDepth = pts.length;
    }
    let chosen: Map<string, string> | null = null;
    for (let depth = 2; depth <= maxDepth; depth++) {
      const attempt = new Map<string, string>();
      const seen = new Set<string>();
      let collision = false;
      for (const item of group) {
        const pts = partsByKey.get(item.key) ?? [];
        const suffix = pts.length > 0 ? pts.slice(-depth).join('/') : item.key;
        const lbl = `${item.name.trim()} (${suffix})`;
        if (seen.has(lbl)) {
          collision = true;
          break;
        }
        seen.add(lbl);
        attempt.set(item.key, lbl);
      }
      if (!collision) {
        chosen = attempt;
        break;
      }
    }
    for (const item of group) {
      result.set(
        item.key,
        chosen?.get(item.key) ?? `${item.name.trim()} (${(item.repoPath || item.key).trim()})`
      );
    }
  }
  return result;
}

/** Disambiguates duplicate checkout display names (single-item helper; prefer `buildProjectCheckoutLabelMap` for full lists). */
export function formatProjectCheckoutLabel(
  name: string,
  repoPath?: string | null,
  duplicateNames?: Set<string>,
  projectKey?: string | null
): string {
  const cleanName = (name || '').trim();
  if (!duplicateNames?.has(cleanName.toLowerCase())) return cleanName;
  const raw = (repoPath || projectKey || '').trim();
  if (!raw) return cleanName;
  const isWin = /^[A-Za-z]:[\\/]/.test(raw) || /^\\\\/.test(raw) || /^\/\/\?\//.test(raw);
  const parts = (isWin ? raw.replace(/\\/g, '/') : raw).split('/').filter(Boolean);
  if (parts.length >= 2) {
    const tail = parts.slice(-2).join('/');
    return `${cleanName} (${tail})`;
  }
  return `${cleanName} (${raw})`;
}

/** Resolves the exact ProjectPulse owning a live session: session id first, exact canonical repo second, unique name last. */
export function findProjectForSession<
  T extends {
    project: string;
    project_key?: string | null;
    repo_path?: string | null;
    sessions?: Array<{ id?: string | null; session_id?: string | null }>;
  },
>(
  projects: T[],
  session: { id?: string | null; session_id?: string | null; repo_path?: string | null; project?: string | null }
): T | null {
  const sid = (session.id || session.session_id || '').trim();
  if (sid) {
    const byId = projects.find((p) =>
      (p.sessions || []).some((s) => s.id === sid || s.session_id === sid)
    );
    if (byId) return byId;
  }
  const sRepo = normalizeRepoKey(session.repo_path);
  if (sRepo) {
    const byRepo = projects.find((p) => normalizeRepoKey(p.repo_path) === sRepo);
    if (byRepo) return byRepo;
    return null;
  }
  const sName = (session.project || '').trim().toLowerCase();
  if (!sName) return null;
  const byName = projects.filter((p) => (p.project || '').trim().toLowerCase() === sName);
  return byName.length === 1 ? byName[0] : null;
}

/**
 * Raycast-style fuzzy scorer for Command Palette items.
 * Returns 0 on no match; higher scores rank exact > prefix > word-boundary > substring > subsequence.
 */
export function fuzzyScoreCommand(rawQuery: string, ...fields: Array<string | null | undefined>): number {
  const q = rawQuery.trim().toLowerCase();
  if (!q) return 1;
  let best = 0;
  for (let fIdx = 0; fIdx < fields.length; fIdx++) {
    const raw = (fields[fIdx] || '').trim().toLowerCase();
    if (!raw) continue;
    // Slight preference for primary label (fIdx === 0) over secondary subtitle/keywords
    const fieldWeight = fIdx === 0 ? 1 : 0.85;
    let score = 0;
    if (raw === q) {
      score = 1000;
    } else if (raw.startsWith(q)) {
      score = 840 - Math.min(80, raw.length - q.length);
    } else {
      const subIdx = raw.indexOf(q);
      if (subIdx !== -1) {
        const atWordStart = subIdx === 0 || /[\s\-_/:·—(]/.test(raw[subIdx - 1]);
        score = (atWordStart ? 680 : 480) - Math.min(120, subIdx * 2);
      } else {
        // Ordered subsequence fuzzy match (e.g. `hlim` -> `Health — Limits`)
        let qi = 0;
        let firstHit = -1;
        let lastHit = -1;
        let consecutive = 0;
        let wordBonus = 0;
        for (let i = 0; i < raw.length && qi < q.length; i++) {
          if (raw[i] === q[qi]) {
            if (firstHit === -1) firstHit = i;
            if (lastHit !== -1 && i === lastHit + 1) consecutive += 1;
            if (i === 0 || /[\s\-_/:·—(]/.test(raw[i - 1])) wordBonus += 18;
            lastHit = i;
            qi += 1;
          }
        }
        if (qi === q.length) {
          const spread = Math.max(0, lastHit - firstHit + 1 - q.length);
          score = Math.max(40, 260 + consecutive * 22 + wordBonus - spread * 4);
        }
      }
    }
    const weighted = Math.round(score * fieldWeight);
    if (weighted > best) best = weighted;
  }
  return best;
}

/** Extract a concise single-line failure reason from a routine's latest failed run output. */
export function extractTaskFailureReason(
  runs: Array<{ task_id: string; status: string; output?: string | null; started_at?: string | null }>,
  taskId: string
): string | null {
  const matching = runs.filter(
    (r) => r.task_id === taskId && (r.status === 'failed' || r.status === 'error')
  );
  if (!matching.length) return null;
  // Sort newest first by ISO started_at when present
  matching.sort((a, b) => (b.started_at || '').localeCompare(a.started_at || ''));
  const raw = (matching[0].output || '').trim();
  if (!raw) return null;
  const lines = raw
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l.length > 0 && !/^[-=]{3,}$/.test(l));
  if (!lines.length) return null;
  const priority =
    lines.find((l) => /(error|failed|exception|denied|not found|timeout|exit|falh|erro)/i.test(l)) ??
    lines[0];
  return priority.length > 130 ? `${priority.slice(0, 129)}…` : priority;
}

// ---------- Cycle 4: Platform-aware shortcuts & Full EN provider/timestamp localization ----------

export function isMacPlatform(): boolean {
  if (typeof navigator === 'undefined') return false;
  return /Mac|iPhone|iPad|iPod/i.test(navigator.platform || navigator.userAgent || '');
}

export function platformSubmitShortcut(isMac = isMacPlatform()): string {
  return isMac ? '⌘↵' : 'Ctrl↵';
}

export function platformCopyShortcut(isMac = isMacPlatform()): string {
  return isMac ? '⌘C' : 'Ctrl+C';
}

/** Localizes compact relative age tags produced by the Rust backend (e.g. `há 32s`, `agora`, `recente`) in EN mode. */
export function localizeRelativeAge(raw: string | null | undefined, locale: Locale): string {
  const s = (raw ?? '').trim();
  if (!s || locale !== 'en') return s;
  if (/^agora(\s+mesmo)?$/i.test(s)) return 'just now';
  if (/^recente$/i.test(s)) return 'recent';
  return s
    .replace(/Última atividade\s+há\s+(\d+)\s*([smhd])\b/gi, 'Last active $1$2 ago')
    .replace(/\bhá\s+(\d+)\s*([smhd])\b/gi, '$1$2 ago')
    .replace(/\bagora mesmo\b/gi, 'just now');
}

/**
 * Localizes structured weekday reset labels (`reset_day_label_pt`, e.g. `Qua`, `Sáb`, `Reseta Qui`).
 * Kept strictly separate from `localizeProviderText` so free-form titles/filenames like `Dom.ts` or `Sex` are NEVER corrupted!
 */
export function localizeResetDay(raw: string | null | undefined, locale: Locale): string {
  const s = (raw ?? '').trim();
  if (!s || locale !== 'en') return s;
  return s
    .replace(/\bReseta(?:\s+em)?\b/gi, 'Resets')
    .replace(/\bSegunda(?:-feira)?\b/gi, 'Monday')
    .replace(/\bTerça(?:-feira)?\b/gi, 'Tuesday')
    .replace(/\bQuarta(?:-feira)?\b/gi, 'Wednesday')
    .replace(/\bQuinta(?:-feira)?\b/gi, 'Thursday')
    .replace(/\bSexta(?:-feira)?\b/gi, 'Friday')
    .replace(/\bSábado\b/gi, 'Saturday')
    .replace(/\bDomingo\b/gi, 'Sunday')
    .replace(/(^|[^\p{L}])Seg(?=[^\p{L}]|$)/gu, '$1Mon')
    .replace(/(^|[^\p{L}])Ter(?=[^\p{L}]|$)/gu, '$1Tue')
    .replace(/(^|[^\p{L}])Qua(?=[^\p{L}]|$)/gu, '$1Wed')
    .replace(/(^|[^\p{L}])Qui(?=[^\p{L}]|$)/gu, '$1Thu')
    .replace(/(^|[^\p{L}])Sex(?=[^\p{L}]|$)/gu, '$1Fri')
    .replace(/(^|[^\p{L}])Sáb(?=[^\p{L}]|$)/gu, '$1Sat')
    .replace(/(^|[^\p{L}])Dom(?=[^\p{L}]|$)/gu, '$1Sun');
}

/** Localizes only known generic project bucket labels (never touches real user project names!). */
export function localizeProjectName(raw: string | null | undefined, locale: Locale): string {
  const s = (raw ?? '').trim();
  if (!s || locale !== 'en') return s;
  if (/^Sessões gerais$/i.test(s)) return 'General sessions';
  if (/^Outros projetos$/i.test(s)) return 'Other projects';
  if (/^Geral$/i.test(s)) return 'General';
  if (/^GPU Autônoma$/i.test(s)) return 'Local GPU';
  return s;
}

/** Localizes compact status tags in the Local GPU drawer's Recent Deliveries list. */
export function localizeRecentJobStatus(status: string | null | undefined, locale: Locale): string {
  const s = (status ?? '').trim();
  const low = s.toLowerCase();
  if (low === 'pre-review') return locale === 'en' ? 'Pre-review' : 'Pré-revisão';
  if (low === 'testes') return locale === 'en' ? 'Tests' : 'Testes';
  if (low === 'dossiê' || low === 'dossie') return locale === 'en' ? 'Brief' : 'Resumo';
  if (low === 'compressor') return locale === 'en' ? 'Compressed' : 'Comprimido';
  if (low === 'applied') return locale === 'en' ? 'Applied' : 'Aplicada';
  if (low === 'succeeded') return locale === 'en' ? 'Done' : 'Concluída';
  if (low === 'failed') return locale === 'en' ? 'Failed' : 'Falhou';
  return s;
}

/**
 * Humanizes autonomous GPU event titles (e.g. `Shadow Pre-Review`, `Compressor Local`) strictly
 * for non-`work_order` autonomous events, leaving user/agent work order titles completely untouched!
 */
export function localizeRecentJobTitle(
  raw: string | null | undefined,
  kind: string | null | undefined,
  locale: Locale
): string {
  const rawStr = raw ?? '';
  const k = (kind ?? '').trim().toLowerCase();
  if (!k || k === 'work_order') return rawStr;
  const s = rawStr.trim();
  if (!s) return '';
  if (locale === 'en') {
    if (k === 'context_compress') {
      return s.replace(
        /^Compressor Local poupou\s+(~?[\d.,a-z]+)\s+tokens\s*\((\d+)\s+arq\.\)/i,
        (_, tok: string, nStr: string) => {
          const n = Number(nStr);
          return `Local compressor saved ${tok} tokens (${n} ${n === 1 ? 'file' : 'files'})`;
        }
      );
    }
    if (/^(?:Shadow Pre-Review|Blueprint(?: de)? Testes|Dossiê(?: Arquivo)?|Shadow Copilot)\b/i.test(s)) {
      return s
        .replace(/^Shadow Pre-Review\b/i, 'Local pre-review')
        .replace(/^Blueprint(?: de)? Testes\b/i, 'Test blueprint')
        .replace(/^Dossiê(?: Arquivo)?\b/i, 'File brief')
        .replace(/^Shadow Copilot\b/i, 'Automatic local review')
        .replace(/\bgrátis \(\$0\) em\b/gi, 'free ($0) in')
        .replace(/\bgrátis \(\$0\) p\/\s*/gi, 'free ($0) for ')
        .replace(/\bgrátis \(\$0\)/gi, 'free ($0)')
        .replace(/\bem\s+(?=[A-Z0-9])/g, 'in ');
    }
    return s;
  }
  return s
    .replace(/^Shadow Pre-Review\b/i, 'Pré-revisão local')
    .replace(/^Shadow Copilot\b/i, 'Revisão local automática');
}

/**
 * Localizes backend PT provider activity templates, relative ages, and generic labels in EN mode
 * without touching arbitrary user filenames/symbols (e.g. `Dom.ts`, `Sex`, `editAndOpen.ts`).
 */
export function localizeProviderText(raw: string | null | undefined, locale: Locale): string {
  const s = (raw ?? '').trim();
  if (!s || locale !== 'en') return s;

  // R2 P1-2: Detach optional trailing parenthesized age (e.g. ` (há 3m)`, ` (agora)`, ` (recente)`)
  // emitted by `src/orchestrator.rs:2282` so anchored backend activity templates still match cleanly!
  let base = s;
  let ageSuffix = '';
  const trailingAge = base.match(/^(.*?)\s+\(((?:há\s+\d+\s*[smhd]|agora(?:\s+mesmo)?|recente))\)$/i);
  if (trailingAge) {
    base = trailingAge[1].trim();
    ageSuffix = ` (${localizeRelativeAge(trailingAge[2], 'en')})`;
  }

  const translated = localizeRelativeAge(base, locale)
    // R3 P2: Use greedy `(.+)` inside outer parens so nested project names like `Atlas (Beta)` match cleanly!
    .replace(/^Automação\s+([^(]+?)\s*\((.+)\)$/i, (_, prov: string, proj: string) => `${prov.trim()} automation (${localizeProjectName(proj.trim(), 'en')})`)
    .replace(/^Sessão\s+([^(]+?)\s*\((.+)\)$/i, (_, prov: string, proj: string) => `${prov.trim()} session (${localizeProjectName(proj.trim(), 'en')})`)
    .replace(
      /^Desenvolvimento ativo em\s+(.+?)\s*\((\d+)\s+arquivos? alterados?\)$/i,
      (_, proj: string, nStr: string) => {
        const n = Number(nStr);
        return `Active development in ${localizeProjectName(proj.trim(), 'en')} (${n} changed ${n === 1 ? 'file' : 'files'})`;
      }
    )
    .replace(/^(.+?)\s+trabalhando ativamente em\s+(.+)$/i, (_, prov: string, proj: string) => `${prov.trim()} actively working on ${localizeProjectName(proj.trim(), 'en')}`)
    .replace(/^Última sessão de\s+(.+?)\s+concluída em\s+(.+)$/i, (_, prov: string, proj: string) => `Last ${prov.trim()} session completed in ${localizeProjectName(proj.trim(), 'en')}`)
    .replace(/^Projeto\s+(.+?)\s+pronto$/i, 'Project $1 ready')
    .replace(/^Nenhuma pendência aberta\.?$/i, 'No open items.')
    .replace(/ativo agora\s*·\s*clique para inspecionar\.?/gi, 'active now · click to inspect.')
    .replace(/\bAtivo agora\b/gi, 'Active now')
    .replace(/(\d+)\s+sessões ativas/gi, '$1 active sessions')
    .replace(/(\d+)\s+sessão ativa/gi, '$1 active session')
    .replace(/(\d+)\s+arquivos? modificados?/gi, (_, nStr: string) => {
      const n = Number(nStr);
      return `${n} modified ${n === 1 ? 'file' : 'files'}`;
    })
    .replace(/(\d+)\s+arquivos? alterados?/gi, (_, nStr: string) => {
      const n = Number(nStr);
      return `${n} changed ${n === 1 ? 'file' : 'files'}`;
    })
    // R3 P1: Strict boundary guards on `arq.` so filenames like `Fix v2 arq.ts` are NEVER corrupted!
    .replace(/(^|[^\p{L}\d_])(\d+)\s+arq\.(?=$|[\s),;·])/giu, (_, lead: string, nStr: string) => {
      const n = Number(nStr);
      return `${lead}${n} ${n === 1 ? 'file' : 'files'}`;
    })
    // R2 P1-1: Anchor activity prefixes & require whitespace so camelCase identifiers like `editAndOpen.ts` are NEVER corrupted!
    .replace(/^Trabalhando em\s+/i, 'Working on ')
    .replace(/^Editando\s+/i, 'Editing ')
    .replace(/^Passagem de bastão:\s*/i, 'Handoff: ')
    .replace(/^Aguardando você$/i, 'Waiting on you')
    .replace(/^Aguardando resposta$/i, 'Waiting for reply')
    .replace(/^Em pausa$/i, 'Idle')
    .replace(/^Sessões gerais$/i, 'General sessions')
    .replace(/Carregando sessões…/gi, 'Loading sessions…')
    .replace(/Pesquisa & visual/gi, 'Research & visual')
    .replace(/Edições & testes/gi, 'Edits & tests')
    .replace(/Arquitetura & código/gi, 'Architecture & code');

  return `${translated}${ageSuffix}`;
}

/** Humanizes backend automatic local review labels across BOTH PT and EN (zero `Shadow` jargon!). */
export function localizeReviewKindLabel(
  kindLabelPt: string | null | undefined,
  kind: string | null | undefined,
  locale: Locale
): string {
  const raw = (kindLabelPt || kind || '').trim();
  const low = raw.toLowerCase();
  if (!raw || low === 'shadow' || low === 'shadow_review' || low.includes('revisão shadow') || low.includes('shadow copilot')) {
    return locale === 'en' ? 'Automatic review' : 'Revisão automática';
  }
  if (low.includes('pre-review') || low.includes('pré-revisão') || low.includes('pre_review')) {
    return locale === 'en' ? 'Local pre-review' : 'Pré-revisão local';
  }
  if (low.includes('blueprint') || low === 'shadow_test_draft' || low.includes('test')) {
    return locale === 'en' ? 'Test blueprint' : 'Rascunho de testes';
  }
  if (low.includes('dossiê') || low.includes('dossier') || low === 'shadow_digest' || low.includes('brief')) {
    return locale === 'en' ? 'File brief' : 'Resumo de arquivo';
  }
  const cleaned = raw.replace(/\bShadow\s*/gi, '').trim();
  if (!cleaned) return locale === 'en' ? 'Automatic review' : 'Revisão automática';
  return locale === 'en' ? localizeProviderText(cleaned, 'en') : cleaned;
}

/** Humanizes live GPU status text (eliminating `Shadow Copilot` / `Active Economy` in both PT and EN). */
export function localizeGpuAction(raw: string | null | undefined, locale: Locale): string {
  const s = (raw ?? '').trim();
  if (!s) return locale === 'en' ? 'Reviewing current changes…' : 'Revisando mudanças atuais…';
  if (locale === 'en') {
    const mDiff = s.match(/^Shadow Copilot revisando diff de (.+?) para (.+?)(?:…|\.\.\.)?$/i);
    if (mDiff) return `Reviewing ${mDiff[1].trim()} diff for ${mDiff[2].trim()}…`;
    const mTest = s.match(/^Shadow Copilot criando blueprint de testes \(([^)]+)\) para (.+?)(?:…|\.\.\.)?$/i);
    if (mTest) return `Drafting ${mTest[1].trim()} test blueprint for ${mTest[2].trim()}…`;
    const mDigest = s.match(/^Shadow Copilot gerando dossiê de (.+?)(?:…|\.\.\.)?$/i);
    if (mDigest) return `Building file brief for ${mDigest[1].trim()}…`;
    return localizeProviderText(
      s
        .replace(/Shadow Copilot\s+revisando/gi, 'Automatically reviewing')
        .replace(/Shadow Copilot/gi, 'Automatic local review')
        .replace(/Shadow Pre-Review/gi, 'Local pre-review')
        .replace(/Revisão Shadow/gi, 'Automatic local review')
        .replace(/Economia Ativa/gi, 'Idle GPU usage')
        .replace(/Active Economy/gi, 'Idle GPU usage'),
      'en'
    );
  }
  return s
    .replace(/Shadow Copilot/gi, 'Revisão local automática')
    .replace(/Shadow Pre-Review/gi, 'Pré-revisão local')
    .replace(/Revisão Shadow/gi, 'Revisão local automática')
    .replace(/Economia Ativa/gi, 'Uso da GPU ociosa')
    .replace(/Active Economy/gi, 'Uso da GPU ociosa');
}
