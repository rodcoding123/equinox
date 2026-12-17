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

/** Safe data-URI conversion for QR SVGs (eliminates dangerouslySetInnerHTML XSS vector). */
export function qrSvgToDataUri(svg: string | null | undefined): string | null {
  if (!svg || !svg.trim().startsWith('<svg')) return null;
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg.trim())}`;
}

export interface NextAiRecommendation {
  provider: 'claude' | 'codex' | 'gemini';
  name: string;
  weeklyUsedPct: number | null;
  resetLabel: string | null;
  source: 'weekly' | 'fallback';
  isEstimate: boolean;
  sourceWordPt: string;
  sourceWordEn: string;
}

/**
 * Single source of truth for "Which AI to use next?" shared across Now, Health > Limits, and Handoff.
 * Reads weekly quota headroom from the topology snapshot and provenance (`measured`/`reported`/`estimate`) from adaptive.
 */
export function nextAi(
  topology: LiveTopologySnapshot | null | undefined,
  setup: SetupStatus | null | undefined,
  agora: AgoraSnapshot | null | undefined,
  adaptive?: AdaptiveDashboard | null
): NextAiRecommendation {
  const connected: Record<string, boolean> = {
    claude: setup?.claude_connected ?? true,
    codex: setup?.codex_connected ?? true,
    gemini: setup?.gemini_connected ?? true,
  };
  const provenanceFor = (prov: 'claude' | 'codex' | 'gemini') => {
    const src = adaptive?.weekly_coordinator?.providers.find((p) => p.provider === prov)?.data_source;
    if (src === 'live_telemetry') {
      return { isEstimate: false, sourceWordPt: 'medido', sourceWordEn: 'measured' };
    }
    if (src === 'mcp_report' || src === 'user_calibrated') {
      return { isEstimate: false, sourceWordPt: 'informado', sourceWordEn: 'reported' };
    }
    return { isEstimate: true, sourceWordPt: 'estimativa', sourceWordEn: 'estimate' };
  };
  const weekly = (topology?.providers ?? []).filter(
    (p) =>
      (p.provider === 'claude' || p.provider === 'codex' || p.provider === 'gemini') &&
      connected[p.provider] !== false &&
      typeof p.weekly_used_pct === 'number'
  );
  if (weekly.length > 0) {
    const best = weekly.reduce((a, b) =>
      (a.weekly_used_pct ?? 100) <= (b.weekly_used_pct ?? 100) ? a : b
    );
    const prov = normalizeProviderId(best.provider) as 'claude' | 'codex' | 'gemini';
    return {
      provider: prov,
      name: providerName(prov),
      weeklyUsedPct: Math.round(best.weekly_used_pct ?? 0),
      resetLabel: best.reset_countdown_pt || best.reset_day_label_pt || null,
      source: 'weekly',
      ...provenanceFor(prov),
    };
  }
  const fallbackId = normalizeProviderId(
    agora?.coolest_provider_id || agora?.coolest_provider || 'codex'
  );
  const prov = fallbackId === 'local' ? 'codex' : fallbackId;
  return {
    provider: prov,
    name: providerName(prov),
    weeklyUsedPct: null,
    resetLabel: null,
    source: 'fallback',
    ...provenanceFor(prov),
  };
}

export interface ReconciledSavings {
  totalSavedUsd: number;
  localGrossUsd: number;
  reviewReworkUsd: number;
  powerUsd: number;
  cliFilterUsd: number;
  localNetLedgerUsd: number;
  isReconciled: boolean;
}

/**
 * Single reconciled savings figure shared by Now cards, the Savings drawer, Costs, and Limits.
 * Explicitly accounts for Review & Rework and Electricity so the breakdown sums to the cent.
 */
export function savedUsd(
  economics: EconomicsReport | null | undefined,
  adaptive: AdaptiveDashboard | null | undefined
): ReconciledSavings {
  const cli = Math.round((economics?.savings.cli_and_context_savings_usd ?? 0) * 100) / 100;
  if (adaptive?.summary_totals && adaptive.summary_totals.total_trajectories > 0) {
    const grossC = Math.round(adaptive.summary_totals.total_gross_usd * 100);
    const revC = Math.round(adaptive.summary_totals.total_review_rework_usd * 100);
    const pwrC = Math.round(adaptive.summary_totals.total_energy_usd * 100);
    const netLedgerC = Math.round(adaptive.summary_totals.total_net_roi_usd * 100);
    const cliC = Math.round(cli * 100);
    const totalC = Math.max(0, netLedgerC + cliC);
    return {
      totalSavedUsd: totalC / 100,
      localGrossUsd: grossC / 100,
      reviewReworkUsd: revC / 100,
      powerUsd: pwrC / 100,
      cliFilterUsd: cliC / 100,
      localNetLedgerUsd: netLedgerC / 100,
      isReconciled: true,
    };
  }
  const gross = economics?.savings.local_gpu_savings_usd ?? 0;
  const pwr = economics?.savings.local_gpu_power_usd ?? 0;
  const direct = economics?.savings.direct_equinox_saved_usd ?? Math.max(0, gross + cli - pwr);
  return {
    totalSavedUsd: Math.round(direct * 100) / 100,
    localGrossUsd: Math.round(gross * 100) / 100,
    reviewReworkUsd: 0,
    powerUsd: Math.round(pwr * 100) / 100,
    cliFilterUsd: cli,
    localNetLedgerUsd: Math.round((gross - pwr) * 100) / 100,
    isReconciled: false,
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
  actionKind: 'summary' | 'review' | 'protect' | 'handoff';
  project?: ProjectPulse;
  blocker?: AgoraBlocker;
  targetProvider?: 'claude' | 'codex' | 'gemini';
  sourceProvider?: 'claude' | 'codex' | 'gemini';
  detailPaths?: string;
}

/**
 * Builds ranked, plain-language Needs cards with ZERO file paths, ZERO lowercase provider IDs,
 * and ZERO `(s)` pseudo-plurals (Blueprint §3.3 + Critic §2.3).
 */
export function buildNeeds(
  agora: AgoraSnapshot | null | undefined,
  topology: LiveTopologySnapshot | null | undefined,
  nextRec: NextAiRecommendation,
  locale: Locale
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
            `${aName} e ${bName} estão mexendo em ${pName} ao mesmo tempo.`,
            `${aName} and ${bName} are editing ${pName} at the same time.`
          ),
          actionLabel: t(`Reservar para ${aName} · 20 min`, `Lock for ${aName} · 20 min`),
          actionKind: 'protect',
          project: p,
          blocker: b,
          detailPaths: locale === 'en' ? b.detail_en || b.detail_pt : b.detail_pt,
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

  // Rank 4: Weekly use >= 90% on an AI currently working
  for (const pn of topology?.providers ?? []) {
    if (pn.provider !== 'claude' && pn.provider !== 'codex' && pn.provider !== 'gemini') continue;
    const pct = Math.round(pn.weekly_used_pct ?? 0);
    if (pct >= 90 && pn.active_count > 0 && pn.provider !== nextRec.provider) {
      const aiLabel = providerName(pn.provider, locale);
      const id = `quota:${pn.provider}`;
      if (seen.has(id)) continue;
      seen.add(id);
      const resetTxt = pn.reset_countdown_pt || pn.reset_day_label_pt || t('esta semana', 'this week');
      const matchedProj = pn.current_project ? byName.get(pn.current_project.toLowerCase()) : undefined;
      cards.push({
        id,
        rank: 4,
        tone: 'plain',
        urgent: false,
        projectKey: matchedProj?.project_key ?? null,
        kicker: aiLabel,
        title: t(
          `${aiLabel} já usou ${pct}% da semana (estimativa). Renova em ${resetTxt}.`,
          `${aiLabel} has used ${pct}% of this week (estimate). Resets in ${resetTxt}.`
        ),
        actionLabel: t(`Passar para ${nextRec.name}…`, `Hand off to ${nextRec.name}…`),
        actionKind: 'handoff',
        project: matchedProj,
        sourceProvider: pn.provider,
        targetProvider: nextRec.provider,
      });
    }
  }

  // Rank 5: Long conversation (obese session or >= 200k tokens)
  for (const p of agora.projects) {
    if (p.has_obese_session || (p.peak_session_tokens ?? 0) >= 200_000) {
      const id = `long:${p.project_key ?? p.project}`;
      if (seen.has(id)) continue;
      seen.add(id);
      const lane = p.provider_lanes?.find((l) => l.provider !== 'local' && l.session_count > 0);
      const aiLabel = providerName(lane?.provider ?? 'claude', locale);
      const srcProv = normalizeProviderId(lane?.provider ?? 'claude');
      const targetProv = srcProv === nextRec.provider ? (srcProv === 'codex' ? 'claude' : 'codex') : nextRec.provider;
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
        sourceProvider: srcProv === 'local' ? 'claude' : srcProv,
        targetProvider: targetProv,
      });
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

/** Codex M11-05 + Critic §2.2: Never overstate a `git diff --check` as full test verification! */
export function verifyStrength(verifyCmd: string | null | undefined): VerifyStrengthKind {
  const c = (verifyCmd || '').trim().toLowerCase();
  if (!c) return 'none';
  if (/\bgit\s+diff\s+--check\b/.test(c)) return 'whitespace';
  if (/\b(cargo\s+test|vitest|jest|pytest|go\s+test|npm\s+test|node\s+--test|phpunit|rspec|playwright)\b/.test(c)) {
    return 'tests';
  }
  if (/\b(cargo\s+build|cargo\s+check|tsc|vite\s+build|npm\s+run\s+build|next\s+build|webpack|go\s+build)\b/.test(c)) {
    return 'build';
  }
  if (/\b(eslint|clippy|ruff|flake8|node\s+--check|prettier|biome|stylelint)\b/.test(c)) {
    return 'lint';
  }
  return 'custom';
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
