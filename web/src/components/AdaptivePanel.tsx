import { useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  AlertTriangle,
  CalendarClock,
  Check,
  Coins,
  Cpu,
  Gauge,
  Radio,
  RotateCcw,
  ShieldCheck,
  SlidersHorizontal,
  Sparkles,
  TrendingUp,
} from 'lucide-react';
import {
  AdaptiveDashboard,
  AdaptiveProfileView,
  api,
  fmtMoney,
  fmtTime,
  fmtTokens,
  FrontierCurvePoint,
  PlanComboEvaluation,
} from '../api';
import { fetchCached, getCached, invalidateCachedPrefix } from '../cache';
import { useLocale } from '../i18n';
import { humanComplexityLabel, summarizeRealCurve, translateAdaptiveText } from '../selectors';
import { providerColor } from './providerColor';

interface Props {
  refreshTick: number;
  onToast: (msg: string) => void;
}

const WEEKDAYS = [
  { id: 0, pt: 'Seg', en: 'Mon' },
  { id: 1, pt: 'Ter', en: 'Tue' },
  { id: 2, pt: 'Qua', en: 'Wed' },
  { id: 3, pt: 'Qui', en: 'Thu' },
  { id: 4, pt: 'Sex', en: 'Fri' },
  { id: 5, pt: 'Sáb', en: 'Sat' },
  { id: 6, pt: 'Dom', en: 'Sun' },
];

function weeklyPillTone(status: string): string {
  if (status === 'use_or_lose') return 'amber';
  if (status === 'surplus') return 'green';
  if (status === 'critical') return 'red';
  if (status === 'hot') return 'amber';
  return 'gray';
}

function friendlyModelLabel(raw: string): string {
  const s = (raw || '').trim();
  if (!s) return s;
  if (s.startsWith('hf:')) {
    const tail = s.slice(3).split('/').pop() || s.slice(3);
    const noExt = tail.replace(/-\d{5}-of-\d{5}\.gguf$/i, '').replace(/\.gguf$/i, '');
    const m = noExt.match(/^(.*?)(?:[-_](?:GSQ|RCO|UD|Q\d|IQ\d).*)$/i);
    const base = (m ? m[1] : noExt).replace(/[-_]+/g, ' ').trim();
    const q = noExt.match(/(IQ\d(?:_[A-Z0-9]+)?|Q\d(?:_[A-Z0-9_]+)?)/i);
    if (q) {
      const qShort = q[1].split('_')[0].toUpperCase();
      return `${base} (${qShort})`;
    }
    return base || tail;
  }
  if (s.startsWith('local:')) {
    const parts = s.split(':');
    if (parts.length >= 2 && parts[1]) return parts[1];
  }
  return s;
}

function verdictPillTone(verdict: string): string {
  if (verdict === 'otimo') return 'green';
  if (verdict === 'lucrativo') return 'blue';
  if (verdict === 'calibrando') return 'blue';
  if (verdict === 'saturado') return 'red';
  return 'gray';
}

function verdictLabel(verdict: string, en: boolean): string {
  if (verdict === 'otimo') return en ? '★ Sweet spot' : '★ Ponto ótimo';
  if (verdict === 'lucrativo') return en ? 'Profitable' : 'Lucrativo';
  if (verdict === 'calibrando') return en ? 'Calibrating' : 'Calibrando';
  if (verdict === 'saturado') return en ? 'Saturated' : 'Saturado';
  return en ? 'Break-even' : 'Equilíbrio';
}

