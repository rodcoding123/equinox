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
import { providerColor } from './providerColor';

interface Props {
  refreshTick: number;
  onToast: (msg: string) => void;
}

const WEEKDAYS = [
  { id: 0, label: 'Seg' },
  { id: 1, label: 'Ter' },
  { id: 2, label: 'Qua' },
  { id: 3, label: 'Qui' },
  { id: 4, label: 'Sex' },
  { id: 5, label: 'Sáb' },
  { id: 6, label: 'Dom' },
];

function weeklyPillTone(status: string): string {
  if (status === 'use_or_lose') return 'amber';
  if (status === 'surplus') return 'green';
  if (status === 'critical') return 'red';
  if (status === 'hot') return 'amber';
  return 'gray';
}

function verdictPillTone(verdict: string): string {
  if (verdict === 'otimo') return 'green';
  if (verdict === 'lucrativo') return 'blue';
  if (verdict === 'saturado') return 'red';
  return 'gray';
}

function verdictLabel(verdict: string): string {
  if (verdict === 'otimo') return '★ Ponto ótimo';
  if (verdict === 'lucrativo') return 'Lucrativo';
  if (verdict === 'saturado') return 'Saturado';
  return 'Equilíbrio';
}

export function AdaptivePanel({ refreshTick, onToast }: Props) {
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
      onToast(err instanceof Error ? err.message : 'Erro ao salvar limites de recursos.');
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
      onToast(err instanceof Error ? err.message : 'Erro ao atualizar coordenação semanal.');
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
          ? `Sonda +1 degrau ativada para ${profile.provider_label}.`
          : action === 'reset_auto'
            ? `Modo automático reativado para ${profile.provider_label}.`
            : `${profile.provider_label} ajustado para L${level}.`
      );
      await load(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao ajustar perfil adaptativo.');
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
    if (curveFilter === 'all') return dash.curve;
    return dash.curve.filter((c) => c.provider === curveFilter);
  }, [dash, curveFilter]);

  // Aggregate curve by level (L0..L4) for clean SVG chart
  const chartLevels = useMemo(() => {
    const map = new Map<
      number,
      { level: number; runs: number; gross: number; review: number; net: number; okRate: number; optimal: boolean }
    >();
    for (const pt of filteredCurve) {
      const curItem = map.get(pt.level) ?? {
        level: pt.level,
        runs: 0,
        gross: 0,
        review: 0,
        net: 0,
        okRate: 0,
        optimal: false,
      };
      curItem.gross += pt.avg_gross_usd * pt.runs;
      curItem.review += pt.avg_review_usd * pt.runs;
      curItem.net += pt.avg_net_roi_usd * pt.runs;
      curItem.okRate += pt.first_pass_pct * pt.runs;
      curItem.runs += pt.runs;
      if (pt.verdict === 'otimo') curItem.optimal = true;
      map.set(pt.level, curItem);
    }
    return Array.from(map.values())
      .sort((a, b) => a.level - b.level)
      .map((x) => ({
        level: x.level,
        runs: x.runs,
        avgGross: x.runs > 0 ? x.gross / x.runs : 0,
        avgReview: x.runs > 0 ? x.review / x.runs : 0,
        avgNet: x.runs > 0 ? x.net / x.runs : 0,
        okPct: x.runs > 0 ? Math.round(x.okRate / x.runs) : 0,
        optimal: x.optimal,
      }));
  }, [filteredCurve]);

  if (loading && !dash) {
    return (
      <div className="st-panel" style={{ padding: 28, textAlign: 'center', color: 'var(--eq-ink-3)' }}>
        Calibrando envelope de recursos e curva de trajetória…
      </div>
    );
  }
  if (!dash) return null;

  const env = dash.envelope;
  const wq = dash.weekly_coordinator;
  const tot = dash.summary_totals;

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 18 }}>
      {/* Top 4-KPI Hairline Strip */}
      <div className="st-strip">
        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">ROI Líquido Local</span>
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
              Bruto {money(tot.total_gross_usd, 2)} · Revisão -{money(tot.total_review_rework_usd, 2)}
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">Folga &amp; GPU Ociosa</span>
            <span className={`eq-pill ${env.within_budget ? 'green' : 'amber'}`}>
              {env.within_budget ? 'Dentro do teto' : 'Pausado'}
            </span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 22 }}>
            {env.gpu_idle_opportunity_pct}%
            <span style={{ fontSize: 12, fontWeight: 500, color: 'var(--eq-ink-3)' }}> livre</span>
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>
              RAM {env.ram_free_gb.toFixed(1)} GB livre · CPU {env.cpu_load_pct}% · {env.active_ai_sessions} IA(s)
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">Acerto 1ª Passagem</span>
            {tot.rework_events_caught > 0 && (
              <span className="eq-pill amber">{tot.rework_events_caught} retrab.</span>
            )}
          </div>
          <div className="st-hero-num" style={{ fontSize: 22 }}>
            {tot.overall_first_pass_pct}%
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>
              Retrabalho real: {tot.overall_rework_pct}% (descontado do ROI)
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">Relay Semanal</span>
            <span className="eq-pill blue">{wq.distinct_reset_days} resets</span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 19 }}>
            {wq.priority_label}
          </div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>Maior folga / prioridade agora</span>
          </div>
        </div>
      </div>

      {/* SECTION 1: Live Weekly Quota Sync (Real Telemetry + MCP Reports + Individual Tier Selectors) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <CalendarClock size={13} /> Cotas Semanais (Telemetria Real + MCP)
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
                  onToast(res.message || 'Telemetria sincronizada e pedido MCP enviado!');
                  await load(true);
                } catch (err) {
                  onToast(err instanceof Error ? err.message : 'Erro ao sincronizar cotas.');
                } finally {
                  setBusy(null);
                }
              }}
            >
              <Radio size={11} /> {busy === 'ask_quota' ? 'Sincronizando…' : 'Sincronizar / Perguntar via MCP'}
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
              {wq.coordinator_headline_pt}
            </div>
            <span className="mono" style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
              Atual: {money(wq.total_monthly_usd, 0)}/mês · {wq.distinct_reset_days} resets/sem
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
                        {wp.data_source_label_pt || 'Estimado'}
                      </span>
                      <span className={`eq-pill ${weeklyPillTone(wp.status)}`} style={{ fontSize: 10 }}>
                        {wp.status_label_pt}
                      </span>
                    </div>
                  </div>

                  {/* Independent Tier Selector per Provider */}
                  {providerTiers.length > 0 && (
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6, fontSize: 11.5 }}>
                      <span style={{ color: 'var(--eq-ink-3)' }}>Plano:</span>
                      <select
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
                          applyWeekly(body, `Plano de ${wp.label} atualizado.`);
                        }}
                      >
                        {providerTiers.map((t) => (
                          <option key={t.id} value={t.id}>
                            {t.name}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}

                  {/* Honest Weekly Usage Bar (Real Telemetry / MCP / API-$ Estimate) */}
                  <div>
                    <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4, fontVariantNumeric: 'tabular-nums' }}>
                      <span>
                        <strong>{wp.weekly_used_pct}%</strong> usado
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
                        title={`Tempo decorrido da semana: ${wp.week_elapsed_pct}%`}
                        style={{
                          position: 'absolute',
                          left: `${Math.min(99, wp.week_elapsed_pct)}%`,
                          top: -2,
                          width: 2,
                          height: 11,
                          borderRadius: 2,
                          background: '#111111',
                          opacity: 0.7,
                        }}
                      />
                    </div>
                    <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginTop: 6, fontSize: 11, color: 'var(--eq-ink-3)' }}>
                      <span>
                        Reseta em <strong>{wp.reset_countdown_pt}</strong> ({wp.reset_exact_label_pt || wp.reset_day_label_pt})
                      </span>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
                        {src !== 'live_telemetry' && (
                          <select
                            className="eq-input"
                            style={{ padding: '2px 4px', fontSize: 10.5, height: 22, width: 54 }}
                            value={wp.reset_weekday}
                            disabled={busy === 'weekly'}
                            title="Dia de reset semanal"
                            onChange={(e) => {
                              const day = Number(e.target.value);
                              const body =
                                wp.provider === 'claude'
                                  ? { claude_reset_weekday: day }
                                  : wp.provider === 'codex'
                                    ? { codex_reset_weekday: day }
                                    : { gemini_reset_weekday: day };
                              applyWeekly(body, `Reset de ${wp.label}: ${WEEKDAYS[day]?.label}.`);
                            }}
                          >
                            {WEEKDAYS.map((d) => (
                              <option key={d.id} value={d.id}>
                                {d.label}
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
                          {isCalibrating ? 'Fechar' : 'Calibrar %'}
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
                      <span style={{ fontSize: 11, color: 'var(--eq-ink-2)' }}>Real (%):</span>
                      <input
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
                            onToast(`Cota real de ${wp.label} calibrada em ${calibratePct}%!`);
                            await load(true);
                          } finally {
                            setBusy(null);
                          }
                        }}
                      >
                        <Check size={11} /> Salvar
                      </button>
                    </div>
                  )}

                  <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', lineHeight: 1.4 }}>
                    {wp.recommended_action_pt}
                  </div>
                </div>
              );
            })}
          </div>

          <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', lineHeight: 1.45 }}>
            <strong>Como funciona:</strong> o Codex sincroniza automaticamente da telemetria oficial (`rate_limits`); Claude e Antigravity podem responder via tool MCP <code className="mono">equinox_report_quota</code> ou calibração rápida em 1 clique — sem nunca inventar 100% em cima de tokens de cache.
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
            `Combo aplicado: ${combo.label_pt} (${money(combo.monthly_cost_usd, 0)}/mês)!`
          );

        const topCards = [opt.best_value, opt.leanest_viable, opt.max_per_dollar].filter(
          (c, idx, arr) => arr.findIndex((x) => x.id === c.id) === idx
        );

        return (
          <section className="st-section">
            <div className="st-section-head">
              <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                <Coins size={13} /> Otimizador Inteligente de Planos (48 Combinações · Máximo pelo Menor Custo)
              </span>
              <span className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                Baseado nos seus {money(opt.measured_30d_api_usd, 0)}/30d reais + {opt.local_gpu_offload_potential_pct}% GPU local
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
                {opt.summary_pt}
              </div>

              {/* Demand Distribution Bar (Real 30d share per provider) */}
              <div style={{ display: 'flex', gap: 10, flexWrap: 'wrap', fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                <span style={{ color: 'var(--eq-ink-3)', fontWeight: 600 }}>Sua demanda real (30d):</span>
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
                          {combo.badge_pt || 'Estratégia'}
                        </span>
                        <span style={{ fontSize: 15, fontWeight: 700, fontVariantNumeric: 'tabular-nums' }}>
                          {money(combo.monthly_cost_usd, 0)}
                          <span style={{ fontSize: 10.5, fontWeight: 400, color: 'var(--eq-ink-3)' }}>/mês</span>
                        </span>
                      </div>

                      <div style={{ display: 'flex', flexDirection: 'column', gap: 3, fontSize: 11.5, color: 'var(--eq-ink-2)' }}>
                        <div>● <strong>Claude:</strong> {combo.claude_name}</div>
                        <div>● <strong>Codex:</strong> {combo.codex_name}</div>
                        <div>● <strong>Google AI:</strong> {combo.gemini_name}</div>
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
                        <span>Cobertura: <strong>{combo.coverage_pct}%</strong></span>
                        <span style={{ color: saves > 0 ? '#15803d' : 'var(--eq-ink-3)', fontWeight: 600 }}>
                          {saves > 0
                            ? `Poupa ${money(saves, 0)}/mês`
                            : isCurrent
                              ? 'Atual'
                              : `${combo.effective_roi_multiplier.toFixed(1)}× ROI`}
                        </span>
                      </div>

                      <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', lineHeight: 1.35 }}>
                        {combo.rationale_pt}
                      </div>

                      <button
                        className={`eq-btn sm ${isCurrent ? 'soft' : 'primary'}`}
                        style={{ marginTop: 'auto' }}
                        disabled={busy === 'weekly' || isCurrent}
                        onClick={() => applyCombo(combo)}
                      >
                        {isCurrent ? 'Combo ativo' : `Aplicar (${money(combo.monthly_cost_usd, 0)}/mês)`}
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
                    <div style={{ fontSize: 12, fontWeight: 600 }}>
                      Simulador por teto de orçamento: <span className="mono">{money(budgetSliderUsd, 0)}/mês</span>
                    </div>
                    <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                      Arraste de US$ 20 a US$ 600 para achar o combo ótimo de Pareto
                    </span>
                  </div>
                  <input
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
                        Melhor combo até {money(budgetSliderUsd, 0)}: {sliderPick.label_pt}
                      </div>
                      <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                        Custo real: <strong>{money(sliderPick.monthly_cost_usd, 0)}/mês</strong> · Cobertura estimada:{' '}
                        <strong>{sliderPick.coverage_pct}%</strong> · {sliderPick.effective_roi_multiplier.toFixed(1)}× ROI
                        {sliderPick.savings_vs_current_monthly_usd > 0
                          ? ` · Economia de ${money(sliderPick.savings_vs_current_annual_usd, 0)}/ano`
                          : ''}
                      </div>
                    </div>
                    <button
                      className="eq-btn soft sm"
                      disabled={busy === 'weekly'}
                      onClick={() => applyCombo(sliderPick)}
                    >
                      Aplicar combo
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
            <ShieldCheck size={13} /> Envelope de Recursos do PC (Teto Local)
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
                    `Envelope "${p === 'gentle' ? 'Suave' : p === 'turbo' ? 'Turbo' : 'Equilibrado'}" aplicado.`
                  )
                }
              >
                {p === 'gentle' ? 'Suave' : p === 'turbo' ? 'Turbo' : 'Equilibrado'}
              </button>
            ))}
            <button
              className="eq-btn ghost sm"
              onClick={() => setSlidersOpen((v) => !v)}
            >
              <SlidersHorizontal size={12} /> {slidersOpen ? 'Ocultar' : 'Ajustar'}
            </button>
          </div>
        </div>

        <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
            <div style={{ fontSize: 12.5, color: env.within_budget ? 'var(--eq-ink-2)' : '#b45309', fontWeight: 500 }}>
              {env.summary_pt}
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
                      ? 'Otimização automática ativada!'
                      : 'Otimização automática pausada (modo conservador).'
                  )
                }
              />
              Otimização automática ativa
            </label>
          </div>

          {/* 4 Live Resource Gauges */}
          <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(160px, 1fr))', gap: 10 }}>
            {[
              {
                label: 'RAM Livre',
                val: `${env.ram_free_gb.toFixed(1)} GB`,
                cap: `piso ≥ ${dash.budget.min_free_ram_gb.toFixed(1)} GB`,
                pct: Math.min(100, env.ram_used_pct),
                ok: env.ram_free_gb >= dash.budget.min_free_ram_gb,
              },
              {
                label: 'VRAM GPU',
                val: env.vram_used_pct != null ? `${env.vram_used_pct}%` : '—',
                cap: `teto ≤ ${dash.budget.max_vram_pct}%`,
                pct: env.vram_used_pct ?? 0,
                ok: (env.vram_used_pct ?? 0) <= dash.budget.max_vram_pct,
              },
              {
                label: 'CPU Sistema',
                val: `${env.cpu_load_pct}%`,
                cap: `teto ≤ ${dash.budget.max_cpu_pct}%`,
                pct: env.cpu_load_pct,
                ok: env.cpu_load_pct <= dash.budget.max_cpu_pct,
              },
              {
                label: 'GPU Externa',
                val: env.gpu_util_pct != null ? `${env.gpu_util_pct}%` : '—',
                cap: `teto ≤ ${dash.budget.max_gpu_util_pct}%`,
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
                      background: g.ok ? '#15803d' : '#d97706',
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
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  Piso RAM livre: <strong>{ramGb.toFixed(1)} GB</strong>
                </div>
                <input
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
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  Teto VRAM: <strong>{vramPct}%</strong>
                </div>
                <input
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
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  Teto CPU: <strong>{cpuPct}%</strong>
                </div>
                <input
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
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  Teto GPU externa: <strong>{gpuPct}%</strong>
                </div>
                <input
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
                <div style={{ fontSize: 11.5, color: 'var(--eq-ink-2)', marginBottom: 4 }}>
                  Degrau máx.: <strong>L{maxLvl}</strong>
                </div>
                <input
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
                      'Envelope de recursos salvo!'
                    )
                  }
                >
                  Salvar limites
                </button>
              </div>
            </div>
          )}
        </div>
      </section>

      {/* SECTION 3: Per-Provider Autonomy Ladder (Claude / Codex / Antigravity x Local Model) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <Gauge size={13} /> Autonomia por Provedor × <span className="mono">{dash.active_local_model}</span>
          </span>
          {historicalCount > 0 && (
            <button
              className="eq-btn ghost sm"
              onClick={() => setShowHistoricalModels((v) => !v)}
            >
              {showHistoricalModels ? 'Só modelo ativo' : `+${historicalCount} modelo(s) anteriores`}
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
                    <div className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                      {prof.local_model}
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
                    {prof.status_badge}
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
                        title={`${lv.code} (${lv.name_pt}): até ${lv.max_files} arq, <=${lv.max_file_lines} linhas — clique para travar`}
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
                  <strong>{prof.level_spec.code} · {prof.level_spec.name_pt}</strong>: até {prof.level_spec.max_files} arq, ≤{prof.level_spec.max_file_lines} linhas ({prof.level_spec.examples_pt}).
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
                    <div style={{ color: 'var(--eq-ink-3)' }}>1ª Passagem</div>
                    <div style={{ fontWeight: 600 }}>{prof.first_pass_rate_pct}% ({prof.total_runs})</div>
                  </div>
                  <div>
                    <div style={{ color: 'var(--eq-ink-3)' }}>Retrabalho</div>
                    <div style={{ fontWeight: 600, color: prof.rework_rate_pct > 15 ? '#dc2626' : 'var(--eq-ink)' }}>
                      {prof.rework_rate_pct}%
                    </div>
                  </div>
                  <div>
                    <div style={{ color: 'var(--eq-ink-3)' }}>ROI / task</div>
                    <div style={{ fontWeight: 600, color: prof.avg_net_roi_usd >= 0 ? '#15803d' : '#dc2626' }}>
                      {prof.avg_net_roi_usd >= 0 ? '+' : ''}
                      {money(prof.avg_net_roi_usd, 3)}
                    </div>
                  </div>
                </div>

                <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', lineHeight: 1.35 }}>
                  {prof.last_transition_reason}
                </div>

                {prof.is_active_model && (
                  <div style={{ display: 'flex', gap: 6, marginTop: 'auto', paddingTop: 2 }}>
                    <button
                      className="eq-btn soft sm"
                      style={{ flex: 1 }}
                      disabled={isBusy || prof.current_level >= dash.budget.max_level_cap}
                      onClick={() => applyProfileAction(prof, 'probe_next')}
                    >
                      <TrendingUp size={11} /> Sondar L{Math.min(dash.budget.max_level_cap, prof.current_level + 1)}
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
            <Activity size={13} /> Curva Real: Complexidade × ROI Líquido (Benchmark Aplicado)
          </span>
          <div className="eq-seg">
            {[
              { id: 'all', label: 'Todos' },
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

        <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          {chartLevels.length === 0 ? (
            <div className="eq-empty" style={{ padding: 20 }}>
              Ainda sem tarefas registradas para este filtro — assim que os provedores delegarem para a GPU local, a curva Complexidade × ROI aparece automaticamente.
            </div>
          ) : (
            <>
              {/* Clean SVG Bar Chart: Gross Saved vs Review/Rework Cost vs Net ROI per Level */}
              {(() => {
                const maxVal = Math.max(
                  0.02,
                  ...chartLevels.map((c) => Math.max(c.avgGross, c.avgReview, Math.abs(c.avgNet)))
                );
                const w = 680;
                const h = 164;
                const padL = 42;
                const padB = 28;
                const padT = 18;
                const plotH = h - padT - padB;
                const colW = (w - padL - 20) / Math.max(1, chartLevels.length);
                return (
                  <div style={{ width: '100%', overflowX: 'auto' }}>
                    <svg viewBox={`0 0 ${w} ${h}`} style={{ width: '100%', maxHeight: 175, display: 'block' }}>
                      <line x1={padL} y1={padT + plotH} x2={w - 14} y2={padT + plotH} stroke="#e4e4e7" strokeWidth="1" />
                      <line x1={padL} y1={padT + plotH * 0.5} x2={w - 14} y2={padT + plotH * 0.5} stroke="#f4f4f5" strokeWidth="1" strokeDasharray="4 4" />
                      {chartLevels.map((c, idx) => {
                        const cx = padL + idx * colW + colW * 0.5;
                        const hGross = Math.max(2, (c.avgGross / maxVal) * plotH);
                        const hRev = Math.max(2, (c.avgReview / maxVal) * plotH);
                        const hNet = Math.max(2, (Math.max(0, c.avgNet) / maxVal) * plotH);
                        return (
                          <g key={c.level}>
                            {/* Gross Saved */}
                            <rect
                              x={cx - 34}
                              y={padT + plotH - hGross}
                              width={20}
                              height={hGross}
                              rx={4}
                              fill="rgba(21,128,61,0.28)"
                            />
                            {/* Review + Rework Cost */}
                            <rect
                              x={cx - 10}
                              y={padT + plotH - hRev}
                              width={20}
                              height={hRev}
                              rx={4}
                              fill="rgba(217,119,6,0.65)"
                            />
                            {/* Net ROI */}
                            <rect
                              x={cx + 14}
                              y={padT + plotH - hNet}
                              width={20}
                              height={hNet}
                              rx={4}
                              fill={c.avgNet >= 0 ? '#15803d' : '#dc2626'}
                            />
                            <text
                              x={cx}
                              y={padT + plotH + 14}
                              textAnchor="middle"
                              fontSize="11"
                              fontWeight="600"
                              fill="#111111"
                            >
                              L{c.level}{c.optimal ? ' ★' : ''}
                            </text>
                            <text
                              x={cx}
                              y={padT + plotH + 25}
                              textAnchor="middle"
                              fontSize="9.5"
                              fill="#71717a"
                            >
                              {c.runs} job(s) · {c.okPct}% ok
                            </text>
                          </g>
                        );
                      })}
                    </svg>
                    <div style={{ display: 'flex', gap: 14, justifyContent: 'center', fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 4 }}>
                      <span><b style={{ color: 'rgba(21,128,61,0.55)' }}>■</b> Economia Bruta / task</span>
                      <span><b style={{ color: '#d97706' }}>■</b> Custo Revisão + Retrabalho</span>
                      <span><b style={{ color: '#15803d' }}>■</b> ROI Líquido Real</span>
                    </div>
                  </div>
                );
              })()}

              {/* Breakdown Table per (Provider × Model × Level) */}
              <div style={{ overflowX: 'auto' }}>
                <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 12 }}>
                  <thead>
                    <tr style={{ borderBottom: '1px solid var(--eq-line)', color: 'var(--eq-ink-3)', textAlign: 'left' }}>
                      <th style={{ padding: '6px 8px' }}>Provedor × Modelo</th>
                      <th style={{ padding: '6px 8px' }}>Nível</th>
                      <th style={{ padding: '6px 8px' }}>Jobs</th>
                      <th style={{ padding: '6px 8px' }}>1ª Pass.</th>
                      <th style={{ padding: '6px 8px' }}>Bruto</th>
                      <th style={{ padding: '6px 8px' }}>Revisão</th>
                      <th style={{ padding: '6px 8px' }}>ROI Líquido</th>
                      <th style={{ padding: '6px 8px' }}>Veredito</th>
                    </tr>
                  </thead>
                  <tbody>
                    {filteredCurve.slice(0, 14).map((pt) => (
                      <tr
                        key={`${pt.provider}:${pt.local_model}:${pt.level}`}
                        style={{ borderBottom: '1px solid var(--eq-line)', fontVariantNumeric: 'tabular-nums' }}
                      >
                        <td style={{ padding: '7px 8px', fontWeight: 500 }}>
                          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                            <span style={{ width: 7, height: 7, borderRadius: '50%', background: providerColor(pt.provider) }} />
                            {pt.provider} · <span className="mono" style={{ fontSize: 11 }}>{pt.local_model}</span>
                          </span>
                        </td>
                        <td style={{ padding: '7px 8px', fontWeight: 600 }}>{pt.level_code}</td>
                        <td style={{ padding: '7px 8px' }}>{pt.runs}</td>
                        <td style={{ padding: '7px 8px' }}>{pt.first_pass_pct}%</td>
                        <td style={{ padding: '7px 8px' }}>{money(pt.avg_gross_usd, 3)}</td>
                        <td style={{ padding: '7px 8px', color: '#b45309' }}>-{money(pt.avg_review_usd, 3)}</td>
                        <td style={{ padding: '7px 8px', fontWeight: 600, color: pt.avg_net_roi_usd >= 0 ? '#15803d' : '#dc2626' }}>
                          {pt.avg_net_roi_usd >= 0 ? '+' : ''}
                          {money(pt.avg_net_roi_usd, 3)}
                        </td>
                        <td style={{ padding: '7px 8px' }}>
                          <span className={`eq-pill ${verdictPillTone(pt.verdict)}`} style={{ fontSize: 10.5 }}>
                            {verdictLabel(pt.verdict)}
                          </span>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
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
              <Sparkles size={13} /> Insights da Trajetória Real
            </span>
          </div>
          <div className="st-panel">
            {dash.insights_pt.map((ins, i) => (
              <div key={i} className="st-row" style={{ gap: 10 }}>
                <div className="st-row-icon" style={{ background: 'var(--eq-canvas)', border: '1px solid var(--eq-line)' }}>
                  <Cpu size={13} />
                </div>
                <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', lineHeight: 1.45 }}>{ins}</div>
              </div>
            ))}
          </div>
        </section>
      )}

      {dash.trajectory.length > 0 && (
        <section className="st-section">
          <div className="st-section-head">
            <span className="st-section-label">Últimas execuções medidas ({dash.trajectory.length})</span>
          </div>
          <div className="st-panel">
            {dash.trajectory.slice(0, 12).map((t) => (
              <div key={t.id} className="st-row" style={{ gap: 10 }}>
                <div style={{ minWidth: 0, flex: 1 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap', fontSize: 12.5, fontWeight: 600 }}>
                    <span style={{ width: 7, height: 7, borderRadius: '50%', background: providerColor(t.provider) }} />
                    <span>{t.provider}</span>
                    <span className="eq-pill gray" style={{ fontSize: 10 }}>L{t.level}</span>
                    <span className="mono" style={{ fontSize: 11, fontWeight: 400, color: 'var(--eq-ink-3)' }}>
                      {t.local_model}
                    </span>
                    {t.rework_detected && (
                      <span className="eq-pill red" style={{ fontSize: 10, display: 'inline-flex', alignItems: 'center', gap: 3 }}>
                        <AlertTriangle size={10} /> Retrabalho
                      </span>
                    )}
                  </div>
                  <div className="st-row-sub">
                    {t.task_category} · {t.files_count} arq · {(t.duration_ms / 1000).toFixed(1)}s · PC {t.system_load_level} (RAM {t.ram_used_pct}% · CPU {t.cpu_load_pct}%) · {fmtTime(t.created_at)}
                  </div>
                  {t.rework_reason && (
                    <div style={{ fontSize: 11, color: '#b91c1c', marginTop: 2 }}>{t.rework_reason}</div>
                  )}
                </div>
                <div style={{ textAlign: 'right', fontVariantNumeric: 'tabular-nums' }}>
                  <div style={{ fontSize: 13, fontWeight: 600, color: t.net_roi_usd >= 0 ? '#15803d' : '#dc2626' }}>
                    {t.net_roi_usd >= 0 ? '+' : ''}
                    {money(t.net_roi_usd, 3)}
                  </div>
                  <div style={{ fontSize: 10.5, color: 'var(--eq-ink-3)' }}>
                    Bruto {money(t.gross_saved_usd, 3)} · Rev -{money(t.spec_review_cost_usd + t.rework_cost_usd, 3)}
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
