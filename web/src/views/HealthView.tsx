import { lazy, Suspense, useEffect, useMemo, useRef, useState } from 'react';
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
  AdaptiveDashboard,
  AgoraSnapshot,
  api,
  BenchmarkReport,
  ContextDietAudit,
  DistillCorrectionsResponse,
  EconomicsReport,
  FilterExecution,
  FilterStats,
  fmtMoney,
  fmtTokens,
  GatewayOverview,
  InsightsOverviewPayload,
  KaizenDashboard,
  LiveTopologySnapshot,
  SessionWaterfallReport,
  SetupStatus,
} from '../api';
import type { ShowToastFn } from '../App';
import { fetchCached, getCached } from '../cache';
import { Overlay } from '../components/Overlay';
import { useLocale } from '../i18n';
import { nextAi, providerName, savedUsd } from '../selectors';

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
  onToast: ShowToastFn;
}

function readDisclosurePref(key: string, fallback = false): boolean {
  try {
    const v = window.localStorage.getItem(key);
    if (v === '1') return true;
    if (v === '0') return false;
  } catch {
    // ignore storage failures
  }
  return fallback;
}

function writeDisclosurePref(key: string, open: boolean) {
  try {
    window.localStorage.setItem(key, open ? '1' : '0');
  } catch {
    // ignore storage failures
  }
}

function mapResetWeekday(labelPt: string | undefined, en: boolean): string {
  const raw = (labelPt || '').trim().toLowerCase();
  if (raw.startsWith('seg')) return en ? 'Monday' : 'segunda';
  if (raw.startsWith('ter')) return en ? 'Tuesday' : 'terça';
  if (raw.startsWith('qua')) return en ? 'Wednesday' : 'quarta';
  if (raw.startsWith('qui')) return en ? 'Thursday' : 'quinta';
  if (raw.startsWith('sex')) return en ? 'Friday' : 'sexta';
  if (raw.startsWith('sáb') || raw.startsWith('sab')) return en ? 'Saturday' : 'sábado';
  if (raw.startsWith('dom')) return en ? 'Sunday' : 'domingo';
  return labelPt || (en ? 'this week' : 'esta semana');
}

function mapDataSourceWord(src: string | undefined, en: boolean): string {
  if (src === 'live_telemetry') return en ? 'measured' : 'medido';
  if (src === 'mcp_report' || src === 'user_calibrated') return en ? 'reported' : 'informado';
  return en ? 'estimate' : 'estimativa';
}