export function AdaptivePanel({ refreshTick, onToast }: Props) {
  const { t, tn, locale } = useLocale();
  const isEn = locale === 'en';
  const trAdaptive = (raw: string | null | undefined): string => translateAdaptiveText(raw, isEn);
  const [dash, setDash] = useState<AdaptiveDashboard | null>(() => getCached('adaptive'));
  const [loading, setLoading] = useState(() => !getCached('adaptive'));
  const [busy, setBusy] = useState<string | null>(null);
  const [slidersOpen, setSlidersOpen] = useState(false);
  const slidersOpenRef = useRef(false);
  const slidersDirtyRef = useRef(false);
  const slidersEditSeqRef = useRef(0);
  useEffect(() => {
    slidersOpenRef.current = slidersOpen;
    if (!slidersOpen) {
      slidersDirtyRef.current = false;
    }
  }, [slidersOpen]);
  const [curveFilter, setCurveFilter] = useState<string>('all');
  const [curveModelScope, setCurveModelScope] = useState<'all' | 'active'>('all');
  const [hoverCurveIdx, setHoverCurveIdx] = useState<number | null>(null);
  const [showAllCurveRows, setShowAllCurveRows] = useState(false);
  const [showHistoricalModels, setShowHistoricalModels] = useState(false);

  // Live Quota Calibration inline state + Smart Plan Optimizer budget slider
  const [calibratingProv, setCalibratingProv] = useState<string | null>(null);
  const [calibratePct, setCalibratePct] = useState<number>(25);
  const [budgetSliderUsd, setBudgetSliderUsd] = useState<number>(240);

  // Editable budget slider state
  const [ramGb, setRamGb] = useState(6);
  const [vramPct, setVramPct] = useState(80);
  const [cpuPct, setCpuPct] = useState(75);
  const [gpuPct, setGpuPct] = useState(70);
  const [maxLvl, setMaxLvl] = useState(4);

  async function load(force = false, expectedEditSeq?: number) {
    try {
      const d = await fetchCached('adaptive', () => api.adaptiveDashboard(), {
        maxAgeMs: 18_000,
        force,
      });
      setDash(d);
      // Protect unsaved slider edits — EVEN edits made while an explicit save/preset request was in flight!
      const canForceSync =
        expectedEditSeq !== undefined && slidersEditSeqRef.current === expectedEditSeq;
      if (canForceSync || !slidersOpenRef.current || !slidersDirtyRef.current) {
        setRamGb(d.budget.min_free_ram_gb);
        setVramPct(d.budget.max_vram_pct);
        setCpuPct(d.budget.max_cpu_pct);
        setGpuPct(d.budget.max_gpu_util_pct);
        setMaxLvl(d.budget.max_level_cap);
        if (canForceSync) {
          slidersDirtyRef.current = false;
        }
      }
      if (d.portfolio_optimizer?.best_value) {
        setBudgetSliderUsd((prev) =>
          prev === 240 ? Math.max(40, Math.round(d.portfolio_optimizer!.best_value.monthly_cost_usd)) : prev
        );
      }
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao carregar Economia Adaptativa.');
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    load(refreshTick > 0);
  }, [refreshTick]);

  const cur = (dash?.currency === 'BRL' ? 'BRL' : 'USD') as 'USD' | 'BRL';
  const fx = dash?.usd_to_brl || 5.8;
  const money = (usd: number, decimals = 2) => fmtMoney(usd, cur, fx, { decimals });

  async function applyBudget(patch: Parameters<typeof api.adaptiveUpdateBudget>[0], toastMsg: string) {
    const seqAtStart = slidersEditSeqRef.current;
    setBusy('budget');
    try {
      await api.adaptiveUpdateBudget(patch);
      invalidateCachedPrefix('adaptive');
      if (slidersEditSeqRef.current === seqAtStart) {
        slidersDirtyRef.current = false;
      }
      onToast(toastMsg);
      await load(true, seqAtStart);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao salvar limites de recursos.', 'Failed to save resource limits.'));
    } finally {
      setBusy(null);
    }
  }

  async function applyWeekly(patch: Parameters<typeof api.adaptiveUpdateWeekly>[0], toastMsg: string) {
    setBusy('weekly');
    try {
      await api.adaptiveUpdateWeekly(patch);
      invalidateCachedPrefix('adaptive');
      invalidateCachedPrefix('economics:');
      invalidateCachedPrefix('topology');
      onToast(toastMsg);
      await load(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao atualizar coordenação semanal.', 'Failed to update weekly relay.'));
    } finally {
      setBusy(null);
    }
  }

  async function applyProfileAction(
    profile: AdaptiveProfileView,
    action: 'set_level' | 'probe_next' | 'reset_auto',
    level?: number
  ) {
    setBusy(`prof_${profile.provider}`);
    try {
      await api.adaptiveUpdateProfile({
        provider: profile.provider,
        local_model: profile.local_model,
        action,
        level,
      });
      invalidateCachedPrefix('adaptive');
      invalidateCachedPrefix('topology');
      onToast(
        action === 'probe_next'
          ? t(`Sonda +1 degrau ativada para ${profile.provider_label}.`, `+1 level probe enabled for ${profile.provider_label}.`)
          : action === 'reset_auto'
            ? t(`Modo automático reativado para ${profile.provider_label}.`, `Auto mode restored for ${profile.provider_label}.`)
            : t(`${profile.provider_label} ajustado para L${level}.`, `${profile.provider_label} set to L${level}.`)
      );
      await load(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao ajustar perfil adaptativo.', 'Failed to update adaptive profile.'));
    } finally {
      setBusy(null);
    }
  }

  const visibleProfiles = useMemo(() => {
    if (!dash) return [];
    return showHistoricalModels
      ? dash.profiles
      : dash.profiles.filter((p) => p.is_active_model);
  }, [dash, showHistoricalModels]);

  const historicalCount = useMemo(
    () => (dash ? dash.profiles.filter((p) => !p.is_active_model).length : 0),
    [dash]
  );

  const filteredCurve: FrontierCurvePoint[] = useMemo(() => {
    if (!dash) return [];
    const activeLower = (dash.active_local_model || '').toLowerCase();
    return dash.curve
      .filter((c) => (curveFilter === 'all' ? true : c.provider === curveFilter))
      .filter((c) =>
        curveModelScope === 'active'
          ? (c.local_model || '').toLowerCase() === activeLower
          : true
      );
  }, [dash, curveFilter, curveModelScope]);

  // Aggregate curve by level (L0..L4) using verified runs for monetary averages so unverified 0-ROI rows never dilute real bars!
  const chartLevels = useMemo(() => {
    const map = new Map<
      number,
      {
        level: number;
        runs: number;
        verifiedRuns: number;
        gross: number;
        review: number;
        net: number;
        okRate: number;
        optimal: boolean;
      }
    >();
    for (const pt of filteredCurve) {
      const curItem = map.get(pt.level) ?? {
        level: pt.level,
        runs: 0,
        verifiedRuns: 0,
        gross: 0,
        review: 0,
        net: 0,
        okRate: 0,
        optimal: false,
      };
      const ver = pt.verified_runs ?? pt.runs;
      curItem.runs += pt.runs;
      if (ver > 0) {
        curItem.gross += pt.avg_gross_usd * ver;
        curItem.review += pt.avg_review_usd * ver;
        curItem.net += pt.avg_net_roi_usd * ver;
        curItem.okRate += pt.first_pass_pct * ver;
        curItem.verifiedRuns += ver;
      }
      if (pt.verdict === 'otimo') curItem.optimal = true;
      map.set(pt.level, curItem);
    }
    const aggregated = Array.from(map.values())
      .sort((a, b) => a.level - b.level)
      .map((x) => ({
        level: x.level,
        runs: x.runs,
        verifiedRuns: x.verifiedRuns,
        avgGross: x.verifiedRuns > 0 ? x.gross / x.verifiedRuns : 0,
        avgReview: x.verifiedRuns > 0 ? x.review / x.verifiedRuns : 0,
        avgNet: x.verifiedRuns > 0 ? x.net / x.verifiedRuns : 0,
        okPct: x.verifiedRuns > 0 ? Math.round(x.okRate / x.verifiedRuns) : 0,
        optimal: false,
      }));
    // P1-04: Recompute the single aggregated sweet spot AFTER weighting verified runs — never star a negative or suboptimal level!
    let bestIdx = -1;
    for (let i = 0; i < aggregated.length; i++) {
      const curItem = aggregated[i];
      if (curItem.verifiedRuns <= 0 || curItem.avgNet <= 0) continue;
      if (
        bestIdx === -1 ||
        curItem.avgNet > aggregated[bestIdx].avgNet ||
        (curItem.avgNet === aggregated[bestIdx].avgNet && curItem.verifiedRuns > aggregated[bestIdx].verifiedRuns)
      ) {
        bestIdx = i;
      }
    }
    if (bestIdx !== -1) aggregated[bestIdx].optimal = true;
    return aggregated;
  }, [filteredCurve]);

  if (loading && !dash) {
    return (
      <div className="st-panel" style={{ padding: 28, textAlign: 'center', color: 'var(--eq-ink-3)' }}>
        {t('Calibrando limites do computador e curva de trajetória…', 'Calibrating computer limits and trajectory curve…')}
      </div>
    );
  }
  if (!dash) return null;

  const env = dash.envelope;
  const wq = dash.weekly_coordinator;
  const tot = dash.summary_totals;

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 18, minWidth: 0, maxWidth: '100%' }}>
      {/* Top 4-KPI Hairline Strip */}
      <div className="st-strip">
        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t('ROI Líquido GPU (histórico)', 'Local GPU Net ROI (all-time)')}</span>
            <span className={`eq-pill ${tot.total_net_roi_usd >= 0 ? 'green' : 'red'}`}>
              {tot.total_trajectories} jobs
            </span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 22 }}>
            {tot.total_net_roi_usd >= 0 ? '+' : ''}
            {money(tot.total_net_roi_usd, 2)}
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>
              {t('Só GPU · sem filtro CLI · Bruto', 'GPU only · excl. CLI filter · Gross')} {money(tot.total_gross_usd, 2)} ·{' '}
              {t('Rev.', 'Rework')} −{money(tot.total_review_rework_usd, 2)}
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t('Folga & GPU Ociosa', 'Headroom & Idle GPU')}</span>
            <span className={`eq-pill ${env.within_budget ? 'green' : 'amber'}`} style={{ whiteSpace: 'nowrap' }}>
              {env.within_budget ? t('Dentro do teto', 'Within budget') : t('Pausado', 'Paused')}
            </span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 22 }}>
            {env.gpu_idle_opportunity_pct}%
            <span style={{ fontSize: 12, fontWeight: 500, color: 'var(--eq-ink-3)' }}> {t('livre', 'free')}</span>
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>
              RAM {env.ram_free_gb.toFixed(1)} GB {t('livre', 'free')} · CPU {env.cpu_load_pct}% ·{' '}
              {tn(env.active_ai_sessions, ['IA', 'IAs'], ['AI', 'AIs'])}
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t('Acerto 1ª Passagem', 'First-Pass Rate')}</span>
            {tot.rework_events_caught > 0 && (
              <span className="eq-pill amber">{tot.rework_events_caught} {t('retrab.', 'rework')}</span>
            )}
          </div>
          <div className="st-hero-num" style={{ fontSize: 22 }}>
            {tot.overall_first_pass_pct}%
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>
              {t(`Retrabalho real: ${tot.overall_rework_pct}% (descontado do ROI)`, `Actual rework: ${tot.overall_rework_pct}% (deducted from ROI)`)}
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t('Relay Semanal', 'Weekly Relay')}</span>
            <span className="eq-pill blue">{wq.distinct_reset_days} resets</span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 19 }}>
            {wq.priority_label}
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>{t('Maior folga / prioridade agora', 'Most headroom / priority now')}</span>
          </div>
        </div>
      </div>

      {/* SECTION 1: Live Weekly Quota Sync (Real Telemetry + MCP Reports + Individual Tier Selectors) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <CalendarClock size={13} /> {t('Cotas Semanais (Telemetria Real + MCP)', 'Weekly Quotas (Live Telemetry + MCP)')}
          </span>
          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <button
              className="eq-btn primary sm"
              disabled={busy === 'ask_quota'}
              onClick={async () => {
                setBusy('ask_quota');
                try {
                  const res = await api.adaptiveAskProvidersQuota();
                  invalidateCachedPrefix('adaptive');
                  invalidateCachedPrefix('topology');
                  onToast(t(res.message || 'Telemetria sincronizada e pedido MCP enviado!', 'Telemetry synced and MCP quota request sent!'));
                  await load(true);
                } catch (err) {
                  onToast(err instanceof Error ? err.message : t('Erro ao sincronizar cotas.', 'Failed to sync quotas.'));
                } finally {
                  setBusy(null);
                }
              }}
            >
              <Radio size={11} /> {busy === 'ask_quota' ? t('Sincronizando…', 'Syncing…') : t('Sincronizar / Perguntar via MCP', 'Sync / Ask via MCP')}
            </button>
          </div>
        </div>

        <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 10,
              flexWrap: 'wrap',
              padding: '9px 12px',
              borderRadius: 10,
              background: 'var(--eq-canvas)',
              border: '1px solid var(--eq-line)',
            }}
          >
            <div style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--eq-ink)' }}>
              {trAdaptive(wq.coordinator_headline_pt)}
            </div>
            <span className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
              {t('Atual:', 'Current:')} {money(wq.total_monthly_usd, 0)}{t('/mês', '/mo')} · {wq.distinct_reset_days} {t('resets/sem', 'resets/wk')}
            </span>
          </div>

          <div
            style={{
              display: 'grid',
              gridTemplateColumns: 'repeat(auto-fit, minmax(255px, 1fr))',
              gap: 12,
            }}
          >
            {wq.providers.map((wp) => {
              const color = providerColor(wp.provider);
              const isPriority = wp.provider === wq.priority_provider;
              const src = wp.data_source || 'estimated_api';
              const srcTone =
                src === 'live_telemetry'
                  ? 'green'
                  : src === 'mcp_report' || src === 'user_calibrated'
                    ? 'blue'
                    : 'gray';
              const providerTiers = (dash.portfolio_optimizer?.tiers_catalog ?? []).filter(
                (t) => t.provider === wp.provider
              );
              const isCalibrating = calibratingProv === wp.provider;

              return (
                <div
                  key={wp.provider}
                  style={{
                    border: `1px solid ${isPriority ? 'rgba(0,102,255,0.42)' : 'var(--eq-line)'}`,
                    borderRadius: 12,
                    padding: 13,
                    background: 'var(--eq-card)',
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 9,
                  }}
                >
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6, flexWrap: 'wrap' }}>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontWeight: 600, fontSize: 13 }}>
                      <span style={{ width: 8, height: 8, borderRadius: '50%', background: color }} />
                      {wp.label}
                    </span>
                    <div style={{ display: 'flex', gap: 4, alignItems: 'center' }}>
                      <span className={`eq-pill ${srcTone}`} style={{ fontSize: 9.5, padding: '1px 6px' }}>
                        {trAdaptive(wp.data_source_label_pt || t('Estimado', 'Estimated'))}
                      </span>
                      <span className={`eq-pill ${weeklyPillTone(wp.status)}`} style={{ fontSize: 10 }}>
                        {trAdaptive(wp.status_label_pt)}
                      </span>
                    </div>
                  </div>

                  {/* Independent Tier Selector per Provider */}
                  {providerTiers.length > 0 && (
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6, fontSize: 11.5 }}>
                      <label htmlFor={`eq-tier-${wp.provider}`} style={{ color: 'var(--eq-ink-3)' }}>{t('Plano:', 'Plan:')}</label>
                      <select
                        id={`eq-tier-${wp.provider}`}
                        className="eq-input"
                        style={{ padding: '2px 6px', fontSize: 11.5, height: 26, flex: 1, maxWidth: 165 }}
                        value={wp.tier_id || providerTiers[0]?.id}
                        disabled={busy === 'weekly'}
                        onChange={(e) => {
                          const tid = e.target.value;
                          const body =
                            wp.provider === 'claude'
                              ? { claude_tier: tid }
                              : wp.provider === 'codex'
                                ? { codex_tier: tid }
                                : { gemini_tier: tid };
                          applyWeekly(body, t(`Plano de ${wp.label} atualizado.`, `${wp.label} plan updated.`));
                        }}
                      >
                        {providerTiers.map((tier) => (
                          <option key={tier.id} value={tier.id}>
                            {isEn ? tier.name.replace(/Grátis/gi, 'Free') : tier.name}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}

                  {/* Honest Weekly Usage Bar (Real Telemetry / MCP / API-$ Estimate) */}
                  <div>
                    <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4, fontVariantNumeric: 'tabular-nums' }}>
                      <span>
                        <strong>{wp.weekly_used_pct}%</strong> {t('usado', 'used')}
                        {wp.weekly_api_usd_used != null && wp.weekly_api_usd_used > 0 && (
                          <span style={{ color: 'var(--eq-ink-3)' }}>
                            {' '}({money(wp.weekly_api_usd_used, 0)} equiv.)
                          </span>
                        )}
                      </span>
                      <span style={{ color: 'var(--eq-ink-3)', fontSize: 10.5 }}>
                        {fmtTokens(wp.weekly_tokens_used)} tok
                      </span>
                    </div>
                    <div style={{ position: 'relative', height: 7, borderRadius: 99, background: 'var(--eq-line)', overflow: 'visible' }}>
                      <div
                        style={{
                          width: `${Math.min(100, wp.weekly_used_pct)}%`,
                          height: '100%',
                          borderRadius: 99,
                          background:
                            wp.status === 'critical'
                              ? '#dc2626'
                              : wp.status === 'hot'
                                ? '#d97706'
                                : color,
                        }}
                      />
                      <div
                        title={t(`Tempo decorrido da semana: ${wp.week_elapsed_pct}%`, `Week elapsed: ${wp.week_elapsed_pct}%`)}
                        style={{
                          position: 'absolute',
                          left: `${Math.min(99, wp.week_elapsed_pct)}%`,
                          top: -2,
                          width: 2,
                          height: 11,
                          borderRadius: 2,
                          background: 'var(--eq-ink-1)',
                          opacity: 0.75,
                        }}
                      />
                    </div>
                    <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginTop: 6, fontSize: 11, color: 'var(--eq-ink-3)' }}>
                      <span>
                        {t('Reseta em', 'Resets in')} <strong>{wp.reset_countdown_pt}</strong> ({trAdaptive(wp.reset_exact_label_pt || wp.reset_day_label_pt)})
                      </span>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
                        {src !== 'live_telemetry' && (
                          <select
                            className="eq-input"
                            aria-label={t(`Dia de reset semanal para ${wp.label}`, `Weekly reset day for ${wp.label}`)}
                            style={{ padding: '2px 4px', fontSize: 10.5, height: 22, width: 54 }}
                            value={wp.reset_weekday}
                            disabled={busy === 'weekly'}
                            title={t('Dia de reset semanal', 'Weekly reset day')}
                            onChange={(e) => {
                              const day = Number(e.target.value);
                              const body =
                                wp.provider === 'claude'
                                  ? { claude_reset_weekday: day }
                                  : wp.provider === 'codex'
                                    ? { codex_reset_weekday: day }
                                    : { gemini_reset_weekday: day };
                              applyWeekly(body, t(`Reset de ${wp.label}: ${WEEKDAYS[day]?.pt}.`, `${wp.label} reset: ${WEEKDAYS[day]?.en}.`));
                            }}
                          >
                            {WEEKDAYS.map((d) => (
                              <option key={d.id} value={d.id}>
                                {isEn ? d.en : d.pt}
                              </option>
                            ))}
                          </select>
                        )}
                        <button
                          type="button"
                          className="eq-btn ghost sm"
                          style={{ padding: '1px 6px', fontSize: 10.5, height: 22 }}
                          onClick={() => {
                            if (isCalibrating) {
                              setCalibratingProv(null);
                            } else {
                              setCalibratingProv(wp.provider);
                              setCalibratePct(wp.weekly_used_pct);
                            }
                          }}
                        >
                          {isCalibrating ? t('Fechar', 'Close') : t('Calibrar %', 'Calibrate %')}
                        </button>
                      </div>
                    </div>
                  </div>

                  {isCalibrating && (
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        gap: 6,
                        padding: '6px 8px',
                        borderRadius: 8,
                        background: 'var(--eq-canvas)',
                        border: '1px solid var(--eq-line)',
                      }}
                    >
                      <label htmlFor={`eq-cal-${wp.provider}`} style={{ fontSize: 11, color: 'var(--eq-ink-2)' }}>{t('Real (%):', 'Actual (%):')}</label>
                      <input
                        id={`eq-cal-${wp.provider}`}
                        type="number"
                        min={0}
                        max={100}
                        className="eq-input mono"
                        style={{ width: 58, height: 24, padding: '2px 6px', fontSize: 11.5 }}
                        value={calibratePct}
                        onChange={(e) => setCalibratePct(Math.max(0, Math.min(100, Number(e.target.value) || 0)))}
                      />
                      <button
                        type="button"
                        className="eq-btn primary sm"
                        style={{ height: 24, fontSize: 11, padding: '0 8px' }}
                        disabled={busy === 'report_q'}
                        onClick={async () => {
                          setBusy('report_q');
                          try {
                            await api.adaptiveReportQuota({
                              provider: wp.provider,
                              weekly_used_pct: calibratePct,
                              reset_weekday: wp.reset_weekday,
                              source: 'user_calibrated',
                            });
                            setCalibratingProv(null);
                            invalidateCachedPrefix('adaptive');
                            invalidateCachedPrefix('topology');
                            onToast(t(`Cota real de ${wp.label} calibrada em ${calibratePct}%!`, `${wp.label} quota calibrated to ${calibratePct}%!`));
                            await load(true);
                          } finally {
                            setBusy(null);
                          }
                        }}
                      >
                        <Check size={11} /> {t('Salvar', 'Save')}
                      </button>
                    </div>
                  )}

                  <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', lineHeight: 1.4 }}>
                    {trAdaptive(wp.recommended_action_pt)}
                  </div>
                </div>
              );
            })}
          </div>

          <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', lineHeight: 1.45 }}>
            <strong>{t('Como funciona:', 'How it works:')}</strong>{' '}
            {t(
              'o Codex sincroniza automaticamente da telemetria oficial (`rate_limits`); Claude e Antigravity podem responder via tool MCP',
              'Codex syncs automatically from official telemetry (`rate_limits`); Claude and Antigravity report via MCP tool'
            )}{' '}
            <code className="mono">equinox_report_quota</code>{' '}
            {t(
              'ou calibração rápida em 1 clique — sem nunca inventar 100% em cima de tokens de cache.',
              'or 1-click manual calibration — never inflating 100% usage from cached tokens.'
            )}
          </div>
        </div>
      </section>

      {/* SECTION 1B: Smart Combinatorial Plan Portfolio Optimizer (48 real combos — Max Value for Lowest Spend!) */}
      {dash.portfolio_optimizer && (() => {
        const opt = dash.portfolio_optimizer;
        const frontier = opt.pareto_frontier || [];
        const sliderPick: PlanComboEvaluation | null =
          frontier.filter((c) => c.monthly_cost_usd <= budgetSliderUsd).slice(-1)[0] ??
          frontier[0] ??
          null;

        const applyCombo = (combo: PlanComboEvaluation) =>
          applyWeekly(
            {
              plan_bundle: 'custom',
              claude_tier: combo.claude_tier,
              codex_tier: combo.codex_tier,
              gemini_tier: combo.gemini_tier,
            },
            t(
              `Combo aplicado: ${combo.label_pt} (${money(combo.monthly_cost_usd, 0)}/mês)!`,
              `Bundle applied: ${trAdaptive(combo.label_pt)} (${money(combo.monthly_cost_usd, 0)}/mo)!`
            )
          );

        const topCards = [opt.best_value, opt.leanest_viable, opt.max_per_dollar].filter(
          (c, idx, arr) => arr.findIndex((x) => x.id === c.id) === idx
        );

        return (
          <section className="st-section">
            <div className="st-section-head">
              <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                <Coins size={13} /> {t('Otimizador Inteligente de Planos (48 Combinações · Máximo pelo Menor Custo)', 'Smart Plan Optimizer (48 Combos · Max Value for Lowest Spend)')}
              </span>
              <span className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                {t(`Baseado nos seus ${money(opt.measured_30d_api_usd, 0)}/30d reais + ${opt.local_gpu_offload_potential_pct}% GPU local`, `Based on your ${money(opt.measured_30d_api_usd, 0)}/30d real usage + ${opt.local_gpu_offload_potential_pct}% local GPU`)}
              </span>
            </div>

            <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div
                style={{
                  padding: '9px 12px',
                  borderRadius: 10,
                  background: 'rgba(21,128,61,0.06)',
                  border: '1px solid rgba(21,128,61,0.22)',
                  fontSize: 12.5,
                  color: 'var(--eq-ink)',
                  lineHeight: 1.45,
                }}
              >
                {trAdaptive(opt.summary_pt)}
              </div>

              {/* Demand Distribution Bar (Real 30d share per provider) */}
              <div style={{ display: 'flex', gap: 10, flexWrap: 'wrap', fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                <span style={{ color: 'var(--eq-ink-3)', fontWeight: 600 }}>{t('Sua demanda real (30d):', 'Your real demand (30d):')}</span>
                {opt.provider_demands.map((pd) => (
                  <span key={pd.provider} style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                    <span style={{ width: 7, height: 7, borderRadius: '50%', background: providerColor(pd.provider) }} />
                    <strong>{pd.label}</strong> {pd.share_pct}% ({money(pd.api_usd_30d, 0)})
                  </span>
                ))}
              </div>

              {/* Top Optimal Strategy Cards */}
              <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(245px, 1fr))', gap: 10 }}>
                {topCards.map((combo) => {
                  const isCurrent = combo.id === opt.current_eval.id;
                  const saves = combo.savings_vs_current_monthly_usd;
                  return (
                    <div
                      key={combo.id}
                      style={{
                        border: `1px solid ${combo.badge_pt?.includes('Recomendado') ? 'rgba(21,128,61,0.45)' : 'var(--eq-line)'}`,
                        borderRadius: 12,
                        padding: 13,
                        background: 'var(--eq-card)',
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 8,
                      }}
                    >
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 6 }}>
                        <span className={`eq-pill ${combo.badge_pt?.includes('Recomendado') ? 'green' : 'blue'}`} style={{ fontSize: 10 }}>
                          {trAdaptive(combo.badge_pt || t('Estratégia', 'Strategy'))}
                        </span>
                        <span style={{ fontSize: 15, fontWeight: 700, fontVariantNumeric: 'tabular-nums' }}>
                          {money(combo.monthly_cost_usd, 0)}
                          <span style={{ fontSize: 10.5, fontWeight: 400, color: 'var(--eq-ink-3)' }}>{t('/mês', '/mo')}</span>
                        </span>
                      </div>

                      <div style={{ display: 'flex', flexDirection: 'column', gap: 3, fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                        <div>● <strong>Claude:</strong> {isEn ? combo.claude_name.replace(/Grátis/gi, 'Free') : combo.claude_name}</div>
                        <div>● <strong>Codex:</strong> {isEn ? combo.codex_name.replace(/Grátis/gi, 'Free') : combo.codex_name}</div>
                        <div>● <strong>Google AI:</strong> {isEn ? combo.gemini_name.replace(/Grátis/gi, 'Free') : combo.gemini_name}</div>
                      </div>

                      <div
                        style={{
                          display: 'flex',
                          justifyContent: 'space-between',
                          padding: '6px 8px',
                          borderRadius: 8,
                          background: 'var(--eq-canvas)',
                          fontSize: 11,
                          fontVariantNumeric: 'tabular-nums',
                        }}
                      >
                        <span>{t('Cobertura:', 'Coverage:')} <strong>{combo.coverage_pct}%</strong></span>
                        <span style={{ color: saves > 0 ? 'var(--eq-green)' : 'var(--eq-ink-3)', fontWeight: 600 }}>
                          {saves > 0
                            ? t(`Poupa ${money(saves, 0)}/mês`, `Saves ${money(saves, 0)}/mo`)
                            : isCurrent
                              ? t('Atual', 'Current')
                              : `${combo.effective_roi_multiplier.toFixed(1)}× ROI`}
                        </span>
                      </div>

                      <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', lineHeight: 1.35 }}>
                        {trAdaptive(combo.rationale_pt)}
                      </div>

                      <button
                        className={`eq-btn sm ${isCurrent ? 'soft' : 'primary'}`}
                        style={{ marginTop: 'auto' }}
                        disabled={busy === 'weekly' || isCurrent}
                        onClick={() => applyCombo(combo)}
                      >
                        {isCurrent ? t('Combo ativo', 'Active bundle') : t(`Aplicar (${money(combo.monthly_cost_usd, 0)}/mês)`, `Apply (${money(combo.monthly_cost_usd, 0)}/mo)`)}
                      </button>
                    </div>
                  );
                })}
              </div>

              {/* Interactive Budget Ceiling Slider ("Qual o melhor combo para o MEU bolso?") */}
              {sliderPick && (
                <div
                  style={{
                    borderTop: '1px solid var(--eq-line)',
                    paddingTop: 12,
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 8,
                  }}
                >
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 10, flexWrap: 'wrap' }}>
                    <label htmlFor="eq-budget-slider" style={{ fontSize: 12, fontWeight: 600 }}>
                      {t('Simulador por teto de orçamento:', 'Budget ceiling simulator:')} <span className="mono">{money(budgetSliderUsd, 0)}{t('/mês', '/mo')}</span>
                    </label>
                    <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                      {t('Arraste de US$ 20 a US$ 600 para achar o combo ótimo de Pareto', 'Drag from $20 to $600 to find the Pareto-optimal bundle')}
                    </span>
                  </div>
                  <input
                    id="eq-budget-slider"
                    type="range"
                    min={20}
                    max={600}
                    step={20}
                    value={budgetSliderUsd}
                    onChange={(e) => setBudgetSliderUsd(Number(e.target.value))}
                    style={{ width: '100%' }}
                  />
                  <div
                    style={{
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      gap: 12,
                      flexWrap: 'wrap',
                      padding: '9px 12px',
                      borderRadius: 10,
                      background: 'var(--eq-canvas)',
                      border: '1px solid var(--eq-line)',
                    }}
                  >
                    <div style={{ fontSize: 12 }}>
                      <div style={{ fontWeight: 600 }}>
                        {t(`Melhor combo até ${money(budgetSliderUsd, 0)}:`, `Best bundle up to ${money(budgetSliderUsd, 0)}:`)} {trAdaptive(sliderPick.label_pt)}
                      </div>
                      <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                        {t('Custo real:', 'Actual cost:')} <strong>{money(sliderPick.monthly_cost_usd, 0)}{t('/mês', '/mo')}</strong> · {t('Cobertura estimada:', 'Estimated coverage:')}{' '}
                        <strong>{sliderPick.coverage_pct}%</strong> · {sliderPick.effective_roi_multiplier.toFixed(1)}× ROI
                        {sliderPick.savings_vs_current_monthly_usd > 0
                          ? t(` · Economia de ${money(sliderPick.savings_vs_current_annual_usd, 0)}/ano`, ` · Saves ${money(sliderPick.savings_vs_current_annual_usd, 0)}/yr`)
                          : ''}
                      </div>
                    </div>
                    <button
                      className="eq-btn soft sm"
                      disabled={busy === 'weekly'}
                      onClick={() => applyCombo(sliderPick)}
                    >
                      {t('Aplicar combo', 'Apply bundle')}
                    </button>
                  </div>
                </div>
              )}
            </div>
          </section>
        );
      })()}

      {/* SECTION 2: Resource Budget Envelope (Hard limits Equinox respects for the user's machine) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <ShieldCheck size={13} /> {t('Limites do computador (Teto local)', 'Computer limits (Local cap)')}
          </span>
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
            {(['gentle', 'balanced', 'turbo'] as const).map((p) => (
              <button
                key={p}
                className={`eq-btn sm ${dash.budget.preset === p ? 'primary' : 'soft'}`}
                disabled={busy === 'budget'}
                onClick={() =>
                  applyBudget(
                    { preset: p },
                    t(
                      `Perfil "${p === 'gentle' ? 'Suave' : p === 'turbo' ? 'Turbo' : 'Equilibrado'}" aplicado.`,
                      `"${p === 'gentle' ? 'Gentle' : p === 'turbo' ? 'Turbo' : 'Balanced'}" limit preset applied.`
                    )
                  )
                }
              >
                {p === 'gentle' ? t('Suave', 'Gentle') : p === 'turbo' ? 'Turbo' : t('Equilibrado', 'Balanced')}
              </button>
            ))}
            <button
              className="eq-btn ghost sm"
              onClick={() => setSlidersOpen((v) => !v)}
            >
              <SlidersHorizontal size={12} /> {slidersOpen ? t('Ocultar', 'Hide') : t('Ajustar', 'Tune')}
            </button>
          </div>
        </div>

        <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
            <div style={{ fontSize: 12.5, color: env.within_budget ? 'var(--eq-ink-2)' : '#b45309', fontWeight: 500 }}>
              {trAdaptive(env.summary_pt)}
            </div>
            <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12, cursor: 'pointer', fontWeight: 500 }}>
              <input
                type="checkbox"
                checked={dash.budget.adaptive_enabled}
                disabled={busy === 'budget'}
                onChange={(e) =>
                  applyBudget(
                    { adaptive_enabled: e.target.checked },
                    e.target.checked
                      ? t('Otimização automática ativada!', 'Auto-optimization enabled!')
                      : t('Otimização automática pausada (modo conservador).', 'Auto-optimization paused (conservative mode).')
                  )
                }
              />
              {t('Otimização automática ativa', 'Auto-optimization enabled')}
            </label>
          </div>

          {/* 4 Live Resource Gauges */}
          <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(160px, 1fr))', gap: 10 }}>
            {[
              {
                label: t('RAM Livre', 'Free RAM'),
                val: `${env.ram_free_gb.toFixed(1)} GB`,
                cap: `${t('piso', 'floor')} ≥ ${dash.budget.min_free_ram_gb.toFixed(1)} GB`,
                pct: Math.min(100, env.ram_used_pct),
                ok: env.ram_free_gb >= dash.budget.min_free_ram_gb,
              },
              {
                label: 'GPU VRAM',
                val: env.vram_used_pct != null ? `${env.vram_used_pct}%` : '—',
                cap: `${t('teto', 'cap')} ≤ ${dash.budget.max_vram_pct}%`,
                pct: env.vram_used_pct ?? 0,
                ok: (env.vram_used_pct ?? 0) <= dash.budget.max_vram_pct,
              },
              {
                label: t('CPU Sistema', 'System CPU'),
                val: `${env.cpu_load_pct}%`,
                cap: `${t('teto', 'cap')} ≤ ${dash.budget.max_cpu_pct}%`,
                pct: env.cpu_load_pct,
                ok: env.cpu_load_pct <= dash.budget.max_cpu_pct,
              },
              {
                label: env.local_queue_busy
                  ? t('GPU Local (ativa)', 'Local GPU (working)')
                  : t('GPU Externa', 'External GPU'),
                val: env.gpu_util_pct != null ? `${env.gpu_util_pct}%` : '—',
                cap: env.local_queue_busy
                  ? t('em uso pelo Equinox', 'used by Equinox')
                  : `${t('teto', 'cap')} ≤ ${dash.budget.max_gpu_util_pct}%`,
                pct: env.gpu_util_pct ?? 0,
                ok: env.local_queue_busy || (env.gpu_util_pct ?? 0) <= dash.budget.max_gpu_util_pct,
              },
            ].map((g) => (
              <div
                key={g.label}
                style={{
                  padding: '9px 11px',
                  borderRadius: 10,
                  background: 'var(--eq-canvas)',
                  border: `1px solid ${g.ok ? 'var(--eq-line)' : 'rgba(217,119,6,0.55)'}`,
                }}
              >
                <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11.5, marginBottom: 4 }}>
                  <span style={{ color: 'var(--eq-ink-2)', fontWeight: 600 }}>{g.label}</span>
                  <span className="mono" style={{ fontWeight: 600, color: g.ok ? 'var(--eq-ink)' : '#b45309' }}>
                    {g.val}
                  </span>
                </div>
                <div style={{ height: 5, borderRadius: 99, background: 'var(--eq-line)', overflow: 'hidden' }}>
                  <div
                    style={{
                      width: `${Math.min(100, g.pct)}%`,
                      height: '100%',
                      background: g.ok ? 'var(--eq-green)' : '#d97706',
                    }}
                  />
                </div>
                <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)', marginTop: 4 }}>{g.cap}</div>
              </div>
            ))}
          </div>

          {slidersOpen && (
            <div
              style={{
                borderTop: '1px solid var(--eq-line)',
                paddingTop: 12,
                display: 'grid',
                gridTemplateColumns: 'repeat(auto-fit, minmax(175px, 1fr))',
                gap: 12,
                alignItems: 'end',
              }}
            >
              <div>
                <label htmlFor="eq-ram-slider" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  {t('Piso RAM livre:', 'Free RAM floor:')} <strong>{ramGb.toFixed(1)} GB</strong>
                </label>
                <input
                  id="eq-ram-slider"
                  type="range"
                  min={2}
                  max={16}
                  step={0.5}
                  value={ramGb}
                  onChange={(e) => { slidersEditSeqRef.current += 1; slidersDirtyRef.current = true; setRamGb(Number(e.target.value)); }}
                  style={{ width: '100%' }}
                />
              </div>
              <div>
                <label htmlFor="eq-vram-slider" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  {t('Teto VRAM:', 'VRAM cap:')} <strong>{vramPct}%</strong>
                </label>
                <input
                  id="eq-vram-slider"
                  type="range"
                  min={45}
                  max={95}
                  step={5}
                  value={vramPct}
                  onChange={(e) => { slidersEditSeqRef.current += 1; slidersDirtyRef.current = true; setVramPct(Number(e.target.value)); }}
                  style={{ width: '100%' }}
                />
              </div>
              <div>
                <label htmlFor="eq-cpu-slider" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  {t('Teto CPU:', 'CPU cap:')} <strong>{cpuPct}%</strong>
                </label>
                <input
                  id="eq-cpu-slider"
                  type="range"
                  min={40}
                  max={95}
                  step={5}
                  value={cpuPct}
                  onChange={(e) => { slidersEditSeqRef.current += 1; slidersDirtyRef.current = true; setCpuPct(Number(e.target.value)); }}
                  style={{ width: '100%' }}
                />
              </div>
              <div>
                <label htmlFor="eq-gpu-slider" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  {t('Teto GPU externa:', 'External GPU cap:')} <strong>{gpuPct}%</strong>
                </label>
                <input
                  id="eq-gpu-slider"
                  type="range"
                  min={35}
                  max={95}
                  step={5}
                  value={gpuPct}
                  onChange={(e) => { slidersEditSeqRef.current += 1; slidersDirtyRef.current = true; setGpuPct(Number(e.target.value)); }}
                  style={{ width: '100%' }}
                />
              </div>
              <div>
                <label htmlFor="eq-lvl-slider" style={{ display: 'block', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  {t('Degrau máx.:', 'Max level:')} <strong>L{maxLvl}</strong>
                </label>
                <input
                  id="eq-lvl-slider"
                  type="range"
                  min={0}
                  max={4}
                  step={1}
                  value={maxLvl}
                  onChange={(e) => { slidersEditSeqRef.current += 1; slidersDirtyRef.current = true; setMaxLvl(Number(e.target.value)); }}
                  style={{ width: '100%' }}
                />
              </div>
              <div>
                <button
                  className="eq-btn primary sm"
                  style={{ width: '100%' }}
                  disabled={busy === 'budget'}
                  onClick={() =>
                    applyBudget(
                      {
                        min_free_ram_gb: ramGb,
                        max_vram_pct: vramPct,
                        max_cpu_pct: cpuPct,
                        max_gpu_util_pct: gpuPct,
                        max_level_cap: maxLvl,
                      },
                      t('Limites do computador salvos!', 'Computer limits saved!')
                    )
                  }
                >
                  {t('Salvar limites', 'Save limits')}
                </button>
              </div>
            </div>
          )}
        </div>
      </section>

      {/* SECTION 3: Per-Provider Autonomy Ladder (Claude / Codex / Antigravity x Local Model) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
            <Gauge size={13} /> {t('Autonomia por Provedor ×', 'Autonomy by Provider ×')}{' '}
            <span className="mono" title={dash.active_local_model}>{friendlyModelLabel(dash.active_local_model)}</span>
          </span>
          {historicalCount > 0 && (
            <button
              className="eq-btn ghost sm"
              onClick={() => setShowHistoricalModels((v) => !v)}
            >
              {showHistoricalModels
                ? t('Só modelo ativo', 'Active model only')
                : `+${tn(historicalCount, ['modelo anterior', 'modelos anteriores'], ['previous model', 'previous models'])}`}
            </button>
          )}
        </div>

        <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(260px, 1fr))', gap: 12 }}>
          {visibleProfiles.map((prof) => {
            const color = providerColor(prof.provider);
            const isBusy = busy === `prof_${prof.provider}`;
            return (
              <div
                key={`${prof.provider}:${prof.local_model}`}
                className="st-panel-pad"
                style={{
                  display: 'flex',
                  flexDirection: 'column',
                  gap: 10,
                  opacity: prof.is_active_model ? 1 : 0.85,
                }}
              >
                <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 6 }}>
                  <div>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 13.5, fontWeight: 600 }}>
                      <span style={{ width: 8, height: 8, borderRadius: '50%', background: color }} />
                      {prof.provider_label}
                    </div>
                    <div className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)' }} title={prof.local_model}>
                      {friendlyModelLabel(prof.local_model)}
                    </div>
                  </div>
                  <span
                    className={`eq-pill ${
                      prof.probe_level != null
                        ? 'blue'
                        : prof.sweet_spot_level != null
                          ? 'green'
                          : 'gray'
                    }`}
                    style={{ fontSize: 10.5 }}
                  >
                    {trAdaptive(prof.status_badge)}
                  </span>
                </div>

                {/* Interactive L0..L4 Autonomy Ladder */}
                <div style={{ display: 'grid', gridTemplateColumns: 'repeat(5, 1fr)', gap: 4 }}>
                  {dash.levels.map((lv) => {
                    const isActive = prof.effective_level === lv.level;
                    const isProbe = prof.probe_level === lv.level;
                    const isSweet = prof.sweet_spot_level === lv.level;
                    const locked = lv.level > dash.budget.max_level_cap;
                    return (
                      <button
                        key={lv.level}
                        type="button"
                        disabled={isBusy}
                        title={t(
                          `${lv.code} (${lv.name_pt}): até ${tn(lv.max_files, ['arquivo', 'arquivos'], ['file', 'files'])}, <=${lv.max_file_lines} linhas — clique para travar`,
                          `${lv.code} (${trAdaptive(lv.name_pt)}): up to ${tn(lv.max_files, ['arquivo', 'arquivos'], ['file', 'files'])}, <=${lv.max_file_lines} lines — click to pin`
                        )}
                        onClick={() => applyProfileAction(prof, 'set_level', lv.level)}
                        style={{
                          padding: '5px 0',
                          borderRadius: 7,
                          fontSize: 11,
                          fontWeight: isActive ? 700 : 500,
                          cursor: 'pointer',
                          border: isProbe
                            ? '1.5px dashed #0066ff'
                            : isActive
                              ? '1.5px solid var(--eq-ink-1)'
                              : '1px solid var(--eq-line)',
                          background: isActive
                            ? 'var(--eq-ink-1)'
                            : isProbe
                              ? 'rgba(0,102,255,0.08)'
                              : locked
                                ? 'var(--eq-canvas)'
                                : 'var(--eq-card)',
                          color: isActive ? 'var(--eq-card)' : isProbe ? '#0066ff' : 'var(--eq-ink-2)',
                          opacity: locked && !isActive ? 0.45 : 1,
                        }}
                      >
                        L{lv.level}
                        {isSweet ? '★' : ''}
                      </button>
                    );
                  })}
                </div>

                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                  <strong>{prof.level_spec.code} · {trAdaptive(prof.level_spec.name_pt)}</strong>:{' '}
                  {t(
                    `até ${tn(prof.level_spec.max_files, ['arquivo', 'arquivos'], ['file', 'files'])}, ≤${prof.level_spec.max_file_lines} linhas (${prof.level_spec.examples_pt}).`,
                    `up to ${tn(prof.level_spec.max_files, ['arquivo', 'arquivos'], ['file', 'files'])}, ≤${prof.level_spec.max_file_lines} lines.`
                  )}
                </div>

                <div
                  style={{
                    display: 'grid',
                    gridTemplateColumns: 'repeat(3, 1fr)',
                    gap: 6,
                    padding: '7px 8px',
                    borderRadius: 8,
                    background: 'var(--eq-canvas)',
                    fontSize: 11,
                    fontVariantNumeric: 'tabular-nums',
                  }}
                >
                  <div>
                    <div style={{ color: 'var(--eq-ink-3)' }}>{t('1ª Passagem', 'First-pass')}</div>
                    <div style={{ fontWeight: 600 }}>{prof.first_pass_rate_pct}% ({prof.total_runs})</div>
                  </div>
                  <div>
                    <div style={{ color: 'var(--eq-ink-3)' }}>{t('Retrabalho', 'Rework')}</div>
                    <div style={{ fontWeight: 600, color: prof.rework_rate_pct > 15 ? '#dc2626' : 'var(--eq-ink)' }}>
                      {prof.rework_rate_pct}%
                    </div>
                  </div>
                  <div>
                    <div style={{ color: 'var(--eq-ink-3)' }}>ROI / task</div>
                    <div style={{ fontWeight: 600, color: prof.avg_net_roi_usd >= 0 ? 'var(--eq-green)' : '#dc2626' }}>
                      {prof.avg_net_roi_usd >= 0 ? '+' : ''}
                      {money(prof.avg_net_roi_usd, 3)}
                    </div>
                  </div>
                </div>

                <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', lineHeight: 1.35 }}>
                  {trAdaptive(prof.last_transition_reason)}
                </div>

                {prof.is_active_model && (
                  <div style={{ display: 'flex', gap: 6, marginTop: 'auto', paddingTop: 2 }}>
                    <button
                      className="eq-btn soft sm"
                      style={{ flex: 1 }}
                      disabled={isBusy || prof.current_level >= dash.budget.max_level_cap}
                      onClick={() => applyProfileAction(prof, 'probe_next')}
                    >
                      <TrendingUp size={11} /> {t('Sondar', 'Probe')} L{Math.min(dash.budget.max_level_cap, prof.current_level + 1)}
                    </button>
                    {(prof.manual_override_level != null || prof.cooldown_until != null) && (
                      <button
                        className="eq-btn ghost sm"
                        disabled={isBusy}
                        onClick={() => applyProfileAction(prof, 'reset_auto')}
                      >
                        <RotateCcw size={11} /> Auto
                      </button>
                    )}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      </section>

      {/* SECTION 4: Real-World Economic Frontier Curve (Applied Trajectory Benchmark) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <Activity size={13} /> {t('Curva Real: Complexidade × ROI Líquido (Benchmark Aplicado)', 'Real Curve: Complexity × Net ROI (Applied Benchmark)')}
          </span>
          <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
            <div className="eq-seg">
              {[
                { id: 'all', label: t('Todos modelos', 'All models') },
                { id: 'active', label: t('Modelo ativo', 'Active model') },
              ].map((m) => (
                <button
                  key={m.id}
                  className={`eq-seg-btn ${curveModelScope === m.id ? 'active' : ''}`}
                  onClick={() => setCurveModelScope(m.id as 'all' | 'active')}
                >
                  {m.label}
                </button>
              ))}
            </div>
            <div className="eq-seg">
              {[
                { id: 'all', label: t('Todos', 'All') },
                { id: 'claude', label: 'Claude' },
                { id: 'codex', label: 'Codex' },
                { id: 'gemini', label: 'Antigravity' },
              ].map((f) => (
                <button
                  key={f.id}
                  className={`eq-seg-btn ${curveFilter === f.id ? 'active' : ''}`}
                  onClick={() => setCurveFilter(f.id)}
                >
                  {f.label}
                </button>
              ))}
            </div>
          </div>
        </div>

        <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          {chartLevels.length === 0 ? (
            <div className="eq-empty" style={{ padding: 20 }}>
              {t(
                'Ainda sem tarefas registradas para este filtro — assim que os provedores delegarem para a GPU local, a curva Complexidade × ROI aparece automaticamente.',
                'No tasks recorded for this filter yet — once providers offload to the local GPU, the Complexity × ROI curve appears automatically.'
              )}
            </div>
          ) : (
            <>
              {/* Apple-grade Real Curve: 1-sentence takeaway + signed zero-baseline SVG with Y-axis + hover tooltip */}
              {(() => {
                const curveTakeaway = summarizeRealCurve(chartLevels, cur, fx, locale);
                // Single unified threshold so negative bars, negative Y-axis, and negative legend NEVER diverge!
                const NEG_EPS = 0.0001;
                const maxPos = Math.max(
                  0.02,
                  ...chartLevels.map((c) => Math.max(c.avgGross, c.avgReview, Math.max(0, c.avgNet)))
                );
                const minNeg = Math.min(0, ...chartLevels.map((c) => (c.verifiedRuns > 0 ? c.avgNet : 0)));
                const hasNeg = minNeg < -NEG_EPS;
                const negSpan = hasNeg ? Math.max(Math.abs(minNeg), maxPos * 0.18) : 0;
                const totalSpan = maxPos + negSpan;

                const w = 680;
                const h = hasNeg ? 228 : 204;
                const padL = 62;
                const padR = 16;
                const padT = 26;
                const padB = 42;
                const plotH = h - padT - padB;
                const zeroY = padT + (maxPos / totalSpan) * plotH;
                const colW = (w - padL - padR) / Math.max(1, chartLevels.length);
                const hoveredLevel = hoverCurveIdx !== null ? chartLevels[hoverCurveIdx] : null;
                const hoverPctX =
                  hoverCurveIdx !== null ? ((padL + hoverCurveIdx * colW + colW * 0.5) / w) * 100 : 50;

                const fmtSigned = (v: number) =>
                  `${v > 0.0004 ? '+' : ''}${fmtMoney(v, cur, fx, { decimals: Math.abs(v) < 1 ? 3 : 2 })}`;

                return (
                  <div className="eq-chart-wrap" style={{ width: '100%' }}>
                    <p className="eq-chart-takeaway">{curveTakeaway}</p>

                    {/* Tooltip sits OUTSIDE overflowX:auto scroll box and inside top plot area so it NEVER clips! */}
                    <div style={{ position: 'relative', width: '100%' }}>
                      {hoveredLevel && (
                        <div
                          className="eq-chart-tooltip inside-top"
                          style={{ left: `${Math.min(76, Math.max(24, hoverPctX))}%` }}
                        >
                          <div style={{ fontWeight: 600, marginBottom: 2 }}>
                            L{hoveredLevel.level} · {humanComplexityLabel(hoveredLevel.level, locale)}
                            {hoveredLevel.optimal ? ` ★ ${t('Ponto ótimo', 'Sweet spot')}` : ''}
                          </div>
                          <div>
                            {t('ROI Líquido:', 'Net ROI:')}{' '}
                            <b style={{ color: hoveredLevel.avgNet >= 0 ? '#6ee7b7' : '#fca5a5' }}>
                              {fmtSigned(hoveredLevel.avgNet)}
                            </b>
                            /{t('tarefa', 'task')}
                          </div>
                          <div style={{ opacity: 0.82, fontSize: 11.5 }}>
                            {t('Bruto', 'Gross')} {money(hoveredLevel.avgGross, 3)} · {t('Revisão', 'Review')} −{money(hoveredLevel.avgReview, 3)}
                          </div>
                          <div style={{ opacity: 0.72, fontSize: 11 }}>
                            {hoveredLevel.verifiedRuns > 0
                              ? `${hoveredLevel.verifiedRuns} ${t('verificados', 'verified')} · ${hoveredLevel.okPct}% ${t('1ª passagem', '1st-pass')}`
                              : t('Aguardando execuções verificadas', 'Waiting for verified runs')}
                            {hoveredLevel.runs > hoveredLevel.verifiedRuns
                              ? ` (${hoveredLevel.runs - hoveredLevel.verifiedRuns} ${t('s/ verify', 'unverified')})`
                              : ''}
                          </div>
                        </div>
                      )}

                      <div style={{ width: '100%', overflowX: 'auto' }}>
                        <svg
                          viewBox={`0 0 ${w} ${h}`}
                          style={{ width: '100%', height: 'auto', display: 'block' }}
                          role="img"
                          aria-label={t('Curva Real: Complexidade por ROI Líquido por tarefa', 'Real Curve: Complexity vs Net ROI per task')}
                        >
                          <text x={padL - 8} y={13} textAnchor="end" fontSize="9.5" fontWeight="600" fill="var(--eq-ink-3)">
                            {t('Valor / tarefa', 'Value / task')}
                          </text>

                          {/* Positive Y-axis ticks (Top, Mid, Zero) */}
                          {[1, 0.5, 0].map((frac) => {
                            const y = padT + (1 - frac) * (zeroY - padT);
                            const val = maxPos * frac;
                            return (
                              <g key={`pos-${frac}`}>
                                <line
                                  x1={padL}
                                  y1={y}
                                  x2={w - padR}
                                  y2={y}
                                  stroke={frac === 0 ? 'var(--eq-line-strong)' : 'var(--eq-line)'}
                                  strokeWidth="1"
                                  strokeDasharray={frac === 0 ? undefined : '4 4'}
                                />
                                <text x={padL - 8} y={y + 3.5} textAnchor="end" fontSize="9.5" fill="var(--eq-ink-3)">
                                  {frac === 0 ? fmtMoney(0, cur, fx, { decimals: 0 }) : fmtSigned(val)}
                                </text>
                              </g>
                            );
                          })}

                          {/* Negative Y-axis floor when any level saturates below $0 */}
                          {hasNeg && (
                            <g>
                              <line
                                x1={padL}
                                y1={padT + plotH}
                                x2={w - padR}
                                y2={padT + plotH}
                                stroke="var(--eq-line)"
                                strokeWidth="1"
                                strokeDasharray="3 3"
                              />
                              <text x={padL - 8} y={padT + plotH + 3.5} textAnchor="end" fontSize="9.5" fill="var(--eq-chart-red)">
                                {fmtSigned(-negSpan)}
                              </text>
                            </g>
                          )}

                          {chartLevels.map((c, idx) => {
                            const cx = padL + idx * colW + colW * 0.5;
                            const posH = zeroY - padT;
                            const negH = padT + plotH - zeroY;
                            const hGross = c.avgGross > NEG_EPS ? Math.max(3, (c.avgGross / maxPos) * posH) : 0;
                            const hRev = c.avgReview > NEG_EPS ? Math.max(3, (c.avgReview / maxPos) * posH) : 0;
                            const isNetNeg = c.verifiedRuns > 0 && c.avgNet < -NEG_EPS;
                            const isNetPos = c.verifiedRuns > 0 && c.avgNet > NEG_EPS;
                            const hNet = isNetPos
                              ? Math.max(3, (c.avgNet / maxPos) * posH)
                              : isNetNeg
                                ? Math.max(4, (Math.abs(c.avgNet) / Math.max(0.001, negSpan)) * negH)
                                : 0;
                            const netY = isNetNeg ? zeroY : zeroY - hNet;
                            const isHov = hoverCurveIdx === idx;

                            return (
                              <g
                                key={c.level}
                                style={{ cursor: 'pointer' }}
                                onMouseEnter={() => setHoverCurveIdx(idx)}
                                onMouseLeave={() => setHoverCurveIdx(null)}
                              >
                                <rect
                                  x={padL + idx * colW + 4}
                                  y={padT}
                                  width={Math.max(12, colW - 8)}
                                  height={plotH}
                                  rx={6}
                                  fill={isHov ? 'var(--eq-subtle)' : 'transparent'}
                                />
                                {/* Gross Saved */}
                                {hGross > 0 && (
                                  <rect
                                    x={cx - 34}
                                    y={zeroY - hGross}
                                    width={20}
                                    height={hGross}
                                    rx={4}
                                    fill="var(--eq-chart-gross)"
                                  />
                                )}
                                {/* Review + Rework Cost */}
                                {hRev > 0 && (
                                  <rect
                                    x={cx - 10}
                                    y={zeroY - hRev}
                                    width={20}
                                    height={hRev}
                                    rx={4}
                                    fill="var(--eq-chart-review)"
                                  />
                                )}
                                {/* Net ROI (above zero if positive, below zero if negative!) */}
                                {hNet > 0 && (
                                  <rect
                                    x={cx + 14}
                                    y={netY}
                                    width={20}
                                    height={hNet}
                                    rx={4}
                                    fill={isNetNeg ? 'var(--eq-chart-red)' : 'var(--eq-chart-green)'}
                                  />
                                )}
                                <text
                                  x={cx}
                                  y={padT + plotH + 15}
                                  textAnchor="middle"
                                  fontSize="11"
                                  fontWeight="600"
                                  fill="var(--eq-ink-1)"
                                >
                                  L{c.level} · {humanComplexityLabel(c.level, locale)}
                                  {c.optimal ? ' ★' : ''}
                                </text>
                                <text
                                  x={cx}
                                  y={padT + plotH + 29}
                                  textAnchor="middle"
                                  fontSize="9.5"
                                  fill="var(--eq-ink-3)"
                                >
                                  {c.verifiedRuns > 0
                                    ? `${tn(c.verifiedRuns, ['job', 'jobs'], ['job', 'jobs'])} · ${c.okPct}% ok`
                                    : `${tn(c.runs, ['job', 'jobs'], ['job', 'jobs'])} · ${t('s/ verify', 'unverified')}`}
                                </text>
                              </g>
                            );
                          })}
                        </svg>
                      </div>
                    </div>
                    <div className="eq-legend-row" style={{ justifyContent: 'center' }}>
                      <span className="eq-legend-item">
                        <span className="eq-legend-swatch" style={{ background: 'var(--eq-chart-gross)' }} /> {t('Economia bruta / tarefa', 'Gross savings / task')}
                      </span>
                      <span className="eq-legend-item">
                        <span className="eq-legend-swatch" style={{ background: 'var(--eq-chart-review)' }} /> {t('Revisão + retrabalho', 'Review + rework')}
                      </span>
                      <span className="eq-legend-item">
                        <span className="eq-legend-swatch" style={{ background: 'var(--eq-chart-green)' }} /> {t('ROI líquido positivo', 'Positive net ROI')}
                      </span>
                      {hasNeg && (
                        <span className="eq-legend-item">
                          <span className="eq-legend-swatch" style={{ background: 'var(--eq-chart-red)' }} /> {t('ROI líquido negativo (abaixo de zero)', 'Negative net ROI (below zero)')}
                        </span>
                      )}
                      <span className="eq-legend-item">
                        <b style={{ color: 'var(--eq-ink-1)' }}>★</b> {t('Ponto ótimo comprovado', 'Proven sweet spot')}
                      </span>
                    </div>
                  </div>
                );
              })()}

              {/* Breakdown Table per (Provider × Model × Level) */}
              <div style={{ overflowX: 'auto', WebkitOverflowScrolling: 'touch', width: '100%', maxWidth: '100%', minWidth: 0 }}>
                <table style={{ width: '100%', minWidth: 560, borderCollapse: 'collapse', fontSize: 12 }}>
                  <thead>
                    <tr style={{ borderBottom: '1px solid var(--eq-line)', color: 'var(--eq-ink-3)', textAlign: 'left' }}>
                      <th style={{ padding: '6px 8px' }}>{t('Provedor × Modelo', 'Provider × Model')}</th>
                      <th style={{ padding: '6px 8px' }}>{t('Nível', 'Level')}</th>
                      <th style={{ padding: '6px 8px' }}>Jobs</th>
                      <th style={{ padding: '6px 8px' }}>{t('1ª Pass.', '1st Pass')}</th>
                      <th style={{ padding: '6px 8px' }}>{t('Bruto', 'Gross')}</th>
                      <th style={{ padding: '6px 8px' }}>{t('Revisão', 'Review')}</th>
                      <th style={{ padding: '6px 8px' }}>{t('ROI Líquido', 'Net ROI')}</th>
                      <th style={{ padding: '6px 8px' }}>{t('Veredito', 'Verdict')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {(showAllCurveRows ? filteredCurve : filteredCurve.slice(0, 16)).map((pt) => {
                      const isActiveMdl =
                        (pt.local_model || '').toLowerCase() === (dash.active_local_model || '').toLowerCase();
                      const unv = pt.unverified_runs ?? 0;
                      const ver = pt.verified_runs ?? pt.runs;
                      return (
                        <tr
                          key={`${pt.provider}:${pt.local_model}:${pt.level}`}
                          style={{
                            borderBottom: '1px solid var(--eq-line)',
                            fontVariantNumeric: 'tabular-nums',
                            background: isActiveMdl ? 'rgba(0,102,255,0.035)' : undefined,
                          }}
                        >
                          <td style={{ padding: '7px 8px', fontWeight: 500 }}>
                            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              <span style={{ width: 7, height: 7, borderRadius: '50%', background: providerColor(pt.provider) }} />
                              <span>{pt.provider} ·</span>
                              <span className="mono" style={{ fontSize: 11 }} title={pt.local_model}>
                                {pt.model_label || friendlyModelLabel(pt.local_model)}
                              </span>
                              {isActiveMdl && (
                                <span className="eq-pill blue" style={{ fontSize: 9.5, padding: '1px 5px' }}>
                                  {t('Ativo', 'Active')}
                                </span>
                              )}
                            </span>
                          </td>
                          <td style={{ padding: '7px 8px', fontWeight: 600 }}>{pt.level_code}</td>
                          <td style={{ padding: '7px 8px' }}>
                            {pt.runs}
                            {unv > 0 && (
                              <span style={{ color: 'var(--eq-ink-3)', fontSize: 10.5, marginLeft: 4 }}>
                                ({unv} {t('s/ verify', 'unverified')})
                              </span>
                            )}
                          </td>
                          <td style={{ padding: '7px 8px' }}>{ver === 0 ? '—' : `${pt.first_pass_pct}%`}</td>
                          <td style={{ padding: '7px 8px' }}>{ver === 0 ? '—' : money(pt.avg_gross_usd, 3)}</td>
                          <td style={{ padding: '7px 8px', color: '#b45309' }}>
                            {ver === 0 ? '—' : `-${money(pt.avg_review_usd, 3)}`}
                          </td>
                          <td
                            style={{
                              padding: '7px 8px',
                              fontWeight: 600,
                              color:
                                ver === 0
                                  ? 'var(--eq-ink-3)'
                                  : pt.avg_net_roi_usd >= 0
                                    ? 'var(--eq-green)'
                                    : '#dc2626',
                            }}
                          >
                            {ver === 0
                              ? '—'
                              : `${pt.avg_net_roi_usd >= 0 ? '+' : ''}${money(pt.avg_net_roi_usd, 3)}`}
                          </td>
                          <td style={{ padding: '7px 8px' }}>
                            <span className={`eq-pill ${verdictPillTone(pt.verdict)}`} style={{ fontSize: 10.5 }}>
                              {verdictLabel(pt.verdict, isEn)}
                            </span>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
                {filteredCurve.length > 16 && (
                  <div style={{ display: 'flex', justifyContent: 'center', paddingTop: 10 }}>
                    <button
                      type="button"
                      className="eq-btn sm"
                      onClick={() => setShowAllCurveRows((v) => !v)}
                    >
                      {showAllCurveRows
                        ? t('Mostrar menos', 'Show less')
                        : t(
                            `Mostrar todas as ${filteredCurve.length} linhas (ocultas: ${filteredCurve.length - 16})`,
                            `Show all ${filteredCurve.length} rows (${filteredCurve.length - 16} hidden)`
                          )}
                    </button>
                  </div>
                )}
              </div>
            </>
          )}
        </div>
      </section>

      {/* SECTION 5: Insights + Recent Real Trajectory Log */}
      {dash.insights_pt.length > 0 && (
        <section className="st-section">
          <div className="st-section-head">
            <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              <Sparkles size={13} /> {t('Insights da Trajetória Real', 'Trajectory Insights')}
            </span>
          </div>
          <div className="st-panel">
            {dash.insights_pt.map((ins, i) => (
              <div key={i} className="st-row" style={{ gap: 10 }}>
                <div className="st-row-icon" style={{ background: 'var(--eq-canvas)', border: '1px solid var(--eq-line)' }}>
                  <Cpu size={13} />
                </div>
                <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', lineHeight: 1.45 }}>{trAdaptive(ins)}</div>
              </div>
            ))}
          </div>
        </section>
      )}

      {dash.trajectory.length > 0 && (
        <section className="st-section">
          <div className="st-section-head">
            <span className="st-section-label">{t(`Últimas execuções medidas (${dash.trajectory.length})`, `Recent measured runs (${dash.trajectory.length})`)}</span>
          </div>
          <div className="st-panel">
            {dash.trajectory.slice(0, 12).map((row) => (
              <div key={row.id} className="st-row" style={{ gap: 10 }}>
                <div style={{ minWidth: 0, flex: 1 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', fontSize: 12.5, fontWeight: 600 }}>
                    <span style={{ width: 7, height: 7, borderRadius: '50%', background: providerColor(row.provider) }} />
                    <span>{row.provider}</span>
                    <span className="eq-pill gray" style={{ fontSize: 10 }}>L{row.level}</span>
                    <span className="mono" style={{ fontSize: 11, fontWeight: 400, color: 'var(--eq-ink-3)' }} title={row.local_model}>
                      {friendlyModelLabel(row.local_model)}
                    </span>
                    {row.rework_detected && (
                      <span className="eq-pill red" style={{ fontSize: 10, display: 'inline-flex', alignItems: 'center', gap: 3 }}>
                        <AlertTriangle size={10} /> {t('Retrabalho', 'Rework')}
                      </span>
                    )}
                  </div>
                  <div className="st-row-sub">
                    {row.task_category} · {tn(row.files_count, ['arq', 'arqs'], ['file', 'files'])} · {(row.duration_ms / 1000).toFixed(1)}s · PC {row.system_load_level} (RAM {row.ram_used_pct}% · CPU {row.cpu_load_pct}%) · {fmtTime(row.created_at)}
                  </div>
                  {row.rework_reason && (
                    <div style={{ fontSize: 11, color: '#b91c1c', marginTop: 2 }}>{trAdaptive(row.rework_reason)}</div>
                  )}
                </div>
                <div style={{ textAlign: 'right', fontVariantNumeric: 'tabular-nums' }}>
                  <div style={{ fontSize: 13, fontWeight: 600, color: row.net_roi_usd >= 0 ? 'var(--eq-green)' : '#dc2626' }}>
                    {row.net_roi_usd >= 0 ? '+' : ''}
                    {money(row.net_roi_usd, 3)}
                  </div>
                  <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>
                    {t('Bruto', 'Gross')} {money(row.gross_saved_usd, 3)} · Rev -{money(row.spec_review_cost_usd + row.rework_cost_usd, 3)}
                  </div>
                </div>
              </div>
            ))}
          </div>
        </section>
      )}
    </div>
  );
}
