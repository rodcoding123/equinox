import { lazy, Suspense, useEffect, useRef, useState } from 'react';
import { useFocusTrap } from '../hooks/useFocusTrap';
import { useLocale } from '../i18n';
import {
  Activity,
  ChevronRight,
  ExternalLink,
  FileSpreadsheet,
  FlaskConical,
  Layers,
  Play,
  RotateCcw,
  Sparkles,
  Terminal,
  Trash2,
  X,
} from 'lucide-react';
import {
  api,
  BenchmarkReport,
  ContextDietAudit,
  DistillCorrectionsResponse,
  FilterExecution,
  FilterStats,
  fmtTokens,
  GatewayOverview,
  InsightsOverviewPayload,
  KaizenDashboard,
  SessionWaterfallReport,
  SystemPerfStats,
} from '../api';
import { fetchCached, getCached } from '../cache';
const DailyTrendChart = lazy(() =>
  import('../components/InsightCharts').then((m) => ({ default: m.DailyTrendChart }))
);
const KaizenWeeklyChart = lazy(() =>
  import('../components/InsightCharts').then((m) => ({ default: m.KaizenWeeklyChart }))
);
const QuadrantScatterChart = lazy(() =>
  import('../components/InsightCharts').then((m) => ({ default: m.QuadrantScatterChart }))
);
const SessionWaterfallChart = lazy(() =>
  import('../components/InsightCharts').then((m) => ({ default: m.SessionWaterfallChart }))
);

const EconomicsPanel = lazy(() =>
  import('../components/EconomicsPanel').then((m) => ({ default: m.EconomicsPanel }))
);
const AdaptivePanel = lazy(() =>
  import('../components/AdaptivePanel').then((m) => ({ default: m.AdaptivePanel }))
);

export type HealthDrawer = 'gateway' | 'filter' | 'waterfall' | 'kaizen' | 'report' | 'economics' | 'adaptive' | null;

interface Props {
  refreshTick: number;
  requestedDrawer: HealthDrawer;
  onClearRequestedDrawer: () => void;
  onToast: (msg: string) => void;
}

