import { lazy, Suspense, useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  BarChart3,
  Check,
  ChevronRight,
  ExternalLink,
  FileSpreadsheet,
  FlaskConical,
  Layers,
  Play,
  RefreshCw,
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
  GranularUsageReport,
  InsightsOverviewPayload,
  KaizenDashboard,
  LiveTopologySnapshot,
  SessionWaterfallReport,
  SetupStatus,
} from '../api';
import type { ShowToastFn } from '../App';
import { fetchCached, getCached, invalidateCachedPrefix } from '../cache';
import { Overlay } from '../components/Overlay';
import { useLocale } from '../i18n';
import {
  nextAi,
  ProjectScope,
  providerName,
  resolveProviderQuotaSnapshot,
  savedUsd,
  summarizeDailyCost,
} from '../selectors';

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

export type HealthDrawer =
  | 'quality'
  | 'gateway'
  | 'filter'
  | 'waterfall'
  | 'granular'
  | 'kaizen'
  | 'report'
  | 'economics'
  | 'adaptive'
  | null;

interface Props {
  refreshTick: number;
  setup?: SetupStatus | null;
  projectScope?: ProjectScope | null;
  duplicateProjectNames?: Set<string>;
  onClearProjectScope?: () => void;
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

function parseResetInput(
  raw: string
): { ok: true; reset_in_hours?: number; reset_weekday?: number } | { ok: false } {
  const s = raw.trim().toLowerCase();
  if (!s) return { ok: true };
  if (s === '< 1h' || s === '<1h') return { ok: true, reset_in_hours: 0.5 };
  // Parse "5d 12h", "4d 22h", "12h", "3d", "45m", "1h 30m"
  const dhm = s.match(/^(?:(\d+(?:\.\d+)?)\s*d)?\s*(?:(\d+(?:\.\d+)?)\s*h)?\s*(?:(\d+(?:\.\d+)?)\s*m)?$/);
  if (dhm && (dhm[1] || dhm[2] || dhm[3])) {
    const daysN = dhm[1] ? parseFloat(dhm[1]) : 0;
    const hrsN = dhm[2] ? parseFloat(dhm[2]) : 0;
    const minsN = dhm[3] ? parseFloat(dhm[3]) : 0;
    const total = daysN * 24 + hrsN + minsN / 60;
    if (total > 0 && total <= 168) return { ok: true, reset_in_hours: Number(total.toFixed(2)) };
    return { ok: false };
  }
  // M15-10: Strict full-token weekday matching (rejects "monkey"!) with optional time ("Fri 17:00" / "Fri 3:00 AM")!
  const weekdayMatch = s.match(
    /^(mon(?:day)?|seg(?:unda(?:-feira)?)?|tue(?:sday)?|ter(?:[cç]a(?:-feira)?)?|wed(?:nesday)?|qua(?:rta(?:-feira)?)?|thu(?:rsday)?|qui(?:nta(?:-feira)?)?|fri(?:day)?|sex(?:ta(?:-feira)?)?|sat(?:urday)?|s[aá]b(?:ado)?|sun(?:day)?|dom(?:ingo)?)(?:\s+(\d{1,2}):(\d{2})(?:\s*(am|pm))?)?$/
  );
  if (!weekdayMatch) return { ok: false };
  const dayTok = weekdayMatch[1];
  let wd = 0;
  if (/^(mon|seg)/.test(dayTok)) wd = 0;
  else if (/^(tue|ter)/.test(dayTok)) wd = 1;
  else if (/^(wed|qua)/.test(dayTok)) wd = 2;
  else if (/^(thu|qui)/.test(dayTok)) wd = 3;
  else if (/^(fri|sex)/.test(dayTok)) wd = 4;
  else if (/^(sat|s[aá]b)/.test(dayTok)) wd = 5;
  else wd = 6;

  if (weekdayMatch[2] != null && weekdayMatch[3] != null) {
    let hour = parseInt(weekdayMatch[2], 10);
    const min = parseInt(weekdayMatch[3], 10);
    const ampm = weekdayMatch[4];
    if (min > 59) return { ok: false };
    if (ampm) {
      if (hour < 1 || hour > 12) return { ok: false };
      if (ampm === 'pm' && hour < 12) hour += 12;
      if (ampm === 'am' && hour === 12) hour = 0;
    } else if (hour > 23) {
      return { ok: false };
    }
    // Convert JS Sunday=0..Saturday=6 into Monday=0..Sunday=6 and compute exact hours to next occurrence
    const now = new Date();
    const curWd = (now.getDay() + 6) % 7;
    const target = new Date(now);
    const deltaDays = (wd - curWd + 7) % 7;
    target.setDate(now.getDate() + deltaDays);
    target.setHours(hour, min, 0, 0);
    if (target.getTime() <= now.getTime()) {
      target.setDate(target.getDate() + 7);
    }
    const hrs = (target.getTime() - now.getTime()) / 3_600_000;
    if (hrs > 0 && hrs <= 168) {
      return { ok: true, reset_in_hours: Number(hrs.toFixed(2)) };
    }
    return { ok: false };
  }
  return { ok: true, reset_weekday: wd };
}

function readHealthSession(key: string, fallback: string): string {
  try {
    const v = sessionStorage.getItem(key);
    return v ?? fallback;
  } catch {
    return fallback;
  }
}

function writeHealthSession(key: string, val: string) {
  try {
    sessionStorage.setItem(key, val);
  } catch {
    /* ignore */
  }
}

export function HealthView({
  refreshTick,
  setup: setupProp,
  projectScope,
  duplicateProjectNames,
  onClearProjectScope,
  requestedDrawer,
  onClearRequestedDrawer,
  onToast,
}: Props) {
  const { t, tn, locale } = useLocale();
  const isEn = locale === 'en';
  const numLocale = isEn ? 'en-US' : 'pt-BR';

  const restoredDays: 7 | 30 = readHealthSession('eqx:health:days', '30') === '7' ? 7 : 30;
  const restoredChartRaw = readHealthSession('eqx:health:chart', '');
  const [days, setDays] = useState<7 | 30>(restoredDays);
  const [healthMode, setHealthMode] = useState<'quality' | 'costs' | 'limits'>(() => {
    const saved = readHealthSession('eqx:health:mode', 'quality');
    return saved === 'costs' || saved === 'limits' ? saved : 'quality';
  });
  const [chartTab, setChartTab] = useState<'weekly' | 'quadrant' | 'daily'>(() =>
    restoredChartRaw === 'quadrant' || restoredChartRaw === 'daily' || restoredChartRaw === 'weekly'
      ? restoredChartRaw
      : 'weekly'
  );
  // P1-09: Honor restored explicit chartTab so auto-fallback never overwrites user's session preference!
  const userPickedChartRef = useRef(
    restoredChartRaw === 'quadrant' || restoredChartRaw === 'daily' || restoredChartRaw === 'weekly'
  );
  const [drawer, setDrawer] = useState<HealthDrawer>(null);

  useEffect(() => {
    writeHealthSession('eqx:health:days', String(days));
  }, [days]);
  useEffect(() => {
    writeHealthSession('eqx:health:mode', healthMode);
  }, [healthMode]);
  useEffect(() => {
    writeHealthSession('eqx:health:chart', chartTab);
  }, [chartTab]);

  // Persisted disclosure preferences (closed by default so every tab fits ~1 calm screen!)
  const [trendsOpen, setTrendsOpen] = useState<boolean>(() => readDisclosurePref('eqx:disc:trends', false));
  const [costsFullOpen, setCostsFullOpen] = useState<boolean>(() => readDisclosurePref('eqx:disc:costs', false));
  const [limitsAdvOpen, setLimitsAdvOpen] = useState<boolean>(() => readDisclosurePref('eqx:disc:limits:v2', false));

  const [bench, setBench] = useState<BenchmarkReport | null>(() => getCached(`benchmarks:${restoredDays}`));
  const [diet, setDiet] = useState<ContextDietAudit | null>(() => getCached('context_diet'));
  const [gateway, setGateway] = useState<GatewayOverview | null>(() => getCached('gateway'));
  const [filterStats, setFilterStats] = useState<FilterStats | null>(() => getCached('filter_stats'));
  const [kaizen, setKaizen] = useState<KaizenDashboard | null>(() => getCached('kaizen'));
  const [insights, setInsights] = useState<InsightsOverviewPayload | null>(() => getCached('insights'));
  const [economics, setEconomics] = useState<EconomicsReport | null>(() => getCached(`economics:${restoredDays}`));
  const [adaptive, setAdaptive] = useState<AdaptiveDashboard | null>(() => getCached('adaptive'));
  const [topology, setTopology] = useState<LiveTopologySnapshot | null>(() => getCached('topology'));
  const [setupCached] = useState<SetupStatus | null>(() => getCached('setup:status'));
  const setup = setupProp ?? setupCached;
  const [agora, setAgora] = useState<AgoraSnapshot | null>(() => getCached('agora'));

  // Granular usage breakdown state (MCP tools, all tools, work types, models — L14-03 generation-guarded!)
  const [granular, setGranular] = useState<GranularUsageReport | null>(() => getCached(`granular:${restoredDays}`));
  const [granularTab, setGranularTab] = useState<'mcp' | 'tools' | 'work' | 'models'>('mcp');
  const [loadingGranular, setLoadingGranular] = useState(false);
  const [granularErr, setGranularErr] = useState<string | null>(null);
  const granularGenRef = useRef(0);

  // Inline quota calibration strip inside Health > Limits (M14-08 + M15-10 + M17-02: separate edit generation from active request ownership!)
  const [syncProv, setSyncProv] = useState<string | null>(null);
  const syncProvRef = useRef<string | null>(null);
  syncProvRef.current = syncProv;
  const syncSaveGenRef = useRef(0);
  const syncSaveReqIdRef = useRef(0);
  const [syncMode, setSyncMode] = useState<'left' | 'used'>('left');
  const [syncPct, setSyncPct] = useState('');
  const [syncReset, setSyncReset] = useState('');
  const [syncResetDirty, setSyncResetDirty] = useState(false);
  const [savingSync, setSavingSync] = useState(false);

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
      if (requestedDrawer === 'quality') {
        setHealthMode('quality');
        setDrawer(null);
      } else if (requestedDrawer === 'economics') {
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
        /Maior salto no Turno #(\d+):\s*\+([^\s]+)\s*tokens\s*\(([^)]+)\)\s*elevando o contexto para\s*([^.]+)\.?/gi,
        (_, turnNo: string, delta: string, tools: string, ctx: string) => {
          const cleanTools = tools.replace(/leitura\/mensagem longa/gi, 'long read/message');
          return `Largest jump on Turn #${turnNo}: +${delta} tokens (${cleanTools}), raising context to ${ctx}.`;
        }
      )
      .replace(
        /Maior salto no Turno #(\d+) \(([^)]+)\), elevando o contexto para ([^.]+)\.?/gi,
        (_, turnNo: string, tools: string, ctx: string) => {
          const cleanTools = tools.replace(/leitura\/mensagem longa/gi, 'long read/message');
          return `Largest jump on Turn #${turnNo} (${cleanTools}), pushing context to ${ctx}.`;
        }
      )
      .replace(
        /Sessão sem log granular de turnos\s*\(ex\.:\s*protobuf compactado do Antigravity ou arquivo movido\)\.?/gi,
        'Session has no per-turn log (e.g. compressed Antigravity log or moved file).'
      )
      .replace(
        /Crescimento gradual até pico de\s+([^\s]+)\s+em\s+(\d+)\s+turnos?\.?/gi,
        (_, peak: string, nStr: string) => {
          const n = Number(nStr);
          return `Gradual growth up to a peak of ${peak} across ${n} ${n === 1 ? 'turn' : 'turns'}.`;
        }
      )
      .replace(/leitura\/mensagem longa/gi, 'long read/message')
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
      setBench(cachedB ?? null);
      const [b, d, f, k] = await Promise.all([
        fetchCached(`benchmarks:${days}`, () => api.benchmarks(days), { maxAgeMs: 45_000, force }).catch(() => null),
        fetchCached('context_diet', () => api.contextDiet(), { maxAgeMs: 45_000, force }).catch(() => null),
        fetchCached('filter_stats', () => api.filterStats(), { maxAgeMs: 45_000, force }).catch(() => null),
        trendsOpen
          ? fetchCached('kaizen', () => api.kaizenDashboard(), { maxAgeMs: 45_000, force }).catch(() => null)
          : Promise.resolve(null),
      ]);
      if (loadGenRef.current !== gen) return;
      setBench(b ?? cachedB ?? null);
      if (d) setDiet(d);
      if (f) setFilterStats(f);
      if (k) setKaizen(k);
    } else if (healthMode === 'costs') {
      const cachedE = getCached<EconomicsReport>(`economics:${days}`);
      setEconomics(cachedE ?? null);
      const [e, a] = await Promise.all([
        fetchCached(`economics:${days}`, () => api.economics(days), { maxAgeMs: 45_000, force }).catch(() => null),
        fetchCached('adaptive', () => api.adaptiveDashboard(), { maxAgeMs: 45_000, force }).catch(() => null),
      ]);
      if (loadGenRef.current !== gen) return;
      setEconomics(e ?? cachedE ?? null);
      if (e) setEconomics(e);
      if (a) setAdaptive(a);
    } else if (healthMode === 'limits') {
      const [a, topo, ag] = await Promise.all([
        fetchCached('adaptive', () => api.adaptiveDashboard(), { maxAgeMs: 45_000, force }).catch(() => null),
        fetchCached('topology', () => api.orchestratorTopology(), { maxAgeMs: 20_000, force }).catch(() => null),
        fetchCached('agora', () => api.agoraGet(), { maxAgeMs: 25_000, force }).catch(() => null),
      ]);
      if (loadGenRef.current !== gen) return;
      if (a) setAdaptive(a);
      if (topo) setTopology(topo);
      if (ag) setAgora(ag);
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
    } else if (drawer === 'granular') {
      const gGen = ++granularGenRef.current;
      setGranularErr(null);
      const cached = getCached<GranularUsageReport>(`granular:${days}`);
      if (cached && cached.window_days === days) {
        setGranular(cached);
        setLoadingGranular(false);
      } else {
        setGranular(null);
        setLoadingGranular(true);
      }
      fetchCached(`granular:${days}`, () => api.granularUsage(days), { maxAgeMs: 45_000 })
        .then((rep) => {
          if (granularGenRef.current !== gGen) return;
          setGranular(rep);
        })
        .catch((err) => {
          if (granularGenRef.current !== gGen) return;
          setGranularErr(
            err instanceof Error
              ? err.message
              : locale === 'en'
                ? 'Failed to read local transcripts.'
                : 'Falha ao ler logs locais.'
          );
        })
        .finally(() => {
          if (granularGenRef.current === gGen) setLoadingGranular(false);
        });
    }
  }, [drawer, days, locale]);

  // Cycle 2: Revalidate Kaizen weekly series whenever Trends is opened (fetchCached serves RAM cache <45s and refreshes when stale!)
  useEffect(() => {
    if (healthMode === 'quality' && trendsOpen) {
      fetchCached('kaizen', () => api.kaizenDashboard(), { maxAgeMs: 45_000 })
        .then(setKaizen)
        .catch(() => {});
    }
  }, [healthMode, trendsOpen]);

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

  async function handleSaveQuotaSync(e: React.FormEvent, provider: string) {
    e.preventDefault();
    const num = parseFloat(syncPct.replace(',', '.'));
    if (!Number.isFinite(num) || num < 0 || num > 100) {
      onToast(t('Informe um percentual entre 0 e 100.', 'Enter a percentage between 0 and 100.'));
      return;
    }
    // M14-08: Only send reset change when user explicitly modified the reset field; reject invalid text!
    let resetPayload: { reset_in_hours?: number; reset_weekday?: number } = {};
    if (syncResetDirty && syncReset.trim()) {
      const parsed = parseResetInput(syncReset);
      if (!parsed.ok) {
        onToast(
          t(
            'Formato de renovação inválido. Use ex.: "5d 12h", "45m" ou dia da semana ("Sex", "Fri").',
            'Invalid reset format. Try e.g. "5d 12h", "45m", or a weekday ("Fri", "Tue").'
          )
        );
        return;
      }
      resetPayload = {
        ...(parsed.reset_in_hours != null ? { reset_in_hours: parsed.reset_in_hours } : {}),
        ...(parsed.reset_weekday != null ? { reset_weekday: parsed.reset_weekday } : {}),
      };
    }
    // M17-02: Track active save request ownership separately from form edit generation so switching
    // or closing providers can NEVER strand `savingSync === true`!
    const reqId = ++syncSaveReqIdRef.current;
    const formGen = syncSaveGenRef.current;
    setSavingSync(true);
    try {
      await api.adaptiveReportQuota({
        provider,
        ...(syncMode === 'left' ? { remaining_pct: num } : { weekly_used_pct: num }),
        ...resetPayload,
        source: 'user_calibrated',
      });
      invalidateCachedPrefix('adaptive');
      invalidateCachedPrefix('topology');
      invalidateCachedPrefix('agora');
      // M15-10: Only clear the inline form if user is still editing this exact provider & form generation!
      if (syncSaveGenRef.current === formGen && syncProvRef.current === provider) {
        setSyncProv(null);
        setSyncPct('');
        setSyncReset('');
        setSyncResetDirty(false);
      }
      await loadAll(true);
      onToast(
        t(
          `Limite de ${providerName(provider, 'pt')} calibrado com sucesso.`,
          `${providerName(provider, 'en')} weekly limit synced.`
        )
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Falha ao calibrar limite.', 'Failed to sync limit.'));
    } finally {
      if (syncSaveReqIdRef.current === reqId) setSavingSync(false);
    }
  }

  const avgQuality = bench ? Math.round(bench.summary.ecosystem_quality_score) : 0;
  const totalTasks = bench?.summary.total_tasks ?? 0;
  const totalTasksFmt = totalTasks.toLocaleString(numLocale);
  const avgTokTask = bench ? Math.round(bench.summary.avg_tokens_per_task) : 0;
  const totalSaved = bench ? bench.summary.total_tokens_saved : 0;
  const obeseCount = diet?.obese_sessions.length ?? 0;

  // Reconciled savings & shared next-AI selector (100% consistent with Now & Savings drawer — M12-03 + M12-04 + M13-05 + M13-06!)
  const cur = (economics?.currency === 'BRL' ? 'BRL' : 'USD') as 'USD' | 'BRL';
  const fx = economics?.usd_to_brl ?? 5.8;
  const reconciled = useMemo(() => savedUsd(economics, adaptive, days, cur, fx), [economics, adaptive, days, cur, fx]);
  const costTrend = useMemo(
    () => summarizeDailyCost(economics?.daily ?? [], cur, fx, locale),
    [economics?.daily, cur, fx, locale]
  );
  const nextRec = useMemo(() => nextAi(topology, setup, agora, adaptive), [topology, setup, agora, adaptive]);

  // Weekly quota rows for Limits tab (M17-03: unified finite-pct + bound-provenance resolver!)
  const weeklyBars = useMemo(() => {
    const coord = adaptive?.weekly_coordinator?.providers ?? [];
    const topoProvs = (topology?.providers ?? []).filter(
      (p) => p.provider === 'claude' || p.provider === 'codex' || p.provider === 'gemini'
    );
    const providerOrder: Array<'claude' | 'codex' | 'gemini'> =
      coord.length > 0
        ? coord
            .map((p) => p.provider)
            .filter((p): p is 'claude' | 'codex' | 'gemini' => p === 'claude' || p === 'codex' || p === 'gemini')
        : topoProvs.map((p) => p.provider as 'claude' | 'codex' | 'gemini');
    return providerOrder.map((prov) => {
      const snap = resolveProviderQuotaSnapshot(prov, adaptive, topology);
      const resetDay = snap.resetExactPt
        ? `${mapResetWeekday(snap.resetDayPt || '', isEn)} ${snap.resetExactPt.split(' ')[1] ?? ''}`.trim()
        : mapResetWeekday(snap.resetDayPt || '', isEn);
      return {
        provider: prov,
        name: providerName(prov, locale),
        pct: snap.usedPct,
        remainingPct: snap.remainingPct,
        resetDay,
        resetCountdown: snap.resetCountdown || '',
        dataSource: snap.dataSource,
        isLive: snap.isLive,
        isSynced: snap.isSynced,
        isEstimate: snap.isEstimate,
        sourceWord: isEn ? snap.sourceWordEn : snap.sourceWordPt,
      };
    });
  }, [adaptive, topology, locale, isEn]);

  return (
    <div>
      {/* Calm Header: Title + 1 unified subtitle + 7d/30d toggle only */}
      <div className="st-page-head">
        <div>
          <h1 className="st-h1">{t('Saúde', 'Health')}</h1>
          <p className="st-sub">
            {t(
              'O trabalho está bom, quanto custa e quão perto você está dos limites.',
              'Is the work good, what does it cost, and how close are you to your limits?'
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
                            `Suas IAs carregam ${gateway.total_servers} ${gateway.total_servers === 1 ? 'servidor' : 'servidores'} em cada conversa. Carregar sob demanda barateia cada mensagem.`,
                            `Your AIs carry ${gateway.total_servers} ${gateway.total_servers === 1 ? 'server' : 'servers'} into every conversation. Loading them on demand makes each message cheaper.`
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

              <div className="st-row">
                <div
                  className="st-row-left clickable"
                  role="button"
                  tabIndex={0}
                  onClick={() => setDrawer('filter')}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault();
                      setDrawer('filter');
                    }
                  }}
                >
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
                <div className="st-row-right">
                  <button
                    type="button"
                    role="switch"
                    aria-checked={Boolean(filterStats?.cli_filter_enabled)}
                    className={`eq-switch ${filterStats?.cli_filter_enabled ? 'on' : ''}`}
                    disabled={!filterStats || busy === 'filter_toggle'}
                    onClick={() => filterStats && handleToggleFilter(!filterStats.cli_filter_enabled)}
                    aria-label={t('Alternar terminal mais enxuto', 'Toggle quieter terminal output')}
                  />
                  <button
                    type="button"
                    className="st-icon-btn"
                    aria-label={t('Abrir terminal mais enxuto', 'Open quieter terminal output')}
                    onClick={() => setDrawer('filter')}
                  >
                    <ChevronRight size={15} color="var(--eq-ink-4)" aria-hidden="true" />
                  </button>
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
                onClick={() => setDrawer('granular')}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault();
                    setDrawer('granular');
                  }
                }}
              >
                <div className="st-row-left">
                  <div className="st-row-icon">
                    <BarChart3 size={15} aria-hidden="true" />
                  </div>
                  <div>
                    <div className="st-row-title">
                      {t('Uso por ferramenta, MCP e tipo de tarefa', 'Tool, MCP & work-type breakdown')}
                    </div>
                    <div className="st-row-sub">
                      {t(
                        'Veja quais ferramentas MCP, comandos, tipos de trabalho e modelos consomem mais tokens.',
                        'See which MCP tools, built-in tools, work types, and models use the most tokens.'
                      )}
                    </div>
                  </div>
                </div>
                <div className="st-row-right">
                  {granular && granular.total_mcp_calls > 0 && (
                    <span className="eq-pill gray">{granular.total_mcp_calls.toLocaleString(numLocale)} MCP</span>
                  )}
                  <ChevronRight size={15} color="var(--eq-ink-4)" aria-hidden="true" />
                </div>
              </div>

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
                    color:
                      reconciled.totalSavedUsd > 0
                        ? 'var(--eq-ok)'
                        : reconciled.totalSavedUsd < 0
                          ? 'var(--eq-fail)'
                          : 'var(--eq-ink-1)',
                  }}
                >
                  {fmtMoney(reconciled.displayTotal, cur, 1, { decimals: 2 })}
                </div>
              </div>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap', justifyContent: 'flex-end' }}>
                {costTrend.savingsDeltaPct !== null && (
                  <span
                    className={`eq-pill ${costTrend.savingsDeltaPct >= 0 ? 'green' : 'amber'}`}
                    style={{ fontSize: 11 }}
                    title={t('Economia diária da GPU local: segunda metade vs. primeira metade igual do período', 'Daily local GPU savings: recent half vs. equal earlier half of this window')}
                  >
                    GPU {costTrend.savingsDeltaPct >= 0 ? '+' : ''}
                    {costTrend.savingsDeltaPct}% {t('vs início', 'vs earlier')}
                  </span>
                )}
                <span style={{ fontSize: 11, color: 'var(--eq-ink-4)' }}>{t('estimativa', 'estimate')}</span>
              </div>
            </div>
            <div className="st-row">
              <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                {t('Pequenas tarefas feitas na sua GPU', 'Small jobs done on your own GPU')}
              </span>
              <span className="mono" style={{ fontSize: 13, fontWeight: 500 }}>
                {fmtMoney(reconciled.displayLocalGross, cur, 1, { decimals: 2 })}
              </span>
            </div>
            {reconciled.displayShadowAndShared > 0 && (
              <div className="st-row">
                <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                  {t('Shadow Copilot & memória compartilhada', 'Shadow Copilot & shared memory')}
                </span>
                <span className="mono" style={{ fontSize: 13, fontWeight: 500 }}>
                  {fmtMoney(reconciled.displayShadowAndShared, cur, 1, { decimals: 2 })}
                </span>
              </div>
            )}
            <div className="st-row">
              <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                {t('Menos ruído enviado às suas IAs', 'Less noise sent to your AIs')}
              </span>
              <span className="mono" style={{ fontSize: 13, fontWeight: 500 }}>
                {fmtMoney(reconciled.displayCliFilter, cur, 1, { decimals: 2 })}
              </span>
            </div>
            {reconciled.displayReviewRework > 0 && (
              <div className="st-row">
                <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                  {t('Revisão e retrabalho descontados', 'Review and rework deducted')}
                </span>
                <span className="mono" style={{ fontSize: 13, color: 'var(--eq-ink-3)' }}>
                  −{fmtMoney(reconciled.displayReviewRework, cur, 1, { decimals: 2 })}
                </span>
              </div>
            )}
            <div className="st-row">
              <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>
                {t('Energia que sua GPU gastou', 'Electricity your GPU used')}
              </span>
              <span className="mono" style={{ fontSize: 13, color: 'var(--eq-ink-3)' }}>
                −{fmtMoney(reconciled.displayPower, cur, 1, { decimals: 2 })}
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
                  adaptive={adaptive}
                  projectScope={projectScope}
                  duplicateProjectNames={duplicateProjectNames}
                  onClearProjectScope={onClearProjectScope}
                  onCurrencyChange={(nextCur) => {
                    setEconomics((prev) => (prev ? { ...prev, currency: nextCur } : prev));
                  }}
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
            {t(nextRec.headlinePt, nextRec.headlineEn)}
          </p>

          <div className="st-panel">
            {weeklyBars.length === 0 ? (
              <div className="eq-empty">{t('Calculando cotas semanais…', 'Calculating weekly limits…')}</div>
            ) : (
              weeklyBars.map((bar) => {
                const isEst = bar.isEstimate;
                const fillPct = bar.pct ?? 0;
                const fillColor =
                  isEst || bar.pct === null
                    ? 'var(--eq-ink-4)'
                    : bar.pct >= 95
                      ? 'var(--eq-fail)'
                      : bar.pct >= 80
                        ? 'var(--eq-need)'
                        : 'var(--eq-ink-2)';
                const isSyncingThis = syncProv === bar.provider;
                return (
                  <div
                    key={bar.provider}
                    className="st-row"
                    style={{ flexDirection: 'column', alignItems: 'stretch', gap: 8 }}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                        <span style={{ fontSize: 14, fontWeight: 600 }}>{bar.name}</span>
                        {bar.isLive && (
                          <span className="eq-pill green" style={{ fontSize: 10, padding: '1px 6px' }}>
                            {t('ao vivo', 'live')}
                          </span>
                        )}
                        {bar.isSynced && (
                          <span className="eq-pill blue" style={{ fontSize: 10, padding: '1px 6px' }}>
                            {t('calibrado', 'synced')}
                          </span>
                        )}
                      </div>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
                        <span style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', fontVariantNumeric: 'tabular-nums' }}>
                          {bar.pct !== null && bar.remainingPct !== null
                            ? t(
                                `${bar.pct}% usado (${bar.remainingPct}% livre) · renova ${bar.resetDay}${bar.resetCountdown ? ` (${bar.resetCountdown})` : ''}${isEst ? ` · ${bar.sourceWord}` : ''}`,
                                `${bar.pct}% used (${bar.remainingPct}% left) · resets ${bar.resetDay}${bar.resetCountdown ? ` (${bar.resetCountdown})` : ''}${isEst ? ` · ${bar.sourceWord}` : ''}`
                              )
                            : t(
                                `Sem leitura semanal${bar.resetDay ? ` · renova ${bar.resetDay}` : ''}`,
                                `No weekly reading${bar.resetDay ? ` · resets ${bar.resetDay}` : ''}`
                              )}
                        </span>
                        <button
                          type="button"
                          disabled={savingSync}
                          className={`eq-btn ${isEst ? 'soft' : 'ghost'} sm`}
                          style={{ padding: '3px 9px', fontSize: 11.5 }}
                          onClick={() => {
                            if (savingSync) return;
                            syncSaveGenRef.current += 1;
                            if (isSyncingThis) {
                              setSyncProv(null);
                              setSyncResetDirty(false);
                            } else {
                              setSyncProv(bar.provider);
                              setSyncMode(bar.provider === 'claude' ? 'used' : 'left');
                              setSyncPct(
                                bar.pct !== null && bar.remainingPct !== null
                                  ? String(bar.provider === 'claude' ? bar.pct : bar.remainingPct)
                                  : ''
                              );
                              setSyncReset(bar.resetCountdown || '');
                              setSyncResetDirty(false);
                            }
                          }}
                        >
                          <RefreshCw size={11} aria-hidden="true" />
                          {isSyncingThis ? t('Fechar', 'Close') : t('Sincronizar', 'Sync')}
                        </button>
                      </div>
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
                          width: `${fillPct}%`,
                          height: '100%',
                          borderRadius: 999,
                          background: fillColor,
                          transition: 'width 0.25s ease',
                        }}
                      />
                    </div>
                    {isSyncingThis && (
                      <form
                        onSubmit={(e) => handleSaveQuotaSync(e, bar.provider)}
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          gap: 8,
                          flexWrap: 'wrap',
                          paddingTop: 6,
                          borderTop: '1px solid var(--eq-line)',
                        }}
                      >
                        <div className="eq-seg" role="group" aria-label={t('Modo de percentual', 'Percentage mode')}>
                          <button
                            type="button"
                            disabled={savingSync}
                            aria-pressed={syncMode === 'left'}
                            className={`eq-seg-btn ${syncMode === 'left' ? 'active' : ''}`}
                            style={{ padding: '4px 8px', fontSize: 11.5 }}
                            onClick={() => {
                              if (syncMode !== 'left') {
                                syncSaveGenRef.current += 1;
                                const v = parseFloat(syncPct.replace(',', '.'));
                                if (Number.isFinite(v) && v >= 0 && v <= 100) {
                                  setSyncPct(String(Number((100 - v).toFixed(1))));
                                }
                                setSyncMode('left');
                              }
                            }}
                          >
                            {t('% livre', '% left')}
                          </button>
                          <button
                            type="button"
                            disabled={savingSync}
                            aria-pressed={syncMode === 'used'}
                            className={`eq-seg-btn ${syncMode === 'used' ? 'active' : ''}`}
                            style={{ padding: '4px 8px', fontSize: 11.5 }}
                            onClick={() => {
                              if (syncMode !== 'used') {
                                syncSaveGenRef.current += 1;
                                const v = parseFloat(syncPct.replace(',', '.'));
                                if (Number.isFinite(v) && v >= 0 && v <= 100) {
                                  setSyncPct(String(Number((100 - v).toFixed(1))));
                                }
                                setSyncMode('used');
                              }
                            }}
                          >
                            {t('% usado', '% used')}
                          </button>
                        </div>
                        <input
                          className="eq-input mono"
                          type="number"
                          min={0}
                          max={100}
                          step="any"
                          required
                          disabled={savingSync}
                          style={{ width: 78, padding: '5px 8px', fontSize: 12.5 }}
                          placeholder={syncMode === 'left' ? '73' : '66'}
                          value={syncPct}
                          onChange={(e) => {
                            syncSaveGenRef.current += 1;
                            setSyncPct(e.target.value);
                          }}
                          aria-label={syncMode === 'left' ? t('Percentual livre', 'Percent remaining') : t('Percentual usado', 'Percent used')}
                        />
                        <input
                          className="eq-input"
                          disabled={savingSync}
                          style={{ width: 170, padding: '5px 8px', fontSize: 12.5 }}
                          placeholder={t('Renova (ex: 5d 12h ou Sex)', 'Resets (e.g. 5d 12h or Fri)')}
                          value={syncReset}
                          onChange={(e) => {
                            syncSaveGenRef.current += 1;
                            setSyncReset(e.target.value);
                            setSyncResetDirty(true);
                          }}
                          aria-label={t('Quando renova', 'Reset timing')}
                        />
                        <button type="submit" className="eq-btn primary sm" disabled={savingSync}>
                          <Check size={12} aria-hidden="true" />
                          {savingSync ? t('Salvando…', 'Saving…') : t('Salvar', 'Save')}
                        </button>
                      </form>
                    )}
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
              writeDisclosurePref('eqx:disc:limits:v2', next);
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

      {/* DRAWER 6: Granular Tool, MCP, Work-Type & Model Breakdown */}
      <Overlay
        open={drawer === 'granular'}
        onClose={() => setDrawer(null)}
        variant="drawer"
        ariaLabel={t('Uso por ferramenta, MCP e tipo de tarefa', 'Tool, MCP & work-type breakdown')}
      >
        <div className="st-drawer-head">
          <div>
            <h3 className="st-drawer-title">
              {t('Uso por ferramenta, MCP e tipo de tarefa', 'Tool, MCP & work-type breakdown')}
            </h3>
            <div style={{ fontSize: 12, color: 'var(--eq-ink-3)' }}>
              {t(
                `Últimos ${days} dias · análise direta dos logs locais do Claude, Codex e Antigravity.`,
                `Last ${days} days · parsed locally from Claude, Codex, and Antigravity transcripts.`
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
          {loadingGranular && (!granular || granular.window_days !== days) ? (
            <div className="eq-empty">{t('Analisando chamadas de ferramentas e MCP…', 'Scanning tool & MCP transcripts…')}</div>
          ) : granularErr ? (
            <div className="eq-empty" style={{ display: 'flex', flexDirection: 'column', gap: 10, alignItems: 'center' }}>
              <span>{granularErr}</span>
              <button
                type="button"
                className="eq-btn soft sm"
                onClick={() => {
                  invalidateCachedPrefix('granular:');
                  setDrawer(null);
                  setTimeout(() => setDrawer('granular'), 0);
                }}
              >
                {t('Tentar novamente', 'Try again')}
              </button>
            </div>
          ) : !granular || granular.window_days !== days ? (
            <div className="eq-empty">{t('Sem dados de sessões no período.', 'No session transcripts found in this range.')}</div>
          ) : (
            <>
              {/* 3 compact KPIs */}
              <div className="st-strip" style={{ marginBottom: 0 }}>
                <div className="st-strip-cell">
                  <div className="st-cell-meta">{t('Chamadas MCP', 'MCP calls')}</div>
                  <div className="st-hero-num" style={{ fontSize: 20, marginTop: 4 }}>
                    {granular.total_mcp_calls.toLocaleString(numLocale)}
                  </div>
                  <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                    ~{fmtTokens(granular.total_mcp_tokens)} tok
                  </div>
                </div>
                <div className="st-strip-cell">
                  <div className="st-cell-meta">{t('Todas as ferramentas', 'All tool calls')}</div>
                  <div className="st-hero-num" style={{ fontSize: 20, marginTop: 4 }}>
                    {granular.total_tool_calls.toLocaleString(numLocale)}
                  </div>
                  <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                    ~{fmtTokens(granular.total_tool_tokens)} tok
                  </div>
                </div>
                <div className="st-strip-cell">
                  <div className="st-cell-meta">{t('Sessões lidas', 'Sessions read')}</div>
                  <div className="st-hero-num" style={{ fontSize: 20, marginTop: 4 }}>
                    {granular.sessions_scanned.toLocaleString(numLocale)}
                  </div>
                  <div style={{ fontSize: 11, color: 'var(--eq-ink-3)', marginTop: 2 }}>
                    {fmtTokens(granular.total_billable_tokens)} {t('faturáveis', 'billable')}
                  </div>
                </div>
              </div>

              {/* Top sinks callouts */}
              {granular.top_sinks.length > 0 && (
                <div className="st-panel-pad" style={{ display: 'flex', flexDirection: 'column', gap: 6, background: 'var(--eq-canvas)' }}>
                  <div className="st-section-label">{t('Onde seus tokens estão indo', 'Biggest token sinks')}</div>
                  {granular.top_sinks.map((s, idx) => (
                    <div key={idx} style={{ fontSize: 12.5, lineHeight: 1.45 }}>
                      <strong>{t(s.title_pt, s.title_en)}:</strong>{' '}
                      <span style={{ color: 'var(--eq-ink-2)' }}>{t(s.detail_pt, s.detail_en)}</span>
                    </div>
                  ))}
                </div>
              )}

              {/* Sub-views: MCP Tools · All Tools · Work Types · Models (L14-04: aria-pressed segmented controls) */}
              <div className="eq-seg" role="group" aria-label={t('Dimensão do relatório', 'Breakdown dimension')}>
                <button
                  type="button"
                  aria-pressed={granularTab === 'mcp'}
                  className={`eq-seg-btn ${granularTab === 'mcp' ? 'active' : ''}`}
                  onClick={() => setGranularTab('mcp')}
                >
                  {t('MCP', 'MCP Tools')} ({granular.mcp_tools.length})
                </button>
                <button
                  type="button"
                  aria-pressed={granularTab === 'tools'}
                  className={`eq-seg-btn ${granularTab === 'tools' ? 'active' : ''}`}
                  onClick={() => setGranularTab('tools')}
                >
                  {t('Ferramentas', 'All Tools')}
                </button>
                <button
                  type="button"
                  aria-pressed={granularTab === 'work'}
                  className={`eq-seg-btn ${granularTab === 'work' ? 'active' : ''}`}
                  onClick={() => setGranularTab('work')}
                >
                  {t('Tipo de trabalho', 'Work Types')}
                </button>
                <button
                  type="button"
                  aria-pressed={granularTab === 'models'}
                  className={`eq-seg-btn ${granularTab === 'models' ? 'active' : ''}`}
                  onClick={() => setGranularTab('models')}
                >
                  {t('Modelos', 'Models')}
                </button>
              </div>

              {/* SUB-TAB 1: MCP Tools */}
              {granularTab === 'mcp' && (
                <div className="st-panel">
                  {granular.mcp_tools.length === 0 ? (
                    <div className="eq-empty">{t('Nenhuma chamada MCP registrada neste período.', 'No MCP tool calls recorded in this window.')}</div>
                  ) : (
                    granular.mcp_tools.map((row) => (
                      <div key={row.qualified} className="st-row" style={{ flexDirection: 'column', alignItems: 'stretch', gap: 6 }}>
                        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'baseline', gap: 10 }}>
                          <div style={{ minWidth: 0 }}>
                            <span className="mono" style={{ fontSize: 12.5, fontWeight: 600 }}>{row.tool}</span>
                            <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginLeft: 6 }}>
                              {row.server} · {row.providers.map((p) => providerName(p, locale)).join(', ')}
                            </span>
                          </div>
                          <span className="mono" style={{ fontSize: 12, color: 'var(--eq-ink-2)', flexShrink: 0 }}>
                            ~{fmtTokens(row.est_tokens)} ({row.share_pct}%)
                          </span>
                        </div>
                        <div style={{ height: 4, borderRadius: 999, background: 'var(--eq-subtle)', overflow: 'hidden' }} aria-hidden="true">
                          <div style={{ width: `${Math.min(100, Math.max(3, row.share_pct))}%`, height: '100%', background: 'var(--eq-ink-2)' }} />
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', display: 'flex', gap: 10 }}>
                          <span>{tn(row.calls, ['chamada', 'chamadas'], ['call', 'calls'])}</span>
                          <span>~{fmtTokens(row.avg_tokens_per_call)}/{t('chamada', 'call')}</span>
                          {row.errors > 0 && <span style={{ color: 'var(--eq-fail)' }}>{tn(row.errors, ['erro', 'erros'], ['error', 'errors'])}</span>}
                        </div>
                      </div>
                    ))
                  )}
                </div>
              )}

              {/* SUB-TAB 2: Built-in + Category Tools */}
              {granularTab === 'tools' && (
                <>
                  <div className="st-panel">
                    {granular.tool_categories.map((cat) => (
                      <div key={cat.category} className="st-row" style={{ flexDirection: 'column', alignItems: 'stretch', gap: 6 }}>
                        <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                          <span style={{ fontSize: 13, fontWeight: 600 }}>{t(cat.label_pt, cat.label_en)}</span>
                          <span className="mono" style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                            ~{fmtTokens(cat.est_tokens)} · {cat.share_pct}%
                          </span>
                        </div>
                        <div style={{ height: 4, borderRadius: 999, background: 'var(--eq-subtle)', overflow: 'hidden' }} aria-hidden="true">
                          <div style={{ width: `${Math.min(100, Math.max(2, cat.share_pct))}%`, height: '100%', background: 'var(--eq-ink-2)' }} />
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                          {tn(cat.calls, ['chamada', 'chamadas'], ['call', 'calls'])} · ~{fmtTokens(cat.avg_tokens_per_call)}/{t('chamada', 'call')}
                        </div>
                      </div>
                    ))}
                  </div>
                  <div className="st-section-label">{t('Principais ferramentas individuais', 'Top individual tools')}</div>
                  <div className="st-panel">
                    {granular.tools.slice(0, 15).map((tl) => (
                      <div key={tl.tool_name} className="st-row">
                        <div style={{ minWidth: 0 }}>
                          <div className="mono" style={{ fontSize: 12.5, fontWeight: 500, overflow: 'hidden', textOverflow: 'ellipsis' }}>
                            {tl.tool_name}
                          </div>
                          <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                            {t(tl.label_pt, tl.label_en)} · {tn(tl.calls, ['chamada', 'chamadas'], ['call', 'calls'])}
                          </div>
                        </div>
                        <span className="mono" style={{ fontSize: 12, color: 'var(--eq-ink-2)', flexShrink: 0 }}>
                          ~{fmtTokens(tl.est_tokens)}
                        </span>
                      </div>
                    ))}
                  </div>
                </>
              )}

              {/* SUB-TAB 3: Work Types */}
              {granularTab === 'work' && (
                <div className="st-panel">
                  {granular.work_types.length === 0 ? (
                    <div className="eq-empty">{t('Sem sessões classificadas neste período.', 'No classified sessions in this window.')}</div>
                  ) : (
                    granular.work_types.map((wt) => (
                      <div key={wt.kind} className="st-row" style={{ flexDirection: 'column', alignItems: 'stretch', gap: 6 }}>
                        <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                          <span style={{ fontSize: 13.5, fontWeight: 600 }}>{t(wt.label_pt, wt.label_en)}</span>
                          <span className="mono" style={{ fontSize: 12, color: 'var(--eq-ink-2)' }}>
                            {fmtTokens(wt.billable_tokens)} ({wt.share_pct}%)
                          </span>
                        </div>
                        <div style={{ height: 4, borderRadius: 999, background: 'var(--eq-subtle)', overflow: 'hidden' }} aria-hidden="true">
                          <div style={{ width: `${Math.min(100, Math.max(2, wt.share_pct))}%`, height: '100%', background: 'var(--eq-ink-2)' }} />
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                          {tn(wt.sessions, ['sessão', 'sessões'], ['session', 'sessions'])} · ~{fmtMoney(wt.est_usd, cur, fx, { decimals: 0 })} API · {t('principal', 'top')}: {providerName(wt.top_provider, locale)}
                        </div>
                      </div>
                    ))
                  )}
                </div>
              )}

              {/* SUB-TAB 4: Models */}
              {granularTab === 'models' && (
                <div className="st-panel">
                  {granular.models.length === 0 ? (
                    <div className="eq-empty">{t('Sem uso de modelos registrado.', 'No model usage recorded.')}</div>
                  ) : (
                    granular.models.map((m) => (
                      <div key={`${m.provider}:${m.model}`} className="st-row" style={{ flexDirection: 'column', alignItems: 'stretch', gap: 6 }}>
                        <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                          <div style={{ minWidth: 0 }}>
                            <span className="mono" style={{ fontSize: 12.5, fontWeight: 600 }}>{m.model}</span>
                            <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginLeft: 6 }}>
                              {providerName(m.provider, locale)}
                            </span>
                          </div>
                          <span className="mono" style={{ fontSize: 12, color: 'var(--eq-ink-2)', flexShrink: 0 }}>
                            {fmtTokens(m.billable_tokens)} ({m.share_pct}%)
                          </span>
                        </div>
                        <div style={{ height: 4, borderRadius: 999, background: 'var(--eq-subtle)', overflow: 'hidden' }} aria-hidden="true">
                          <div style={{ width: `${Math.min(100, Math.max(2, m.share_pct))}%`, height: '100%', background: 'var(--eq-ink-2)' }} />
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                          {tn(m.sessions, ['sessão', 'sessões'], ['session', 'sessions'])} · {fmtTokens(m.output_tokens)} {t('saída', 'output')} · {fmtTokens(m.cache_read_tokens)} {t('cache', 'cached')} · ~{fmtMoney(m.est_usd, cur, fx, { decimals: 0 })} API
                        </div>
                      </div>
                    ))
                  )}
                </div>
              )}
            </>
          )}
        </div>
      </Overlay>
    </div>
  );
}