export function HealthView({
  refreshTick,
  requestedDrawer,
  onClearRequestedDrawer,
  onToast,
}: Props) {
  const { t, tn, locale } = useLocale();
  const isEn = locale === 'en';
  const numLocale = isEn ? 'en-US' : 'pt-BR';

  const [days, setDays] = useState<7 | 30>(30);
  const [healthMode, setHealthMode] = useState<'quality' | 'costs' | 'limits'>('quality');
  const [chartTab, setChartTab] = useState<'weekly' | 'quadrant' | 'daily'>('weekly');
  const userPickedChartRef = useRef(false);
  const [drawer, setDrawer] = useState<HealthDrawer>(null);

  // Persisted disclosure preferences (closed by default so every tab fits ~1 calm screen!)
  const [trendsOpen, setTrendsOpen] = useState<boolean>(() => readDisclosurePref('eqx:disc:trends', false));
  const [costsFullOpen, setCostsFullOpen] = useState<boolean>(() => readDisclosurePref('eqx:disc:costs', false));
  const [limitsAdvOpen, setLimitsAdvOpen] = useState<boolean>(() => readDisclosurePref('eqx:disc:limits', false));

  const [bench, setBench] = useState<BenchmarkReport | null>(() => getCached(`benchmarks:${30}`));
  const [diet, setDiet] = useState<ContextDietAudit | null>(() => getCached('context_diet'));
  const [gateway, setGateway] = useState<GatewayOverview | null>(() => getCached('gateway'));
  const [filterStats, setFilterStats] = useState<FilterStats | null>(() => getCached('filter_stats'));
  const [kaizen, setKaizen] = useState<KaizenDashboard | null>(() => getCached('kaizen'));
  const [insights, setInsights] = useState<InsightsOverviewPayload | null>(() => getCached('insights'));
  const [economics, setEconomics] = useState<EconomicsReport | null>(() => getCached(`economics:${30}`));
  const [adaptive, setAdaptive] = useState<AdaptiveDashboard | null>(() => getCached('adaptive'));
  const [topology, setTopology] = useState<LiveTopologySnapshot | null>(() => getCached('topology'));
  const [setup] = useState<SetupStatus | null>(() => getCached('setup:status'));
  const [agora] = useState<AgoraSnapshot | null>(() => getCached('agora'));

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
        setHealthMode('costs');
        setCostsFullOpen(true);
        setDrawer(null);
      } else if (requestedDrawer === 'adaptive') {
        setHealthMode('limits');
        setDrawer(null);
      } else {
        setHealthMode('quality');
        setDrawer(requestedDrawer);
      }
      onClearRequestedDrawer();
    }
  }, [requestedDrawer, onClearRequestedDrawer]);

  const loadGenRef = useRef(0);

  useEffect(() => {
    if (userPickedChartRef.current) return;
    const hasWeeks = (kaizen?.weekly_trend?.length ?? 0) > 0;
    const hasDaily = (bench?.daily_series?.length ?? 0) > 0;
    const hasQuad = (bench?.quadrant_points?.length ?? 0) > 0;
    if (chartTab === 'weekly' && !hasWeeks) {
      if (hasDaily) setChartTab('daily');
      else if (hasQuad) setChartTab('quadrant');
    }
  }, [kaizen, bench, chartTab]);

  function formatEnText(raw: string): string {
    if (!isEn) return raw;
    return raw
      .replace(
        /Maior salto no Turno #(\d+) \(([^)]+)\), elevando o contexto para ([^.]+)\.?/gi,
        'Largest jump on Turn #$1 ($2), pushing context to $3.'
      )
      .replace(/lidera em qualidade/gi, 'leads in quality')
      .replace(/tarefas reais/gi, 'real tasks')
      .replace(/sessão\(ões\) obesa\(s\)/gi, 'long sessions')
      .replace(/Loops de erro recorrentes/gi, 'Recurring error loops')
      .replace(/Contexto acima de/gi, 'Context above')
      .replace(/tokens poupados/gi, 'tokens saved')
      .replace(/por tarefa/gi, 'per task')
      .replace(/em média/gi, 'on average')
      .replace(/nos últimos/gi, 'over the last')
      .replace(/dias/gi, 'days');
  }

  async function loadAll(force = false) {
    const gen = ++loadGenRef.current;
    if (healthMode === 'quality') {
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
    } else if (healthMode === 'costs') {
      const cachedE = getCached<EconomicsReport>(`economics:${days}`);
      if (cachedE) setEconomics(cachedE);
      const [e, a] = await Promise.all([
        fetchCached(`economics:${days}`, () => api.economics(days), { maxAgeMs: 45_000, force }).catch(() => null),
        fetchCached('adaptive', () => api.adaptiveDashboard(), { maxAgeMs: 45_000, force }).catch(() => null),
      ]);
      if (loadGenRef.current !== gen) return;
      if (e) setEconomics(e);
      if (a) setAdaptive(a);
    } else if (healthMode === 'limits') {
      const [a, topo] = await Promise.all([
        fetchCached('adaptive', () => api.adaptiveDashboard(), { maxAgeMs: 45_000, force }).catch(() => null),
        fetchCached('topology', () => api.orchestratorTopology(), { maxAgeMs: 20_000, force }).catch(() => null),
      ]);
      if (loadGenRef.current !== gen) return;
      if (a) setAdaptive(a);
      if (topo) setTopology(topo);
    }
  }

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
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [days, refreshTick, healthMode]);

  async function openWaterfall(provider: string, sessionId: string) {
    setDrawer('waterfall');
    setLoadingWf(true);
    try {
      const wf = await api.sessionWaterfall(provider, sessionId);
      setWaterfall(wf);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao abrir conversa.', 'Failed to open conversation.'));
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
      onToast(
        next
          ? t('Terminal mais enxuto ativado.', 'Quieter terminal output enabled.')
          : t('Terminal mais enxuto pausado.', 'Quieter terminal output paused.')
      );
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
      onToast(
        r.message ||
          t(
            'Ferramentas movidas para carregamento sob demanda (backup salvo).',
            'Tools moved to on-demand loading (backup saved).'
          )
      );
      const freshGw = await fetchCached('gateway', () => api.mcpGateway(), { force: true }).catch(() => null);
      if (freshGw) setGateway(freshGw);
      await loadAll(true);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao ativar carregamento sob demanda.', 'Failed to enable on-demand loading.'));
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
          `${tn(r.proposals.length, ['sugestão extraída', 'sugestões extraídas'], ['suggestion extracted', 'suggestions extracted'])} das suas conversas.`,
          `${tn(r.proposals.length, ['sugestão extraída', 'sugestões extraídas'], ['suggestion extracted', 'suggestions extracted'])} from your conversations.`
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
      onToast(
        t(
          'Experimento iniciado — o Equinox vai comparar Antes × Depois.',
          'Experiment started — Equinox will compare Before × After.'
        )
      );
      await loadAll();
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao criar experimento.', 'Failed to create experiment.'));
    } finally {
      setBusy(null);
    }
  }

  const avgQuality = bench ? Math.round(bench.summary.ecosystem_quality_score) : 0;
  const totalTasks = bench?.summary.total_tasks ?? 0;
  const totalTasksFmt = totalTasks.toLocaleString(numLocale);
  const avgTokTask = bench ? Math.round(bench.summary.avg_tokens_per_task) : 0;
  const totalSaved = bench ? bench.summary.total_tokens_saved : 0;
  const obeseCount = diet?.obese_sessions.length ?? 0;

  // Reconciled savings & shared next-AI selector (100% consistent with Now & Savings drawer!)
  const reconciled = useMemo(() => savedUsd(economics, adaptive), [economics, adaptive]);
  const nextRec = useMemo(() => nextAi(topology, setup, agora, adaptive), [topology, setup, agora, adaptive]);
  const cur = (economics?.currency === 'BRL' ? 'BRL' : 'USD') as 'USD' | 'BRL';
  const fx = economics?.usd_to_brl ?? 5.8;

  // Weekly quota rows for Limits tab (uses adaptive.weekly_coordinator when loaded, falls back to topology)
  const weeklyBars = useMemo(() => {
    const coord = adaptive?.weekly_coordinator?.providers;
    if (coord && coord.length > 0) {
      return coord.map((p) => ({
        provider: p.provider,
        name: providerName(p.provider, locale),
        pct: Math.min(100, Math.max(0, Math.round(p.weekly_used_pct))),
        resetDay: mapResetWeekday(p.reset_day_label_pt, isEn),
        sourceWord: mapDataSourceWord(p.data_source, isEn),
      }));
    }
    return (topology?.providers ?? [])
      .filter((p) => p.provider === 'claude' || p.provider === 'codex' || p.provider === 'gemini')
      .map((p) => ({
        provider: p.provider,
        name: providerName(p.provider, locale),
        pct: Math.min(100, Math.max(0, Math.round(p.weekly_used_pct ?? 0))),
        resetDay: mapResetWeekday(p.reset_day_label_pt, isEn),
        sourceWord: isEn ? 'estimate' : 'estimativa',
      }));
  }, [adaptive, topology, locale, isEn]);

  const nextSourceWord = useMemo(() => {
    const match = adaptive?.weekly_coordinator?.providers.find((p) => p.provider === nextRec.provider);
    if (match) return mapDataSourceWord(match.data_source, isEn);
    return isEn ? 'estimate' : 'estimativa';
  }, [adaptive, nextRec.provider, isEn]);

  return (
    <div>
      {/* Calm Header: Title + 1 unified subtitle + 7d/30d toggle only */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">{t('Saúde', 'Health')}</h1>
          <p className="st-sub">
            {t(
              'O trabalho está bom, quanto custa e quão perto você está dos limites.',
              'Is the work good, what does it cost, and how close are you to your limits.'
            )}
          </p>
        </div>
        {healthMode !== 'limits' && (
          <div className="eq-seg" role="group" aria-label={t('Período', 'Time range')}>
            <button
              type="button"
              className={`eq-seg-btn ${days === 7 ? 'active' : ''}`}
              onClick={() => setDays(7)}
            >
              {t('7 dias', '7 days')}
            </button>
            <button
              type="button"
              className={`eq-seg-btn ${days === 30 ? 'active' : ''}`}
              onClick={() => setDays(30)}
            >
              {t('30 dias', '30 days')}
            </button>
          </div>
        )}
      </div>

      {/* Tabs below title (matching Flow): Quality · Costs · Limits */}
      <div style={{ marginBottom: 20 }}>
        <div className="eq-seg" role="tablist" aria-label={t('Seções de Saúde', 'Health sections')}>
          <button
            type="button"
            role="tab"
            aria-selected={healthMode === 'quality'}
            className={`eq-seg-btn ${healthMode === 'quality' ? 'active' : ''}`}
            onClick={() => setHealthMode('quality')}
          >
            {t('Qualidade', 'Quality')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={healthMode === 'costs'}
            className={`eq-seg-btn ${healthMode === 'costs' ? 'active' : ''}`}
            onClick={() => setHealthMode('costs')}
          >
            {t('Custos', 'Costs')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={healthMode === 'limits'}
            className={`eq-seg-btn ${healthMode === 'limits' ? 'active' : ''}`}
            onClick={() => setHealthMode('limits')}
          >
            {t('Limites', 'Limits')}
          </button>
        </div>
      </div>

      {/* TAB 1: QUALITY */}
      {healthMode === 'quality' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 20 }}>
          {/* Lead Sentence */}
          <p style={{ margin: 0, fontSize: 14, color: 'var(--eq-ink-2)', lineHeight: 1.5 }}>
            {totalTasks > 0
              ? t(
                  `Suas IAs tiraram ${avgQuality} de 100 em ${totalTasksFmt} tarefas nos últimos ${days} dias.`,
                  `Your AIs scored ${avgQuality} out of 100 across ${totalTasksFmt} tasks in the last ${days} days.`
                )
              : t(
                  `Ainda medindo a qualidade nos últimos ${days} dias.`,
                  `Still measuring work quality over the last ${days} days.`
                )}
          </p>

          {/* 3 Clean KPI Cells (zero duplicate pills) */}
          <div className="st-strip" style={{ marginBottom: 0 }}>
            <div className="st-strip-cell">
              <div className="st-cell-top">
                <span className="st-cell-name">{t('Qualidade do trabalho', 'Work quality')}</span>
              </div>
              <div className="st-hero-num" style={{ fontSize: 28 }}>
                {avgQuality}
                <span style={{ fontSize: 16, fontWeight: 500, color: 'var(--eq-ink-3)' }}>/100</span>
              </div>
              <div className="st-cell-foot" style={{ marginTop: 4 }}>
                <span>
                  {totalTasksFmt} {t('tarefas medidas', 'tasks measured')}
                </span>
              </div>
            </div>

            <div className="st-strip-cell">
              <div className="st-cell-top">
                <span className="st-cell-name">{t('Tamanho típico de uma tarefa', 'Typical task size')}</span>
              </div>
              <div className="st-hero-num" style={{ fontSize: 28 }}>
                {fmtTokens(avgTokTask)}{' '}
                <span style={{ fontSize: 14, fontWeight: 500, color: 'var(--eq-ink-3)' }}>tokens</span>
              </div>
              <div className="st-cell-foot" style={{ marginTop: 4 }}>
                <span>{t('Menor é mais barato', 'Smaller is cheaper')}</span>
              </div>
            </div>

            <div className="st-strip-cell">
              <div className="st-cell-top">
                <span className="st-cell-name">{t('Tokens poupados', 'Tokens saved')}</span>
              </div>
              <div className="st-hero-num" style={{ fontSize: 28 }}>
                {fmtTokens(totalSaved)}
              </div>
              <div className="st-cell-foot" style={{ marginTop: 4 }}>
                <button
                  type="button"
                  onClick={() => setHealthMode('costs')}
                  style={{
                    background: 'none',
                    border: 0,
                    padding: 0,
                    color: 'var(--eq-blue)',
                    font: 'inherit',
                    fontSize: 12,
                    fontWeight: 500,
                    cursor: 'pointer',
                  }}
                >
                  {t('Ver em dinheiro →', 'See it in money →')}
                </button>
              </div>
            </div>
          </div>

          {/* Chart inside closed "Trends" disclosure (260px height cap, remembers state) */}
          <details
            className="eq-more"
            open={trendsOpen}
            onToggle={(e) => {
              const next = (e.currentTarget as HTMLDetailsElement).open;
              setTrendsOpen(next);
              writeDisclosurePref('eqx:disc:trends', next);
            }}
          >
            <summary>{t('Tendências', 'Trends')}</summary>
            <div className="eq-more-body">
              <div
                style={{
                  display: 'flex',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  gap: 12,
                  marginBottom: 14,
                  flexWrap: 'wrap',
                }}
              >
                <div style={{ fontSize: 14, fontWeight: 600 }}>
                  {chartTab === 'weekly'
                    ? t('Evolução semanal', 'Weekly trend')
                    : chartTab === 'quadrant'
                      ? t('Qualidade × tamanho', 'Quality × size')
                      : t('Ritmo diário', 'Daily pace')}
                </div>
                <div className="eq-seg">
                  <button
                    type="button"
                    className={`eq-seg-btn ${chartTab === 'weekly' ? 'active' : ''}`}
                    onClick={() => {
                      userPickedChartRef.current = true;
                      setChartTab('weekly');
                    }}
                  >
                    {t('Semanal', 'Weekly')}
                  </button>
                  <button
                    type="button"
                    className={`eq-seg-btn ${chartTab === 'quadrant' ? 'active' : ''}`}
                    onClick={() => {
                      userPickedChartRef.current = true;
                      setChartTab('quadrant');
                    }}
                  >
                    {t('Qualidade × Tamanho', 'Quality × Size')}
                  </button>
                  <button
                    type="button"
                    className={`eq-seg-btn ${chartTab === 'daily' ? 'active' : ''}`}
                    onClick={() => {
                      userPickedChartRef.current = true;
                      setChartTab('daily');
                    }}
                  >
                    {t('Diário', 'Daily')}
                  </button>
                </div>
              </div>
              <div className="eq-chart-wrap">
                <Suspense fallback={<div className="eq-empty">{t('Carregando gráfico…', 'Loading chart…')}</div>}>
                  {chartTab === 'weekly' && <KaizenWeeklyChart weeks={kaizen?.weekly_trend ?? []} />}
                  {chartTab === 'quadrant' && <QuadrantScatterChart points={bench?.quadrant_points ?? []} />}
                  {chartTab === 'daily' && <DailyTrendChart series={bench?.daily_series ?? []} />}
                </Suspense>
              </div>
            </div>
          </details>

          {/* Group 1: Ways to improve */}
          <section>
            <div className="st-section-head">
              <span className="st-section-label">{t('Como melhorar', 'Ways to improve')}</span>
            </div>
            <div className="st-panel">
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
                  <div className="st-row-icon">
                    <Layers size={15} aria-hidden="true" />
                  </div>
                  <div>
                    <div className="st-row-title">
                      {t('Carregar ferramentas só quando precisar', 'Load tools only when needed')}
                    </div>
                    <div className="st-row-sub">
                      {gateway && gateway.total_servers > 0
                        ? t(
                            `Suas IAs carregam ${gateway.total_servers} ferramentas em cada conversa. Carregar sob demanda barateia cada mensagem.`,
                            `Your AIs carry ${gateway.total_servers} tools into every conversation. Loading them on demand makes each message cheaper.`
                          )
                        : t(
                            'Carrega ferramentas sob demanda para deixar cada mensagem mais barata.',
                            'Loads external tools on demand to make every message cheaper.'
                          )}
                    </div>
                  </div>
                </div>
                <div className="st-row-right">
                  {gateway && gateway.potential_additional_savings > 1000 && (
                    <span className="eq-pill green">−{fmtTokens(gateway.potential_additional_savings)}</span>
                  )}
                  <ChevronRight size={15} color="var(--eq-ink-4)" aria-hidden="true" />
                </div>
              </div>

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
                  <div className="st-row-icon">
                    <Terminal size={15} aria-hidden="true" />
                  </div>
                  <div>
                    <div className="st-row-title">{t('Terminal mais enxuto', 'Quieter terminal output')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Remove ruído repetido de testes e git antes das suas IAs lerem.',
                        'Removes repeated test and git noise before your AIs read it.'
                      )}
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
                    aria-label={t('Alternar terminal mais enxuto', 'Toggle quieter terminal output')}
                  />
                  <ChevronRight size={15} color="var(--eq-ink-4)" aria-hidden="true" onClick={() => setDrawer('filter')} />
                </div>
              </div>
            </div>
          </section>

          {/* Group 2: Dig deeper */}
          <section>
            <div className="st-section-head">
              <span className="st-section-label">{t('Ver em detalhe', 'Dig deeper')}</span>
            </div>
            <div className="st-panel">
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
                  <div className="st-row-icon">
                    <Activity size={15} aria-hidden="true" />
                  </div>
                  <div>
                    <div className="st-row-title">{t('Conversas longas', 'Long conversations')}</div>
                    <div className="st-row-sub">
                      {obeseCount > 0
                        ? t(
                            `${tn(obeseCount, ['conversa ficou longa demais', 'conversas ficaram longas demais'], ['conversation got too long', 'conversations got too long'])}. Veja onde cresceram.`,
                            `${tn(obeseCount, ['conversa ficou longa demais', 'conversas ficaram longas demais'], ['conversation got too long', 'conversations got too long'])}. See where they grew.`
                          )
                        : t(
                            'Nenhuma conversa cresceu demais nos últimos dias.',
                            'No conversations grew too long in the last few days.'
                          )}
                    </div>
                  </div>
                </div>
                <div className="st-row-right">
                  {obeseCount > 0 && <span className="eq-pill amber">{obeseCount}</span>}
                  <ChevronRight size={15} color="var(--eq-ink-4)" aria-hidden="true" />
                </div>
              </div>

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
                  <div className="st-row-icon">
                    <FlaskConical size={15} aria-hidden="true" />
                  </div>
                  <div>
                    <div className="st-row-title">{t('Lições aprendidas', 'Lessons learned')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Transforma suas correções em regras que todas as IAs seguem.',
                        'Turns your corrections into rules every AI follows.'
                      )}
                    </div>
                  </div>
                </div>
                <div className="st-row-right">
                  <ChevronRight size={15} color="var(--eq-ink-4)" aria-hidden="true" />
                </div>
              </div>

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
                  <div className="st-row-icon">
                    <FileSpreadsheet size={15} aria-hidden="true" />
                  </div>
                  <div>
                    <div className="st-row-title">{t('Relatório do mês', 'Monthly report')}</div>
                    <div className="st-row-sub">
                      {t(
                        'Um resumo escrito, gerado na sua própria GPU.',
                        'A written summary, made on your own GPU.'
                      )}
                    </div>
                  </div>
                </div>
                <div className="st-row-right">
                  <ChevronRight size={15} color="var(--eq-ink-4)" aria-hidden="true" />
                </div>
              </div>
            </div>
          </section>
        </div>
      )}

      {/* TAB 2: COSTS (Reconciled 3-sentence summary + Full breakdown disclosure wrapping EconomicsPanel unchanged) */}
      {healthMode === 'costs' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 18 }}>
          <div className="st-panel">
            <div className="st-row" style={{ alignItems: 'baseline', justifyContent: 'space-between' }}>
              <div>
                <div className="st-cell-name">
                  {t(`Economizado nos últimos ${days} dias`, `Saved in the last ${days} days`)}
                </div>
                <div
                  className="st-hero-num"
                  style={{
                    fontSize: 28,
                    marginTop: 4,
                    color: reconciled.totalSavedUsd > 0 ? 'var(--eq-ok)' : 'var(--eq-ink-1)',
                  }}
                >
                  {fmtMoney(reconciled.totalSavedUsd, cur, fx)}
                </div>
              </div>
              <span style={{ fontSize: 11, color: 'var(--eq-ink-4)' }}>{t('estimativa', 'estimate')}</span>
            </div>
            <div className="st-row">
              <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                {t('Pequenas tarefas feitas na sua GPU', 'Small jobs done on your own GPU')}
              </span>
              <span className="mono" style={{ fontSize: 13, fontWeight: 500 }}>
                {fmtMoney(reconciled.localGrossUsd, cur, fx)}
              </span>
            </div>
            <div className="st-row">
              <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                {t('Menos ruído enviado às suas IAs', 'Less noise sent to your AIs')}
              </span>
              <span className="mono" style={{ fontSize: 13, fontWeight: 500 }}>
                {fmtMoney(reconciled.cliFilterUsd, cur, fx)}
              </span>
            </div>
            {reconciled.reviewReworkUsd > 0 && (
              <div className="st-row">
                <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                  {t('Revisão e retrabalho descontados', 'Review and rework deducted')}
                </span>
                <span className="mono" style={{ fontSize: 13, color: 'var(--eq-ink-3)' }}>
                  −{fmtMoney(reconciled.reviewReworkUsd, cur, fx)}
                </span>
              </div>
            )}
            <div className="st-row">
              <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                {t('Energia que sua GPU gastou', 'Electricity your GPU used')}
              </span>
              <span className="mono" style={{ fontSize: 13, color: 'var(--eq-ink-3)' }}>
                −{fmtMoney(reconciled.powerUsd, cur, fx)}
              </span>
            </div>
            {economics && (
              <div className="st-row" style={{ background: 'var(--eq-canvas)' }}>
                <span style={{ fontSize: 13, color: 'var(--eq-ink-2)', lineHeight: 1.5 }}>
                  {t(
                    `Seus planos custam ${fmtMoney(economics.monthly_subscriptions_usd, cur, fx, { decimals: 0 })} por mês. A preço de API, o trabalho deste período custaria ${fmtMoney(economics.api_equivalent_usd, cur, fx, { decimals: 0 })}, cerca de ${economics.roi_multiplier.toFixed(1)}× mais.`,
                    `Your plans cost ${fmtMoney(economics.monthly_subscriptions_usd, cur, fx, { decimals: 0 })} a month. At API prices this period's work would cost ${fmtMoney(economics.api_equivalent_usd, cur, fx, { decimals: 0 })}, about ${economics.roi_multiplier.toFixed(1)}× more.`
                  )}
                </span>
              </div>
            )}
          </div>

          <details
            className="eq-more"
            open={costsFullOpen}
            onToggle={(e) => {
              const next = (e.currentTarget as HTMLDetailsElement).open;
              setCostsFullOpen(next);
              writeDisclosurePref('eqx:disc:costs', next);
            }}
          >
            <summary>{t('Detalhamento completo', 'Full breakdown')}</summary>
            <div className="eq-more-body">
              <Suspense
                fallback={<div className="eq-empty">{t('Carregando detalhamento de custos…', 'Loading full cost breakdown…')}</div>}
              >
                <EconomicsPanel
                  days={days}
                  refreshTick={refreshTick}
                  onOpenGateway={() => setDrawer('gateway')}
                  onOpenAdaptive={() => setHealthMode('limits')}
                  onToast={onToast}
                />
              </Suspense>
            </div>
          </details>
        </div>
      )}

      {/* TAB 3: LIMITS (Same nextAi() sentence + 3 clean bars with data_source + Advanced disclosure wrapping AdaptivePanel unchanged) */}
      {healthMode === 'limits' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 18 }}>
          <p style={{ margin: 0, fontSize: 15, fontWeight: 500, color: 'var(--eq-ink-1)', lineHeight: 1.45 }}>
            {t(
              `Use ${nextRec.name} agora. É quem tem mais folga nesta semana (${nextSourceWord}).`,
              `Use ${nextRec.name} next. It has the most room this week (${nextSourceWord}).`
            )}
          </p>

          <div className="st-panel">
            {weeklyBars.length === 0 ? (
              <div className="eq-empty">{t('Calculando cotas semanais…', 'Calculating weekly limits…')}</div>
            ) : (
              weeklyBars.map((bar) => {
                const fillColor =
                  bar.pct >= 100 ? 'var(--eq-fail)' : bar.pct >= 80 ? 'var(--eq-need)' : 'var(--eq-ink-2)';
                return (
                  <div
                    key={bar.provider}
                    className="st-row"
                    style={{ flexDirection: 'column', alignItems: 'stretch', gap: 8 }}
                  >
                    <div style={{ display: 'flex', alignItems: 'baseline', justifyContent: 'space-between', gap: 10 }}>
                      <span style={{ fontSize: 14, fontWeight: 600 }}>{bar.name}</span>
                      <span style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', fontVariantNumeric: 'tabular-nums' }}>
                        {t(
                          `${bar.pct}% da semana usado · renova ${bar.resetDay} · ${bar.sourceWord}`,
                          `${bar.pct}% of this week used · resets ${bar.resetDay} · ${bar.sourceWord}`
                        )}
                      </span>
                    </div>
                    <div
                      style={{
                        height: 6,
                        borderRadius: 999,
                        background: 'var(--eq-subtle)',
                        overflow: 'hidden',
                      }}
                      aria-hidden="true"
                    >
                      <div
                        style={{
                          width: `${bar.pct}%`,
                          height: '100%',
                          borderRadius: 999,
                          background: fillColor,
                          transition: 'width 0.25s ease',
                        }}
                      />
                    </div>
                  </div>
                );
              })
            )}
          </div>

          <details
            className="eq-more"
            open={limitsAdvOpen}
            onToggle={(e) => {
              const next = (e.currentTarget as HTMLDetailsElement).open;
              setLimitsAdvOpen(next);
              writeDisclosurePref('eqx:disc:limits', next);
            }}
          >
            <summary>{t('Avançado', 'Advanced')}</summary>
            <div className="eq-more-body">
              <Suspense
                fallback={<div className="eq-empty">{t('Carregando ajustes avançados…', 'Loading advanced controls…')}</div>}
              >
                <AdaptivePanel refreshTick={refreshTick} onToast={onToast} />
              </Suspense>
            </div>
          </details>
        </div>
      )}

      {/* =========================================================
          SLIDE-OVER DRAWERS (Progressive Disclosure — 1 at a time)
          ========================================================= */}

      {/* DRAWER 1: On-Demand Tools (Gateway) */}
      <Overlay
        open={drawer === 'gateway'}
        onClose={() => setDrawer(null)}
        variant="drawer"
        ariaLabel={t('Carregar ferramentas só quando precisar', 'Load tools only when needed')}
      >
        <div className="st-drawer-head">
          <div>
            <h3 className="st-drawer-title">
              {t('Carregar ferramentas só quando precisar', 'Load tools only when needed')}
            </h3>
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
              {t(
                'Substitui dezenas de ferramentas carregadas em toda conversa por buscas sob demanda (com backup automático).',
                'Replaces dozens of always-loaded tools with on-demand lookups (with automatic backup).'
              )}
            </div>
          </div>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setDrawer(null)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          {gateway && (
            <>
              <div className="st-strip" style={{ marginBottom: 0 }}>
                <div className="st-strip-cell">
                  <div className="st-cell-meta">{t('Custo atual por conversa', 'Current overhead per chat')}</div>
                  <div className="st-hero-num" style={{ fontSize: 22, marginTop: 4 }}>
                    ~{fmtTokens(gateway.current_eager_turn0_tokens)}
                  </div>
                </div>
                <div className="st-strip-cell">
                  <div className="st-cell-meta">{t('Com carregamento sob demanda', 'With on-demand loading')}</div>
                  <div className="st-hero-num" style={{ fontSize: 22, marginTop: 4, color: 'var(--eq-green)' }}>
                    ~{fmtTokens(gateway.gateway_meta_tokens)}
                  </div>
                </div>
              </div>

              <div className="st-panel">
                {gateway.providers.map((p) => (
                  <div key={p.provider} className="st-row">
                    <div style={{ minWidth: 0 }}>
                      <div className="st-row-title">{providerName(p.provider, locale)}</div>
                      <div className="st-row-sub">
                        {tn(p.eager_count, ['ativa', 'ativas'], ['eager', 'eager'])} (~{fmtTokens(p.eager_tokens_est)} tok) ·{' '}
                        {p.absorbed_count} {t('sob demanda', 'on-demand')}
                      </div>
                    </div>
                    <div style={{ display: 'flex', gap: 6 }}>
                      {p.eager_count > 0 && (
                        <button
                          type="button"
                          className="eq-btn primary sm"
                          disabled={busy === `abs_${p.provider}`}
                          onClick={() => handleGatewayAbsorb(p.provider)}
                        >
                          {t('Ativar', 'Turn on')}
                        </button>
                      )}
                      {p.absorbed_count > 0 && (
                        <button
                          type="button"
                          className="eq-btn soft sm"
                          disabled={busy === `rest_${p.provider}`}
                          onClick={() => handleGatewayRestore(p.provider)}
                        >
                          <RotateCcw size={12} aria-hidden="true" /> {t('Restaurar', 'Restore')}
                        </button>
                      )}
                    </div>
                  </div>
                ))}
              </div>
            </>
          )}
        </div>
      </Overlay>

      {/* DRAWER 2: Terminal Filter */}
      <Overlay
        open={drawer === 'filter'}
        onClose={() => setDrawer(null)}
        variant="drawer"
        ariaLabel={t('Terminal mais enxuto', 'Quieter terminal output')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Terminal mais enxuto', 'Quieter terminal output')}</h3>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setDrawer(null)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div className="st-panel-pad">
            <div style={{ fontSize: 13.5, color: 'var(--eq-ink-2)', marginBottom: 12 }}>
              {t(
                'Teste qualquer comando (`git status`, `git log -n 15`, `cargo test`) para ver quanto ruído o filtro remove.',
                'Test any command (`git status`, `git log -n 15`, `cargo test`) to see how much noise is stripped.'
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
                <Play size={12} aria-hidden="true" /> {t('Testar', 'Test')}
              </button>
            </form>
          </div>
          {testRes && (
            <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                <span className="eq-pill green">
                  −{Math.round(testRes.result.reduction_pct)}% {t('de ruído', 'noise')}
                </span>
                <span className="eq-pill gray">
                  {testRes.result.raw_chars} → {testRes.result.filtered_chars} chars
                </span>
                <span className="eq-pill gray">
                  ~{testRes.result.tokens_saved} {t('tokens poupados', 'tokens saved')}
                </span>
              </div>
              <pre className="eq-code-box">{testRes.result.filtered_output}</pre>
            </div>
          )}
        </div>
      </Overlay>

      {/* DRAWER 3: Long Conversations */}
      <Overlay
        open={drawer === 'waterfall'}
        onClose={() => setDrawer(null)}
        variant="drawer"
        ariaLabel={t('Conversas longas', 'Long conversations')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Conversas longas', 'Long conversations')}</h3>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setDrawer(null)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div className="st-panel">
            {(diet?.obese_sessions ?? []).length === 0 ? (
              <div className="eq-empty">
                {t('Nenhuma conversa acima de 120k tokens encontrada.', 'No conversations over 120k tokens found.')}
              </div>
            ) : (
              diet!.obese_sessions.slice(0, 8).map((s) => (
                <div
                  key={`${s.provider}-${s.session_id}`}
                  className="st-row clickable"
                  role="button"
                  tabIndex={0}
                  onClick={() => openWaterfall(s.provider, s.session_id)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault();
                      openWaterfall(s.provider, s.session_id);
                    }
                  }}
                >
                  <div style={{ minWidth: 0 }}>
                    <div className="st-row-title">
                      {s.project} · {providerName(s.provider, locale)}
                    </div>
                    <div className="st-row-sub">
                      {t('Pico', 'Peak')} ~{fmtTokens(s.peak_context_tokens)} tok ·{' '}
                      {tn(s.real_tasks, ['tarefa', 'tarefas'], ['task', 'tasks'])}
                    </div>
                  </div>
                  <button type="button" className="eq-btn soft sm">
                    {t('Ver turnos', 'Inspect turns')}
                  </button>
                </div>
              ))
            )}
          </div>

          {loadingWf && <div className="eq-empty">{t('Reconstruindo turnos…', 'Reconstructing turns…')}</div>}
          {!loadingWf && waterfall && (
            <div className="st-panel-pad">
              <div style={{ fontSize: 13.5, fontWeight: 600, marginBottom: 4 }}>
                {providerName(waterfall.provider, locale)} · {t('pico', 'peak')} {fmtTokens(waterfall.peak_context_tokens)}
              </div>
              <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginBottom: 12 }}>
                {formatEnText(waterfall.culprit_summary)}
              </div>
              <div className="eq-chart-wrap">
                <Suspense fallback={<div className="eq-empty">{t('Carregando gráfico…', 'Loading chart…')}</div>}>
                  <SessionWaterfallChart turns={waterfall.turns} />
                </Suspense>
              </div>
            </div>
          )}
        </div>
      </Overlay>

      {/* DRAWER 4: Lessons Learned (Kaizen + Distiller + Memory Hygiene) */}
      <Overlay
        open={drawer === 'kaizen'}
        onClose={() => setDrawer(null)}
        variant="drawer"
        ariaLabel={t('Lições aprendidas', 'Lessons learned')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Lições aprendidas', 'Lessons learned')}</h3>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setDrawer(null)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
          <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
            <button type="button" className="eq-btn primary sm" onClick={handleDistill} disabled={busy === 'distill'}>
              <Sparkles size={12} aria-hidden="true" />{' '}
              {busy === 'distill'
                ? t('Analisando…', 'Analyzing…')
                : t('Extrair regras das minhas correções', 'Extract rules from corrections')}
            </button>
            <button
              type="button"
              className="eq-btn soft sm"
              onClick={async () => {
                const r = await api.kaizenBrainHygiene();
                onToast(
                  t(
                    `Memória limpa: ${tn(r.duplicates_removed, ['duplicata', 'duplicatas'], ['duplicate', 'duplicates'])}, ${tn(r.stale_archived, ['nota antiga arquivada', 'notas antigas arquivadas'], ['stale note archived', 'stale notes archived'])}.`,
                    `Memory cleaned: ${tn(r.duplicates_removed, ['duplicata', 'duplicatas'], ['duplicate', 'duplicates'])}, ${tn(r.stale_archived, ['nota antiga arquivada', 'notas antigas arquivadas'], ['stale note archived', 'stale notes archived'])}.`
                  )
                );
              }}
            >
              <Trash2 size={12} aria-hidden="true" /> {t('Limpar memória', 'Clean memory')}
            </button>
            <button
              type="button"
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
                    type="button"
                    className="eq-btn soft sm"
                    onClick={async () => {
                      await api.ruleCreate({ title: prop.title, content: prop.rule_text, scope: 'global' });
                      await api.rulesSync();
                      onToast(
                        t(
                          'Regra salva e sincronizada para Claude, Codex e Antigravity.',
                          'Rule saved and synced across Claude, Codex, and Antigravity.'
                        )
                      );
                    }}
                  >
                    {t('Aplicar', 'Apply')}
                  </button>
                </div>
              ))}
            </div>
          )}

          <form onSubmit={handleCreateExp} className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
            <div className="st-section-label">{t('Novo experimento (Antes × Depois)', 'New experiment (Before × After)')}</div>
            <input
              className="eq-input"
              placeholder={t('Título (ex: Comprimir logs antes de ler)', 'Title (e.g. Compress logs before reading)')}
              value={expTitle}
              onChange={(e) => setExpTitle(e.target.value)}
              required
            />
            <input
              className="eq-input"
              placeholder={t('Hipótese (ex: Reduzir tokens/tarefa em 25%)', 'Hypothesis (e.g. Reduce tokens/task by 25%)')}
              value={expHyp}
              onChange={(e) => setExpHyp(e.target.value)}
              required
            />
            <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
              <button className="eq-btn primary sm" type="submit" disabled={busy === 'exp'}>
                {t('Registrar baseline', 'Record baseline')}
              </button>
            </div>
          </form>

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
                      type="button"
                      className="eq-btn soft sm"
                      onClick={async () => {
                        await api.kaizenRevert(ex.id);
                        onToast(t('Experimento revertido.', 'Experiment reverted.'));
                        await loadAll();
                      }}
                    >
                      <RotateCcw size={12} aria-hidden="true" /> {t('Reverter', 'Revert')}
                    </button>
                  )}
                </div>
              ))}
            </div>
          )}
        </div>
      </Overlay>

      {/* DRAWER 5: Monthly Report */}
      <Overlay
        open={drawer === 'report'}
        onClose={() => setDrawer(null)}
        variant="drawer"
        ariaLabel={t('Relatório do mês', 'Monthly report')}
      >
        <div className="st-drawer-head">
          <h3 className="st-drawer-title">{t('Relatório do mês', 'Monthly report')}</h3>
          <button
            type="button"
            className="st-icon-btn"
            aria-label={t('Fechar', 'Close')}
            onClick={() => setDrawer(null)}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
        <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
            <button
              type="button"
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
              <Sparkles size={12} aria-hidden="true" />{' '}
              {busy === 'gen_ins' ? t('Gerando…', 'Generating…') : t('Gerar agora na GPU', 'Generate on local GPU')}
            </button>
            {insights?.latest && (
              <a
                className="eq-btn soft sm"
                href="/api/insights/latest/html"
                target="_blank"
                rel="noreferrer"
                style={{ textDecoration: 'none' }}
              >
                <ExternalLink size={12} aria-hidden="true" /> {t('Abrir versão HTML', 'Open HTML report')}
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
                  <div className="st-section-label" style={{ marginBottom: 6 }}>
                    {t('Principais gargalos', 'Top bottlenecks')}
                  </div>
                  {insights.latest.narrative.friction_patterns.slice(0, 4).map((fp, idx) => (
                    <div key={idx} style={{ fontSize: 13, marginBottom: 6 }}>
                      <strong>{formatEnText(fp.title)}:</strong>{' '}
                      <span style={{ color: 'var(--eq-ink-2)' }}>{formatEnText(fp.detail)}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
          ) : (
            <div className="eq-empty">
              {t(
                'Clique em "Gerar agora na GPU" para criar seu primeiro relatório.',
                'Click "Generate on local GPU" to create your first report.'
              )}
            </div>
          )}
        </div>
      </Overlay>
    </div>
  );
}