export function HealthView({
  refreshTick,
  requestedDrawer,
  onClearRequestedDrawer,
  onToast,
}: Props) {
  const [days, setDays] = useState<7 | 30>(30);
  const [healthMode, setHealthMode] = useState<'efficiency' | 'economics' | 'adaptive'>('efficiency');
  const [chartTab, setChartTab] = useState<'weekly' | 'quadrant' | 'daily'>('weekly');
  const [drawer, setDrawer] = useState<HealthDrawer>(null);

  const [bench, setBench] = useState<BenchmarkReport | null>(() => getCached(`benchmarks:${30}`));
  const [diet, setDiet] = useState<ContextDietAudit | null>(() => getCached('context_diet'));
  const [gateway, setGateway] = useState<GatewayOverview | null>(() => getCached('gateway'));
  const [filterStats, setFilterStats] = useState<FilterStats | null>(() => getCached('filter_stats'));
  const [kaizen, setKaizen] = useState<KaizenDashboard | null>(() => getCached('kaizen'));
  const [insights, setInsights] = useState<InsightsOverviewPayload | null>(() => getCached('insights'));
  const [sysPerf, setSysPerf] = useState<SystemPerfStats | null>(() => getCached('sys_perf'));

  const [busy, setBusy] = useState<string | null>(null);

  // Filter live tester state (inside drawer only)
  const [testCmd, setTestCmd] = useState('git status');
  const [testRes, setTestRes] = useState<FilterExecution | null>(null);

  // Waterfall state (inside drawer only)
  const [waterfall, setWaterfall] = useState<SessionWaterfallReport | null>(null);
  const [loadingWf, setLoadingWf] = useState(false);

  // Kaizen / Distiller state (inside drawer only)
  const [distill, setDistill] = useState<DistillCorrectionsResponse | null>(null);
  const [expTitle, setExpTitle] = useState('');
  const [expHyp, setExpHyp] = useState('');

  useEffect(() => {
    if (requestedDrawer) {
      if (requestedDrawer === 'economics') {
        setHealthMode('economics');
        setDrawer(null);
      } else if (requestedDrawer === 'adaptive') {
        setHealthMode('adaptive');
        setDrawer(null);
      } else {
        setHealthMode('efficiency');
        setDrawer(requestedDrawer);
      }
      onClearRequestedDrawer();
    }
  }, [requestedDrawer, onClearRequestedDrawer]);

  const { t, locale } = useLocale();
  const loadGenRef = useRef(0);
  const drawerRef = useRef<HTMLDivElement>(null);

  useFocusTrap(drawerRef, Boolean(drawer), () => setDrawer(null));

  function formatEnText(raw: string): string {
    if (locale !== 'en') return raw;
    return raw
      .replace(/Maior salto no Turno #(\d+) \(([^)]+)\), elevando o contexto para ([^.]+)\.?/gi, 'Largest jump on Turn #$1 ($2), pushing context to $3.')
      .replace(/lidera em qualidade/gi, 'leads in quality')
      .replace(/tarefas reais/gi, 'real tasks')
      .replace(/sessão\(ões\) obesa\(s\)/gi, 'oversized session(s)')
      .replace(/Loops de erro recorrentes/gi, 'Recurring error loops')
      .replace(/Contexto acima de/gi, 'Context above')
      .replace(/tokens poupados/gi, 'tokens saved')
      .replace(/por tarefa/gi, 'per task')
      .replace(/em média/gi, 'on average')
      .replace(/nos últimos/gi, 'over the last')
      .replace(/dias/gi, 'days');
  }

  async function loadAll(force = false) {
    // Strictly <=3 requests on Eficiência mount: benchmarks, context_diet, AND filter_stats (so terminal switch is always accurate!)
    if (healthMode !== 'efficiency' && !drawer) {
      return;
    }
    const gen = ++loadGenRef.current;
    const cachedB = getCached<BenchmarkReport>(`benchmarks:${days}`);
    if (cachedB) setBench(cachedB);
    const [b, d, f] = await Promise.all([
      fetchCached(`benchmarks:${days}`, () => api.benchmarks(days), { maxAgeMs: 45_000, force }).catch(() => null),
      fetchCached('context_diet', () => api.contextDiet(), { maxAgeMs: 45_000, force }).catch(() => null),
      fetchCached('filter_stats', () => api.filterStats(), { maxAgeMs: 45_000, force }).catch(() => null),
    ]);
    if (loadGenRef.current !== gen) return;
    if (b) setBench(b);
    if (d) setDiet(d);
    if (f) setFilterStats(f);
  }

  // Lazy-fetch drawer-only telemetry when opened
  useEffect(() => {
    if (drawer === 'gateway') {
      fetchCached('gateway', () => api.mcpGateway(), { maxAgeMs: 60_000 }).then(setGateway).catch(() => {});
    } else if (drawer === 'filter') {
      fetchCached('filter_stats', () => api.filterStats(), { maxAgeMs: 45_000 }).then(setFilterStats).catch(() => {});
    } else if (drawer === 'kaizen') {
      fetchCached('kaizen', () => api.kaizenDashboard(), { maxAgeMs: 45_000 }).then(setKaizen).catch(() => {});
    } else if (drawer === 'report') {
      fetchCached('insights', () => api.insightsOverview(), { maxAgeMs: 60_000 }).then(setInsights).catch(() => {});
    }
  }, [drawer]);

  const lastRefreshTickRef = useRef(refreshTick);

  useEffect(() => {
    const isManualTick = refreshTick !== lastRefreshTickRef.current;
    lastRefreshTickRef.current = refreshTick;
    loadAll(isManualTick);
  }, [days, refreshTick, healthMode]);

  async function openWaterfall(provider: string, sessionId: string) {
    setDrawer('waterfall');
    setLoadingWf(true);
    try {
      const wf = await api.sessionWaterfall(provider, sessionId);
      setWaterfall(wf);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao abrir Raio-X da sessão.', 'Failed to open session X-Ray.'));
    } finally {
      setLoadingWf(false);
    }
  }

  async function handleToggleFilter(next: boolean) {
    if (!filterStats) return;
    setBusy('filter_toggle');
    try {
      await api.filterConfig(next);
      setFilterStats((prev) => (prev ? { ...prev, cli_filter_enabled: next } : prev));
      const fresh = await fetchCached('filter_stats', () => api.filterStats(), { force: true }).catch(() => null);
      if (fresh) setFilterStats(fresh);
      onToast(next ? t('Modo enxuto no terminal ativado.', 'Lean terminal mode enabled.') : t('Modo enxuto pausado.', 'Lean terminal mode paused.'));
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao alterar filtro.', 'Failed to toggle filter.'));
    } finally {
      setBusy(null);
    }
  }

  async function handlePreviewFilter(e: React.FormEvent) {
    e.preventDefault();
    if (!testCmd.trim()) return;
    setBusy('filter_preview');
    try {
      const res = await api.filterPreview(testCmd.trim());
      setTestRes(res);
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao testar comando.', 'Failed to test command.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleGatewayAbsorb(provider: string) {
    setBusy(`abs_${provider}`);
    try {
      const r = await api.mcpGatewayAbsorb(provider);
      onToast(r.message || 'Ferramentas movidas para carregamento sob demanda (backup salvo).');
      const freshGw = await fetchCached('gateway', () => api.mcpGateway(), { force: true }).catch(() => null);
      if (freshGw) setGateway(freshGw);
      await loadAll(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao ativar modo leve.');
    } finally {
      setBusy(null);
    }
  }

  async function handleGatewayRestore(provider: string) {
    setBusy(`rest_${provider}`);
    try {
      const r = await api.mcpGatewayRestore(provider);
      onToast(r.message || t('Backup restaurado com sucesso.', 'Backup restored cleanly.'));
      const freshGw = await fetchCached('gateway', () => api.mcpGateway(), { force: true }).catch(() => null);
      if (freshGw) setGateway(freshGw);
      await loadAll(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao restaurar backup.', 'Failed to restore backup.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleDistill() {
    setBusy('distill');
    try {
      const r = await api.kaizenDistillCorrections();
      setDistill(r);
      onToast(
        t(
          `${r.proposals.length} sugestão(ões) extraída(s) das suas conversas.`,
          `${r.proposals.length} suggestion(s) extracted from your conversations.`
        )
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao analisar correções.', 'Failed to analyze corrections.'));
    } finally {
      setBusy(null);
    }
  }

  async function handleCreateExp(e: React.FormEvent) {
    e.preventDefault();
    if (!expTitle.trim() || !expHyp.trim()) return;
    setBusy('exp');
    try {
      await api.kaizenCreateExperiment({
        title: expTitle.trim(),
        hypothesis: expHyp.trim(),
        kind: 'prompt',
      });
      setExpTitle('');
      setExpHyp('');
      onToast(t('Experimento iniciado — o Equinox vai comparar Antes × Depois.', 'Experiment started — Equinox will compare Before × After.'));
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Erro ao criar experimento.');
    } finally {
      setBusy(null);
    }
  }

  const avgQuality = bench ? Math.round(bench.summary.ecosystem_quality_score) : 0;
  const avgTokTask = bench ? Math.round(bench.summary.avg_tokens_per_task) : 0;
  const totalSaved = bench ? bench.summary.total_tokens_saved : 0;
  const obeseCount = diet?.obese_sessions.length ?? 0;

  return (
    <div>
      {/* Calm Header */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">{t('Saúde', 'Health')}</h1>
          <p className="st-sub">
            {healthMode === 'economics'
              ? t(
                  'Quanto você economizou, retorno das assinaturas e onde dá para poupar mais.',
                  'How much you saved, subscription ROI, and actionable opportunities to save more.'
                )
              : healthMode === 'adaptive'
                ? t(
                    'Limites de memória da máquina, economia automática e rodízio semanal das suas IAs.',
                    'Machine resource limits, automatic savings calibration, and weekly AI rotation.'
                  )
                : t(
                    kaizen?.efficiency_streak_label || 'Qualidade, ritmo de consumo e oportunidades reais de economia.',
                    'Quality, token burn rate, and real savings opportunities.'
                  )}
            {sysPerf && (
              <span style={{ marginLeft: 8, opacity: 0.72, fontSize: 11.5 }}>
                · Equinox: {sysPerf.equinox_rss_mb.toFixed(0)} MB RAM · {sysPerf.hit_rate_pct.toFixed(0)}%{' '}
                {t('cache quente', 'warm cache')}
              </span>
            )}
          </p>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <div className="eq-seg">
            <button
              className={`eq-seg-btn ${healthMode === 'efficiency' ? 'active' : ''}`}
              onClick={() => setHealthMode('efficiency')}
            >
              {t('Eficiência', 'Efficiency')}
            </button>
            <button
              className={`eq-seg-btn ${healthMode === 'economics' ? 'active' : ''}`}
              onClick={() => setHealthMode('economics')}
            >
              {t('Economia ($)', 'Economics ($)')}
            </button>
            <button
              className={`eq-seg-btn ${healthMode === 'adaptive' ? 'active' : ''}`}
              onClick={() => setHealthMode('adaptive')}
            >
              {t('Limites', 'Limits')}
            </button>
          </div>
          {healthMode !== 'adaptive' && (
            <div className="eq-seg">
              <button className={`eq-seg-btn ${days === 7 ? 'active' : ''}`} onClick={() => setDays(7)}>
                {t('7 dias', '7 days')}
              </button>
              <button className={`eq-seg-btn ${days === 30 ? 'active' : ''}`} onClick={() => setDays(30)}>
                {t('30 dias', '30 days')}
              </button>
            </div>
          )}
        </div>
      </div>

      {healthMode === 'adaptive' ? (
        <Suspense fallback={<div className="eq-empty">{t('Carregando limites e rodízio semanal…', 'Loading limits & weekly rotation…')}</div>}>
          <AdaptivePanel refreshTick={refreshTick} onToast={onToast} />
        </Suspense>
      ) : healthMode === 'economics' ? (
        <Suspense fallback={<div className="eq-empty">{t('Carregando painel de economia…', 'Loading economics dashboard…')}</div>}>
          <EconomicsPanel
            days={days}
            refreshTick={refreshTick}
            onOpenGateway={() => setDrawer('gateway')}
            onOpenAdaptive={() => setHealthMode('adaptive')}
            onToast={onToast}
          />
        </Suspense>
      ) : (
        <>
          {/* Unified 3-KPI Hairline Strip */}
          <div className="st-strip">
        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t('Qualidade média', 'Average quality')}</span>
            <span className="eq-pill green">{avgQuality}/100</span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 24 }}>{avgQuality}</div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>
              {bench?.summary.total_tasks ?? 0} {t('tarefas medidas', 'measured tasks')}
            </span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t('Custo médio por tarefa', 'Avg tokens per task')}</span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 24 }}>{fmtTokens(avgTokTask)}</div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>{t('tokens faturáveis / tarefa', 'billable tokens / task')}</span>
          </div>
        </div>

        <div className="st-strip-cell">
          <div className="st-cell-top">
            <span className="st-cell-name">{t('Economia acumulada', 'Verified tokens saved')}</span>
          </div>
          <div className="st-hero-num" style={{ fontSize: 24 }}>{fmtTokens(totalSaved)}</div>
          <div className="st-cell-foot" style={{ marginTop: 4 }}>
            <span>{t('GPU local verificada + contexto', 'Verified local GPU + context')}</span>
          </div>
        </div>
      </div>

      {/* Single Calm Chart Stage (1 chart at a time — lazy-loaded!) */}
      <section className="st-section">
        <div className="st-panel-pad">
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 12, marginBottom: 16, flexWrap: 'wrap' }}>
            <div style={{ fontSize: 15, fontWeight: 600, letterSpacing: '-0.015em' }}>
              {chartTab === 'weekly'
                ? t('Evolução semanal de eficiência', 'Weekly efficiency trend')
                : chartTab === 'quadrant'
                  ? t('Qualidade × tokens por tarefa', 'Quality × tokens per task')
                  : t('Ritmo diário por assinatura', 'Daily burn by subscription')}
            </div>
            <div className="eq-seg">
              <button className={`eq-seg-btn ${chartTab === 'weekly' ? 'active' : ''}`} onClick={() => setChartTab('weekly')}>
                {t('Semanal', 'Weekly')}
              </button>
              <button className={`eq-seg-btn ${chartTab === 'quadrant' ? 'active' : ''}`} onClick={() => setChartTab('quadrant')}>
                {t('Qualidade × Custo', 'Quality × Cost')}
              </button>
              <button className={`eq-seg-btn ${chartTab === 'daily' ? 'active' : ''}`} onClick={() => setChartTab('daily')}>
                {t('Diário', 'Daily')}
              </button>
            </div>
          </div>

          <Suspense fallback={<div className="eq-empty">{t('Carregando gráfico…', 'Loading chart…')}</div>}>
            {chartTab === 'weekly' && <KaizenWeeklyChart weeks={kaizen?.weekly_trend ?? []} />}
            {chartTab === 'quadrant' && <QuadrantScatterChart points={bench?.quadrant_points ?? []} />}
            {chartTab === 'daily' && <DailyTrendChart series={bench?.daily_series ?? []} />}
          </Suspense>
        </div>
      </section>

      {/* 5 Clean macOS-Style Action & Diagnosis Rows (Click -> Slide-Over Drawer!) */}
      <section className="st-section">
        <div className="st-section-head">
          <span className="st-section-label">{t('Otimizações & diagnósticos', 'Optimizations & diagnostics')}</span>
        </div>

        <div className="st-panel">
          {/* Row 1: Meta-MCP Gateway */}
          <div
            className="st-row clickable"
            role="button"
            tabIndex={0}
            onClick={() => setDrawer('gateway')}
            onKeyDown={(e) => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                setDrawer('gateway');
              }
            }}
          >
            <div className="st-row-left">
              <div className="st-row-icon"><Layers size={15} /></div>
              <div>
                <div className="st-row-title">{t('Conexões leves sob demanda', 'On-demand lightweight tools')}</div>
                <div className="st-row-sub">
                  {gateway
                    ? t(
                        `${gateway.total_servers} ferramentas detectadas · ~${fmtTokens(gateway.potential_additional_savings)} tok/turno recuperáveis`,
                        `${gateway.total_servers} servers detected · ~${fmtTokens(gateway.potential_additional_savings)} tok/turn recoverable`
                      )
                    : t(
                        'Carregue ferramentas só quando precisar, sem gastar o Turno 0.',
                        'Load external tools only when needed instead of paying Turn-0 schema tax.'
                      )}
                </div>
              </div>
            </div>
            <div className="st-row-right">
              {gateway && gateway.potential_additional_savings > 1000 && (
                <span className="eq-pill green">-{fmtTokens(gateway.potential_additional_savings)} tok</span>
              )}
              <ChevronRight size={15} color="var(--eq-ink-4)" />
            </div>
          </div>

          {/* Row 2: CLI Filter */}
          <div
            className="st-row clickable"
            role="button"
            tabIndex={0}
            onClick={() => setDrawer('filter')}
            onKeyDown={(e) => {
              if (e.target === e.currentTarget && (e.key === 'Enter' || e.key === ' ')) {
                e.preventDefault();
                setDrawer('filter');
              }
            }}
          >
            <div className="st-row-left">
              <div className="st-row-icon"><Terminal size={15} /></div>
              <div>
                <div className="st-row-title">{t('Modo enxuto no terminal', 'Lean terminal mode')}</div>
                <div className="st-row-sub">
                  {t(
                    'Corta 60–90% de ruído em logs de teste e git preservando erros críticos',
                    'Strips 60–90% of repetitive build/test/git noise while keeping key errors'
                  )}
                  {filterStats && filterStats.commands_7d > 0
                    ? t(` · ${filterStats.commands_7d} comandos nos últimos 7d`, ` · ${filterStats.commands_7d} commands in last 7d`)
                    : ''}
                </div>
              </div>
            </div>
            <div className="st-row-right" onClick={(e) => e.stopPropagation()}>
              <button
                type="button"
                role="switch"
                aria-checked={Boolean(filterStats?.cli_filter_enabled)}
                className={`eq-switch ${filterStats?.cli_filter_enabled ? 'on' : ''}`}
                disabled={!filterStats || busy === 'filter_toggle'}
                onClick={() => filterStats && handleToggleFilter(!filterStats.cli_filter_enabled)}
                aria-label={t('Alternar modo enxuto no terminal', 'Toggle lean terminal mode')}
                title={!filterStats ? t('Carregando estado do filtro…', 'Loading filter state…') : undefined}
              />
              <ChevronRight size={15} color="var(--eq-ink-4)" onClick={() => setDrawer('filter')} />
            </div>
          </div>

          {/* Row 3: Heavy Sessions / Waterfall X-Ray */}
          <div
            className="st-row clickable"
            role="button"
            tabIndex={0}
            onClick={() => setDrawer('waterfall')}
            onKeyDown={(e) => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                setDrawer('waterfall');
              }
            }}
          >
            <div className="st-row-left">
              <div className="st-row-icon"><Activity size={15} /></div>
              <div>
                <div className="st-row-title">{t('Raio-X de conversas pesadas', 'Heavy sessions X-Ray')}</div>
                <div className="st-row-sub">
                  {obeseCount > 0
                    ? t(
                        `${obeseCount} conversa(s) passaram de 120k tokens — veja o turno exato do salto.`,
                        `${obeseCount} session(s) exceeded 120k tokens — inspect the exact spike turn.`
                      )
                    : t(
                        'Nenhuma conversa obesa detectada nos últimos dias.',
                        'No oversized sessions detected in the last few days.'
                      )}
                </div>
              </div>
            </div>
            <div className="st-row-right">
              {obeseCount > 0 && <span className="eq-pill amber">{obeseCount}</span>}
              <ChevronRight size={15} color="var(--eq-ink-4)" />
            </div>
          </div>

          {/* Row 4: Kaizen & Correction Distiller */}
          <div
            className="st-row clickable"
            role="button"
            tabIndex={0}
            onClick={() => setDrawer('kaizen')}
            onKeyDown={(e) => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                setDrawer('kaizen');
              }
            }}
          >
            <div className="st-row-left">
              <div className="st-row-icon"><FlaskConical size={15} /></div>
              <div>
                <div className="st-row-title">{t('Melhorias & aprendizado contínuo', 'Kaizen & continuous learning')}</div>
                <div className="st-row-sub">
                  {t(
                    'Experimentos Antes × Depois, extrator automático das suas correções e higiene da memória.',
                    'Before × After experiments, automatic correction distiller, and memory hygiene.'
                  )}
                </div>
              </div>
            </div>
            <div className="st-row-right">
              <span className="eq-pill gray">{kaizen?.experiments.length ?? 0} exp</span>
              <ChevronRight size={15} color="var(--eq-ink-4)" />
            </div>
          </div>

          {/* Row 5: Editorial Local GPU Insights Report */}
          <div
            className="st-row clickable"
            role="button"
            tabIndex={0}
            onClick={() => setDrawer('report')}
            onKeyDown={(e) => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                setDrawer('report');
              }
            }}
          >
            <div className="st-row-left">
              <div className="st-row-icon"><FileSpreadsheet size={15} /></div>
              <div>
                <div className="st-row-title">{t('Relatório completo da IA local', 'Full local AI editorial report')}</div>
                <div className="st-row-sub">
                  {insights?.latest
                    ? insights.latest.narrative.headline
                    : t(
                        'Análise editorial gerada gratuitamente no tempo ocioso da sua GPU.',
                        'Editorial analysis generated during your local GPU idle time (zero API fees).'
                      )}
                </div>
              </div>
            </div>
            <div className="st-row-right">
              <ChevronRight size={15} color="var(--eq-ink-4)" />
            </div>
          </div>
        </div>
      </section>
        </>
      )}

      {/* =========================================================
          SLIDE-OVER DRAWERS (Progressive Disclosure — 1 at a time!)
          ========================================================= */}

      {/* DRAWER 1: Gateway */}
      {drawer === 'gateway' && (
        <div className="st-backdrop" onClick={() => setDrawer(null)}>
          <div ref={drawerRef} className="st-drawer" role="dialog" aria-modal="true" aria-label={t('Conexões leves sob demanda', 'On-demand lean connections')} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <div>
                <h3 className="st-drawer-title">{t('Conexões leves sob demanda', 'On-demand lean connections')}</h3>
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
                  {t(
                    'Substitui dezenas de ferramentas fixas no Turno 0 por 3 buscas sob demanda (com backup automático).',
                    'Replaces dozens of eager Turn-0 tools with 3 on-demand lookups (with automatic backup).'
                  )}
                </div>
              </div>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setDrawer(null)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              {gateway && (
                <>
                  <div className="st-strip" style={{ marginBottom: 0 }}>
                    <div className="st-strip-cell">
                      <div className="st-cell-meta">{t('Turno 0 atual', 'Current Turn 0')}</div>
                      <div className="st-hero-num" style={{ fontSize: 22, marginTop: 4 }}>
                        ~{fmtTokens(gateway.current_eager_turn0_tokens)}
                      </div>
                    </div>
                    <div className="st-strip-cell">
                      <div className="st-cell-meta">{t('Com modo leve', 'With lean mode')}</div>
                      <div className="st-hero-num" style={{ fontSize: 22, marginTop: 4, color: 'var(--eq-green)' }}>
                        ~{fmtTokens(gateway.gateway_meta_tokens)}
                      </div>
                    </div>
                  </div>

                  <div className="st-panel">
                    {gateway.providers.map((p) => (
                      <div key={p.provider} className="st-row">
                        <div style={{ minWidth: 0 }}>
                          <div className="st-row-title">{p.label}</div>
                          <div className="st-row-sub">
                            {p.eager_count} {t('ativas', 'eager')} (~{fmtTokens(p.eager_tokens_est)} tok) · {p.absorbed_count} {t('no modo leve', 'on-demand')}
                          </div>
                        </div>
                        <div style={{ display: 'flex', gap: 6 }}>
                          {p.eager_count > 0 && (
                            <button
                              className="eq-btn primary sm"
                              disabled={busy === `abs_${p.provider}`}
                              onClick={() => handleGatewayAbsorb(p.provider)}
                            >
                              {t('Ativar modo leve', 'Enable lean mode')}
                            </button>
                          )}
                          {p.absorbed_count > 0 && (
                            <button
                              className="eq-btn soft sm"
                              disabled={busy === `rest_${p.provider}`}
                              onClick={() => handleGatewayRestore(p.provider)}
                            >
                              <RotateCcw size={12} /> {t('Restaurar', 'Restore')}
                            </button>
                          )}
                        </div>
                      </div>
                    ))}
                  </div>
                </>
              )}
            </div>
          </div>
        </div>
      )}

      {/* DRAWER 2: Terminal Filter */}
      {drawer === 'filter' && (
        <div className="st-backdrop" onClick={() => setDrawer(null)}>
          <div ref={drawerRef} className="st-drawer" role="dialog" aria-modal="true" aria-label={t('Modo enxuto no terminal', 'Lean terminal mode')} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Modo enxuto no terminal', 'Lean terminal mode')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setDrawer(null)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div className="st-panel-pad">
                <div style={{ fontSize: 13.5, color: 'var(--eq-ink-2)', marginBottom: 12 }}>
                  {t(
                    'Teste qualquer comando (`git status`, `git log -n 15`, `cargo test`) para ver quanto ruído o filtro remove em menos de 5 ms.',
                    'Test any command (`git status`, `git log -n 15`, `cargo test`) to see how much noise the deterministic filter strips.'
                  )}
                </div>
                <form onSubmit={handlePreviewFilter} style={{ display: 'flex', gap: 8 }}>
                  <input
                    className="eq-input mono"
                    value={testCmd}
                    onChange={(e) => setTestCmd(e.target.value)}
                    placeholder="git status"
                  />
                  <button className="eq-btn primary sm" type="submit" disabled={busy === 'filter_preview'}>
                    <Play size={12} /> {t('Testar', 'Test')}
                  </button>
                </form>
              </div>
              {testRes && (
                <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                    <span className="eq-pill green">-{Math.round(testRes.result.reduction_pct)}% {t('de ruído', 'noise')}</span>
                    <span className="eq-pill gray">{testRes.result.raw_chars} → {testRes.result.filtered_chars} chars</span>
                    <span className="eq-pill gray">~{testRes.result.tokens_saved} {t('tokens poupados', 'tokens saved')}</span>
                  </div>
                  <pre className="eq-code-box">{testRes.result.filtered_output}</pre>
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* DRAWER 3: Waterfall X-Ray */}
      {drawer === 'waterfall' && (
        <div className="st-backdrop" onClick={() => setDrawer(null)}>
          <div ref={drawerRef} className="st-drawer" role="dialog" aria-modal="true" aria-label={t('Raio-X de conversas pesadas', 'Heavy conversation X-Ray')} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Raio-X de conversas pesadas', 'Heavy conversation X-Ray')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setDrawer(null)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div className="st-panel">
                {(diet?.obese_sessions ?? []).length === 0 ? (
                  <div className="eq-empty">{t('Nenhuma conversa acima de 120k tokens encontrada.', 'No conversations over 120k tokens found.')}</div>
                ) : (
                  diet!.obese_sessions.slice(0, 8).map((s) => (
                    <div
                      key={`${s.provider}-${s.session_id}`}
                      className="st-row clickable"
                      onClick={() => openWaterfall(s.provider, s.session_id)}
                    >
                      <div style={{ minWidth: 0 }}>
                        <div className="st-row-title">{s.project} · {s.provider}</div>
                        <div className="st-row-sub">
                          {t('Pico', 'Peak')} ~{fmtTokens(s.peak_context_tokens)} tok ·{' '}
                          {s.real_tasks === 1 ? t('1 tarefa', '1 task') : t(`${s.real_tasks} tarefas`, `${s.real_tasks} tasks`)}
                        </div>
                      </div>
                      <button className="eq-btn soft sm">{t('Ver turnos', 'Inspect turns')}</button>
                    </div>
                  ))
                )}
              </div>

              {loadingWf && <div className="eq-empty">{t('Reconstruindo turnos…', 'Reconstructing turns…')}</div>}
              {!loadingWf && waterfall && (
                <div className="st-panel-pad">
                  <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 4 }}>
                    {waterfall.provider} · {t('pico', 'peak')} {fmtTokens(waterfall.peak_context_tokens)}
                  </div>
                  <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginBottom: 12 }}>
                    {formatEnText(waterfall.culprit_summary)}
                  </div>
                  <Suspense fallback={<div className="eq-empty">{t('Carregando gráfico…', 'Loading chart…')}</div>}>
                    <SessionWaterfallChart turns={waterfall.turns} />
                  </Suspense>
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* DRAWER 4: Kaizen + Distiller + Brain Hygiene */}
      {drawer === 'kaizen' && (
        <div className="st-backdrop" onClick={() => setDrawer(null)}>
          <div ref={drawerRef} className="st-drawer" role="dialog" aria-modal="true" aria-label={t('Melhorias & aprendizado contínuo', 'Kaizen & continuous learning')} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Melhorias & aprendizado contínuo', 'Kaizen & continuous learning')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setDrawer(null)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
              {/* Quick Actions */}
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                <button className="eq-btn primary sm" onClick={handleDistill} disabled={busy === 'distill'}>
                  <Sparkles size={12} /> {busy === 'distill' ? t('Analisando…', 'Analyzing…') : t('Extrair regras das minhas correções', 'Extract rules from corrections')}
                </button>
                <button
                  className="eq-btn soft sm"
                  onClick={async () => {
                    const r = await api.kaizenBrainHygiene();
                    onToast(t(`Higiene: ${r.duplicates_removed} duplicata(s), ${r.stale_archived} nota(s) antiga(s).`, `Hygiene: ${r.duplicates_removed} duplicate(s), ${r.stale_archived} stale note(s) archived.`));
                  }}
                >
                  <Trash2 size={12} /> {t('Limpar memória', 'Clean memory')}
                </button>
                <button
                  className="eq-btn soft sm"
                  onClick={async () => {
                    await api.kaizenEvaluate();
                    onToast(t('Experimentos avaliados com dados atuais.', 'Experiments evaluated with live metrics.'));
                    await loadAll();
                  }}
                >
                  {t('Avaliar experimentos', 'Evaluate experiments')}
                </button>
              </div>

              {distill && distill.proposals.length > 0 && (
                <div className="st-panel">
                  {distill.proposals.map((prop, i) => (
                    <div key={i} className="st-row">
                      <div style={{ minWidth: 0 }}>
                        <div className="st-row-title">{prop.title}</div>
                        <div className="st-row-sub">{prop.rule_text}</div>
                      </div>
                      <button
                        className="eq-btn soft sm"
                        onClick={async () => {
                          await api.ruleCreate({ title: prop.title, content: prop.rule_text, scope: 'global' });
                          await api.rulesSync();
                          onToast(t('Regra salva e sincronizada para Claude, Codex e Antigravity.', 'Rule saved and synced across Claude, Codex, and Antigravity.'));
                        }}
                      >
                        {t('Aplicar', 'Apply')}
                      </button>
                    </div>
                  ))}
                </div>
              )}

              {/* New Experiment */}
              <form onSubmit={handleCreateExp} className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                <div className="st-section-label">{t('Novo experimento (Antes × Depois)', 'New experiment (Before × After)')}</div>
                <input className="eq-input" placeholder={t('Título (ex: Comprimir logs antes de ler)', 'Title (e.g. Compress logs before reading)')} value={expTitle} onChange={(e) => setExpTitle(e.target.value)} required />
                <input className="eq-input" placeholder={t('Hipótese (ex: Reduzir tokens/tarefa em 25%)', 'Hypothesis (e.g. Reduce tokens/task by 25%)')} value={expHyp} onChange={(e) => setExpHyp(e.target.value)} required />
                <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                  <button className="eq-btn primary sm" type="submit" disabled={busy === 'exp'}>{t('Registrar baseline', 'Record baseline')}</button>
                </div>
              </form>

              {/* Existing Experiments */}
              {(kaizen?.experiments ?? []).length > 0 && (
                <div className="st-panel">
                  {kaizen!.experiments.map((ex) => (
                    <div key={ex.id} className="st-row">
                      <div style={{ minWidth: 0 }}>
                        <div className="st-row-title">{ex.title}</div>
                        <div className="st-row-sub">
                          Baseline: {fmtTokens(ex.baseline_avg_tokens)} {t('tok/tarefa', 'tok/task')} · {ex.status}
                        </div>
                      </div>
                      {ex.status !== 'reverted' && (
                        <button
                          className="eq-btn soft sm"
                          onClick={async () => {
                            await api.kaizenRevert(ex.id);
                            onToast(t('Experimento revertido.', 'Experiment reverted.'));
                            await loadAll();
                          }}
                        >
                          <RotateCcw size={12} /> {t('Reverter', 'Revert')}
                        </button>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* DRAWER 5: Editorial Insights Report */}
      {drawer === 'report' && (
        <div className="st-backdrop" onClick={() => setDrawer(null)}>
          <div ref={drawerRef} className="st-drawer" role="dialog" aria-modal="true" aria-label={t('Relatório completo da IA local', 'Full local-AI report')} onClick={(e) => e.stopPropagation()}>
            <div className="st-drawer-head">
              <h3 className="st-drawer-title">{t('Relatório completo da IA local', 'Full local-AI report')}</h3>
              <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setDrawer(null)}><X size={14} /></button>
            </div>
            <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                <button
                  className="eq-btn primary sm"
                  disabled={busy === 'gen_ins'}
                  onClick={async () => {
                    setBusy('gen_ins');
                    try {
                      await api.insightsGenerate(days);
                      onToast(t('Novo relatório gerado na GPU local.', 'New report generated on local GPU.'));
                      await loadAll();
                    } finally {
                      setBusy(null);
                    }
                  }}
                >
                  <Sparkles size={12} /> {busy === 'gen_ins' ? t('Gerando…', 'Generating…') : t('Gerar agora na GPU', 'Generate on local GPU')}
                </button>
                {insights?.latest && (
                  <a
                    className="eq-btn soft sm"
                    href="/api/insights/latest/html"
                    target="_blank"
                    rel="noreferrer"
                    style={{ textDecoration: 'none' }}
                  >
                    <ExternalLink size={12} /> {t('Abrir versão HTML', 'Open HTML report')}
                  </a>
                )}
              </div>

              {insights?.latest ? (
                <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
                  <div style={{ fontSize: 16, fontWeight: 600 }}>{formatEnText(insights.latest.narrative.headline)}</div>
                  {insights.latest.narrative.at_a_glance.length > 0 && (
                    <div style={{ fontSize: 13.5, color: 'var(--eq-ink-2)', lineHeight: 1.55 }}>
                      {insights.latest.narrative.at_a_glance.map(formatEnText).join(' · ')}
                    </div>
                  )}
                  {insights.latest.narrative.friction_patterns.length > 0 && (
                    <div>
                      <div className="st-section-label" style={{ marginBottom: 6 }}>{t('Principais gargalos', 'Top bottlenecks')}</div>
                      {insights.latest.narrative.friction_patterns.slice(0, 4).map((fp, idx) => (
                        <div key={idx} style={{ fontSize: 13, marginBottom: 6 }}>
                          <strong>{formatEnText(fp.title)}:</strong> <span style={{ color: 'var(--eq-ink-2)' }}>{formatEnText(fp.detail)}</span>
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              ) : (
                <div className="eq-empty">{t('Clique em "Gerar agora na GPU" para criar seu primeiro relatório.', 'Click "Generate on local GPU" to create your first report.')}</div>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
