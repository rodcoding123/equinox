import {
  AdaptiveDashboard,
  AgoraBlocker,
  AgoraSnapshot,
  EconomicsReport,
  LiveTopologySnapshot,
  ProjectPulse,
  ProviderLanePulse,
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
  const anyConnected = connected.claude || connected.codex || connected.gemini;
  if (!anyConnected) {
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
  const provenanceFor = (prov: 'claude' | 'codex' | 'gemini') => {
    const src =
      adaptive?.weekly_coordinator?.providers.find((p) => p.provider === prov)?.data_source ??
      topology?.providers.find((p) => p.provider === prov)?.weekly_data_source;
    if (src === 'live_telemetry') {
      return { isEstimate: false, sourceWordPt: 'medido', sourceWordEn: 'measured' };
    }
    if (src === 'mcp_report' || src === 'user_calibrated') {
      return { isEstimate: false, sourceWordPt: 'calibrado', sourceWordEn: 'synced' };
    }
    return { isEstimate: true, sourceWordPt: 'estimativa', sourceWordEn: 'estimate' };
  };

  // M14-09: Prefer backend `weekly_coordinator` as single authoritative source (same status, urgency, and provenance!)
  const coordProvs = (adaptive?.weekly_coordinator?.providers ?? []).filter(
    (p) =>
      (p.provider === 'claude' || p.provider === 'codex' || p.provider === 'gemini') &&
      connected[p.provider as 'claude' | 'codex' | 'gemini']
  );
  if (coordProvs.length > 0) {
    const backendPrio = adaptive?.weekly_coordinator?.priority_provider;
    const chosen =
      coordProvs.find((p) => p.provider === backendPrio) ??
      coordProvs.reduce((a, b) => (a.weekly_used_pct <= b.weekly_used_pct ? a : b));
    const prov = normalizeProviderId(chosen.provider) as 'claude' | 'codex' | 'gemini';
    const name = providerName(prov);
    const p = provenanceFor(prov);
    const used = Math.round(chosen.weekly_used_pct);
    const left = Math.max(0, 100 - used);
    const resetTxt = chosen.reset_countdown_pt || chosen.reset_day_label_pt || null;
    const isUseOrLose = chosen.status === 'use_or_lose' && !p.isEstimate && resetTxt;
    return {
      provider: prov,
      name,
      unavailable: false,
      weeklyUsedPct: used,
      resetLabel: resetTxt,
      source: 'weekly',
      ...p,
      headlinePt: isUseOrLose
        ? `${name} renova em ${resetTxt} com ${left}% livre (${p.sourceWordPt}). Use antes de expirar.`
        : `${name} é quem tem mais folga nesta semana (${p.sourceWordPt}). Use em seguida.`,
      headlineEn: isUseOrLose
        ? `${name} resets in ${resetTxt} with ${left}% left (${p.sourceWordEn}). Use it before reset.`
        : `${name} has the most room this week (${p.sourceWordEn}). Use it next.`,
    };
  }

  const weekly = (topology?.providers ?? []).filter(
    (p) =>
      (p.provider === 'claude' || p.provider === 'codex' || p.provider === 'gemini') &&
      connected[p.provider as 'claude' | 'codex' | 'gemini'] &&
      typeof p.weekly_used_pct === 'number'
  );
  if (weekly.length > 0) {
    const scoreOf = (p: (typeof weekly)[number]) => {
      const prov = normalizeProviderId(p.provider) as 'claude' | 'codex' | 'gemini';
      const provInfo = provenanceFor(prov);
      const free = 100 - (p.weekly_used_pct ?? 100);
      const urgency = p.weekly_status === 'use_or_lose' && !provInfo.isEstimate ? 200 : 0;
      return free + urgency + (provInfo.isEstimate ? 0 : 35);
    };
    const best = weekly.reduce((a, b) => (scoreOf(a) >= scoreOf(b) ? a : b));
    const prov = normalizeProviderId(best.provider) as 'claude' | 'codex' | 'gemini';
    const name = providerName(prov);
    const p = provenanceFor(prov);
    const used = Math.round(best.weekly_used_pct ?? 0);
    const left = Math.max(0, 100 - used);
    const resetTxt = best.reset_countdown_pt || best.reset_day_label_pt || null;
    const isUseOrLose = best.weekly_status === 'use_or_lose' && !p.isEstimate && resetTxt;
    return {
      provider: prov,
      name,
      unavailable: false,
      weeklyUsedPct: used,
      resetLabel: resetTxt,
      source: 'weekly',
      ...p,
      headlinePt: isUseOrLose
        ? `${name} renova em ${resetTxt} com ${left}% livre (${p.sourceWordPt}). Use antes de expirar.`
        : `${name} é quem tem mais folga nesta semana (${p.sourceWordPt}). Use em seguida.`,
      headlineEn: isUseOrLose
        ? `${name} resets in ${resetTxt} with ${left}% left (${p.sourceWordEn}). Use it before reset.`
        : `${name} has the most room this week (${p.sourceWordEn}). Use it next.`,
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
  const p = provenanceFor(prov);
  return {
    provider: prov,
    name,
    unavailable: false,
    weeklyUsedPct: null,
    resetLabel: null,
    source: 'fallback',
    ...p,
    headlinePt: `${name} está mais livre agora (${p.sourceWordPt}). Use em seguida.`,
    headlineEn: `${name} is the least busy right now (${p.sourceWordEn}). Use it next.`,
  };
}

export interface ReconciledSavings {
  totalSavedUsd: number;
  localGrossUsd: number;
  reviewReworkUsd: number;
  powerUsd: number;
  cliFilterUsd: number;
  localNetLedgerUsd: number;
  /** M13-06: Minor-unit reconciled values ALREADY scaled to display currency (pass usdToBrl=1 to fmtMoney). */
  displayTotal: number;
  displayLocalGross: number;
  displayReviewRework: number;
  displayPower: number;
  displayCliFilter: number;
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
      totalSavedUsd: (u.nC + cliC) / 100,
      localGrossUsd: u.gC / 100,
      reviewReworkUsd: u.rC / 100,
      powerUsd: u.pC / 100,
      cliFilterUsd: cliC / 100,
      localNetLedgerUsd: u.nC / 100,
      displayTotal: (d.nC + cliDispC) / 100,
      displayLocalGross: d.gC / 100,
      displayReviewRework: d.rC / 100,
      displayPower: d.pC / 100,
      displayCliFilter: cliDispC / 100,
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
    totalSavedUsd: (netLocalC + cliC) / 100,
    localGrossUsd: grossC / 100,
    reviewReworkUsd: 0,
    powerUsd: pwrC / 100,
    cliFilterUsd: cliC / 100,
    localNetLedgerUsd: netLocalC / 100,
    displayTotal: (netLocalDC + cliDispC) / 100,
    displayLocalGross: grossDC / 100,
    displayReviewRework: 0,
    displayPower: pwrDC / 100,
    displayCliFilter: cliDispC / 100,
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
  detailPaths?: string;
  filesPreview?: string[];
}

/**
 * Builds ranked, plain-language Needs cards with ZERO file paths, ZERO lowercase provider IDs,
 * and ZERO `(s)` pseudo-plurals (Blueprint §3.3 + Critic §2.3).
 */
export function buildNeeds(
  agora: AgoraSnapshot | null | undefined,
  topology: LiveTopologySnapshot | null | undefined,
  nextRec: NextAiRecommendation,
  locale: Locale,
  adaptive?: AdaptiveDashboard | null,
  setup?: SetupStatus | null
): { all: NeedCard[]; top: NeedCard[]; overflowCount: number; urgentCount: number } {
  if (!agora) return { all: [], top: [], overflowCount: 0, urgentCount: 0 };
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
    const pName = p?.project ?? b.project;

    if (b.kind === 'needs_you') {
      const waitLane = p?.provider_lanes?.find(
        (l) => l.provider !== 'local' && l.state === 'attention' && l.status_pt.startsWith('Aguardando')
      );
      const aiLabel = waitLane ? providerName(waitLane.provider, locale) : t('Uma IA', 'An AI');
      const id = `needs_you:${pKey || pName}`;
      if (seen.has(id)) continue;
      seen.add(id);
      cards.push({
        id,
        rank: 1,
        tone: 'need',
        urgent: true,
        projectKey: pKey,
        kicker: pName,
        title: t(
          `${aiLabel} está esperando sua resposta em ${pName}.`,
          `${aiLabel} is waiting for your answer in ${pName}.`
        ),
        actionLabel: t('Ver a pergunta', 'See the question'),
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
      if (activeAis.length >= 2) {
        const aName = providerName(activeAis[0].provider, locale);
        const bName = providerName(activeAis[1].provider, locale);
        cards.push({
          id,
          rank: 2,
          tone: 'need',
          urgent: true,
          projectKey: pKey,
          kicker: pName,
          title: t(
            `${aName} e ${bName} estão editando ${pName} sem coordenação.`,
            `${aName} and ${bName} are editing ${pName} without file leases.`
          ),
          actionLabel: t('Coordenar no Fluxo', 'Coordinate in Flow'),
          actionKind: 'coordinate',
          project: p,
          blocker: b,
          detailPaths: locale === 'en' ? b.detail_en || b.detail_pt : b.detail_pt,
          filesPreview: Array.isArray(b.files_preview) ? b.files_preview : [],
        });
      } else {
        const lone = activeAis[0];
        const aiLabel = lone ? providerName(lone.provider, locale) : 'Claude';
        const cnt = lone?.session_count ?? Math.max(2, p?.sessions.length ?? 2);
        cards.push({
          id,
          rank: 6,
          tone: 'plain',
          urgent: false,
          projectKey: pKey,
          kicker: pName,
          title: t(
            `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'pt')} de ${aiLabel} abertas em ${pName}.`,
            `${tn(cnt, ['sessão', 'sessões'], ['session', 'sessions'], 'en')} of ${aiLabel} open in ${pName}.`
          ),
          actionLabel: t('Ver sessões', 'See sessions'),
          actionKind: 'summary',
          project: p,
          blocker: b,
          detailPaths: locale === 'en' ? b.detail_en || b.detail_pt : b.detail_pt,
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
  // M15-09 + M16-05 + C16-CL-M01: Explicit provenance allowlist (unknown/missing defaults to estimated) + null-guard on pct!
  if (!nextRec.unavailable) {
    for (const pn of topology?.providers ?? []) {
      if (pn.provider !== 'claude' && pn.provider !== 'codex' && pn.provider !== 'gemini') continue;
      const coordProv = adaptive?.weekly_coordinator?.providers.find((x) => x.provider === pn.provider);
      const rawSrc = coordProv ? coordProv.data_source : pn.weekly_data_source;
      const isTrusted =
        rawSrc === 'live_telemetry' || rawSrc === 'user_calibrated' || rawSrc === 'mcp_report';
      if (!isTrusted) continue;
      const rawPct = coordProv ? coordProv.weekly_used_pct : pn.weekly_used_pct;
      if (rawPct == null || !Number.isFinite(rawPct)) continue;
      const pct = Math.round(rawPct);
      if (pct >= 90 && pn.active_count > 0 && pn.provider !== nextRec.provider) {
        const aiLabel = providerName(pn.provider, locale);
        const id = `quota:${pn.provider}`;
        if (seen.has(id)) continue;
        seen.add(id);
        const resetTxt =
          (coordProv ? coordProv.reset_countdown_pt || coordProv.reset_day_label_pt : pn.reset_countdown_pt || pn.reset_day_label_pt) ||
          t('esta semana', 'this week');
        const srcWord =
          rawSrc === 'live_telemetry'
            ? t('medido', 'measured')
            : t('calibrado', 'synced');
        const matchedProj = pn.current_project ? byName.get(pn.current_project.toLowerCase()) : undefined;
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
        });
      }
    }
  }

  // Rank 5: Long conversation (obese session or >= 200k tokens)
  if (!nextRec.unavailable) {
    const connectedList: Array<'claude' | 'codex' | 'gemini'> = (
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
    for (const p of agora.projects) {
      if (p.has_obese_session || (p.peak_session_tokens ?? 0) >= 200_000) {
        const id = `long:${p.project_key ?? p.project}`;
        if (seen.has(id)) continue;
        seen.add(id);
        const lane = p.provider_lanes?.find((l) => l.provider !== 'local' && l.session_count > 0);
        const aiLabel = providerName(lane?.provider ?? 'claude', locale);
        const rawSrc = normalizeProviderId(lane?.provider ?? 'claude');
        const srcProv: 'claude' | 'codex' | 'gemini' = rawSrc === 'local' ? 'claude' : rawSrc;
        // M13-10: Never advertise a disconnected provider as handoff target!
        const targetProv: 'claude' | 'codex' | 'gemini' =
          nextRec.provider !== srcProv && connectedList.includes(nextRec.provider)
            ? nextRec.provider
            : connectedList.find((c) => c !== srcProv) ?? connectedList[0] ?? nextRec.provider;
        cards.push({
          id,
          rank: 5,
          tone: 'plain',
          urgent: false,
          projectKey: p.project_key ?? null,
          kicker: p.project,
          title: t(
            `A conversa de ${aiLabel} em ${p.project} está ficando longa.`,
            `${aiLabel}'s conversation in ${p.project} is getting long.`
          ),
          actionLabel: t(`Passar para ${providerName(targetProv, locale)}…`, `Hand off to ${providerName(targetProv, locale)}…`),
          actionKind: 'handoff',
          project: p,
          sourceProvider: srcProv,
          targetProvider: targetProv,
        });
      }
    }
  }

  cards.sort((a, b) => a.rank - b.rank || a.kicker.localeCompare(b.kicker));
  const urgentCount = cards.filter((c) => c.urgent).length;
  return {
    all: cards,
    top: cards.slice(0, 3),
    overflowCount: Math.max(0, cards.length - 3),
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
    if (lane.status_pt.startsWith('Aguardando')) {
      return { tone: 'need', label: t('Esperando você', 'Waiting on you') };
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
function splitShellCommands(raw: string): Array<{ seg: string; opBefore: string | null }> {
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
      if (cur.trim()) out.push({ seg: cur.trim(), opBefore });
      cur = '';
      opBefore = two;
      i++;
      continue;
    }
    if (ch === ';' || ch === '|' || ch === '&') {
      if (cur.trim()) out.push({ seg: cur.trim(), opBefore });
      cur = '';
      opBefore = ch;
      continue;
    }
    cur += ch;
  }
  // M16-04: Preserve trailing operators (e.g. `pytest &`!) so backgrounding never escapes classification
  if (cur.trim() || opBefore) out.push({ seg: cur.trim(), opBefore });
  return out;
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
  // M15-08 + M16-04: reject collection-only / dry-run flags including `=value` assignments (`--listTests=true`, `--co=1`)!
  if (
    /(?:^|\s)(?:--help|-h|--version|-V|--dry-run|--list|--listTests|--list-tests|--collect-only|--co)(?:=\S+)?(?:\s|$)/.test(
      trimmed
    )
  ) {
    return 'custom';
  }
  if (/^git\s+diff\b.*--check\b/.test(s)) return 'whitespace';
  if (/^cargo\s+test\b/.test(s)) {
    if (/(?:^|\s)(?:--no-run|--list)\b/.test(s)) return 'build';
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
  const tokens = splitShellCommands(raw);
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
  strength: VerifyStrengthKind;
}

function mapKnownReason(raw: string | null | undefined, locale: Locale): string | null {
  if (!raw || !raw.trim()) return null;
  if (locale === 'pt') return raw.trim();
  const s = raw.trim();
  if (/timeout|tempo limite|timed out/i.test(s)) return 'The run timed out before finishing.';
  if (/verify_cmd|verifica[cç][aã]o falhou|test.*fail/i.test(s)) return 'The verification command failed.';
  if (/toctou|modificado ap[oó]s/i.test(s)) return 'Files changed after the check ran.';
  if (/worktree/i.test(s)) return 'The safe copy worktree was unavailable.';
  if (/nenhuma altera[cç][aã]o|no changes|empty/i.test(s)) return 'No file changes were produced.';
  if (/sem resposta|conex[aã]o|connection|ollama/i.test(s)) return 'Could not reach the local model.';
  return null;
}

/**
 * Shared verdict selector for BOTH Runs list AND Run Drawer (Blueprint §4.3 + Critic §2.2 + Codex M11-05).
 * Green tone ONLY when Tests or Build passed; in-place runs never show fingerprint language.
 */
export function runVerdict(wo: WorkOrder, locale: Locale): RunVerdictInfo {
  const t = (pt: string, en: string) => (locale === 'en' ? en : pt);
  const strength = verifyStrength(wo.verify_cmd);
  const sendTarget = providerName(wo.escalate_to || wo.requested_by || 'codex', locale);
  const mappedSub = mapKnownReason(wo.error, locale);

  if (wo.status === 'queued') {
    return {
      title: t('Aguardando a vez.', 'Waiting its turn.'),
      listLabel: t('Na fila', 'Queued'),
      sub: null,
      tone: 'quiet',
      action: 'none',
      actionTarget: sendTarget,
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
        action: 'send',
        actionTarget: sendTarget,
        strength,
      };
    }
    if (wo.verify_passed !== true) {
      return {
        title: t('Terminou, mas ninguém conferiu.', 'Finished, but nobody checked it.'),
        listLabel: t('Sem conferência', 'Unverified'),
        sub: mappedSub,
        tone: 'need',
        action: 'send',
        actionTarget: sendTarget,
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
      action: 'send',
      actionTarget: sendTarget,
      strength,
    };
  }

  return {
    title: t('Não terminou.', 'Did not finish.'),
    listLabel: t('Não terminou', 'Did not finish'),
    sub: mappedSub,
    tone: 'fail',
    action: 'send',
    actionTarget: sendTarget,
    strength,
  };
}
